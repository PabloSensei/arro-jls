//! Minimal ZIP archive reader for jars and JDK jmod files.
//!
//! It reads the central directory once and loads individual class entries on
//! demand, supporting stored and deflated entries and archives with a prefix
//! (such as `.jmod` files that start with a 4-byte header).

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const EOCD_SIGNATURE: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
const CENTRAL_SIGNATURE: u32 = 0x0201_4b50;
const LOCAL_SIGNATURE: u32 = 0x0403_4b50;

#[derive(Clone, Debug)]
struct Entry {
    compression: u16,
    compressed_size: u32,
    uncompressed_size: u32,
    local_offset: u32,
}

pub struct Archive {
    path: PathBuf,
    zip_base: u64,
    entries: HashMap<String, Entry>,
}

impl Archive {
    pub fn open(path: &Path) -> Option<Self> {
        Self::open_filtered(path, true)
    }

    /// Opens an archive and indexes every entry, not only `.class` files.
    /// Used for reading sources from `-sources.jar` / `src.zip` archives.
    pub fn open_all(path: &Path) -> Option<Self> {
        Self::open_filtered(path, false)
    }

    fn open_filtered(path: &Path, classes_only: bool) -> Option<Self> {
        let mut file = File::open(path).ok()?;
        let file_len = file.metadata().ok()?.len();
        if file_len < 22 {
            return None;
        }
        let tail_len = file_len.min(65_557);
        let mut tail = vec![0u8; tail_len as usize];
        file.seek(SeekFrom::Start(file_len - tail_len)).ok()?;
        file.read_exact(&mut tail).ok()?;
        let eocd_pos = tail
            .windows(4)
            .rposition(|window| window == EOCD_SIGNATURE)?;
        let eocd_abs = file_len - tail_len + eocd_pos as u64;
        let eocd = &tail[eocd_pos..];
        if eocd.len() < 22 {
            return None;
        }
        let total_entries = u16::from_le_bytes([eocd[10], eocd[11]]) as usize;
        let cd_size = u32::from_le_bytes([eocd[12], eocd[13], eocd[14], eocd[15]]) as u64;
        let cd_offset = u32::from_le_bytes([eocd[16], eocd[17], eocd[18], eocd[19]]) as u64;
        if eocd_abs < cd_size {
            return None;
        }
        let actual_cd = eocd_abs - cd_size;
        let zip_base = actual_cd.checked_sub(cd_offset)?;
        file.seek(SeekFrom::Start(actual_cd)).ok()?;
        let mut cd_bytes = vec![0u8; cd_size as usize];
        file.read_exact(&mut cd_bytes).ok()?;
        let mut entries = HashMap::new();
        let mut pos = 0usize;
        for _ in 0..total_entries {
            if pos + 46 > cd_bytes.len() {
                break;
            }
            let signature = u32::from_le_bytes(cd_bytes[pos..pos + 4].try_into().ok()?);
            if signature != CENTRAL_SIGNATURE {
                break;
            }
            let compression = u16::from_le_bytes([cd_bytes[pos + 10], cd_bytes[pos + 11]]);
            let compressed_size = u32::from_le_bytes(cd_bytes[pos + 20..pos + 24].try_into().ok()?);
            let uncompressed_size =
                u32::from_le_bytes(cd_bytes[pos + 24..pos + 28].try_into().ok()?);
            let name_len = u16::from_le_bytes([cd_bytes[pos + 28], cd_bytes[pos + 29]]) as usize;
            let extra_len = u16::from_le_bytes([cd_bytes[pos + 30], cd_bytes[pos + 31]]) as usize;
            let comment_len = u16::from_le_bytes([cd_bytes[pos + 32], cd_bytes[pos + 33]]) as usize;
            let local_offset = u32::from_le_bytes(cd_bytes[pos + 42..pos + 46].try_into().ok()?);
            let name_start = pos + 46;
            let name_end = name_start + name_len;
            if name_end > cd_bytes.len() {
                break;
            }
            let name = String::from_utf8_lossy(&cd_bytes[name_start..name_end]).into_owned();
            pos = name_end + extra_len + comment_len;
            let key = if classes_only {
                if !name.ends_with(".class") {
                    continue;
                }
                name.strip_prefix("classes/")
                    .unwrap_or(name.as_str())
                    .to_owned()
            } else {
                name
            };
            entries.insert(
                key,
                Entry {
                    compression,
                    compressed_size,
                    uncompressed_size,
                    local_offset,
                },
            );
        }
        if entries.is_empty() && extra_is_invalid(&cd_bytes) {
            return None;
        }
        Some(Self {
            path: path.to_path_buf(),
            zip_base,
            entries,
        })
    }

    #[allow(dead_code)]
    pub fn has_class(&self, internal_path: &str) -> bool {
        self.entries.contains_key(internal_path)
    }

    /// Resolves a class entry, preferring a multi-release override under
    /// `META-INF/versions/N/` whose version does not exceed the supported
    /// runtime feature version (25), and falling back to the base entry.
    pub fn resolve_class_entry(&self, internal_path: &str) -> Option<String> {
        if self.entries.contains_key(internal_path) {
            return Some(internal_path.to_owned());
        }
        let suffix = format!("/{internal_path}");
        let mut best: Option<(u32, &String)> = None;
        for key in self.entries.keys() {
            let Some(rest) = key.strip_prefix("META-INF/versions/") else {
                continue;
            };
            let Some((version, path)) = rest.split_once('/') else {
                continue;
            };
            if !key.ends_with(&suffix) || path != internal_path {
                continue;
            }
            let Ok(version) = version.parse::<u32>() else {
                continue;
            };
            if version <= 25 && best.is_none_or(|(current, _)| version > current) {
                best = Some((version, key));
            }
        }
        best.map(|(_, key)| key.clone())
    }

    pub fn class_names(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(String::as_str)
    }

    pub fn sorted_class_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.entries.keys().map(String::as_str).collect();
        names.sort_unstable();
        names
    }

    /// Loads the uncompressed bytes of a class entry, e.g. `java/lang/String.class`.
    pub fn read_class(&self, internal_path: &str) -> Option<Vec<u8>> {
        self.read_entry(internal_path)
    }

    /// Loads any entry by its archive path.
    pub fn read_entry(&self, internal_path: &str) -> Option<Vec<u8>> {
        let entry = self.entries.get(internal_path)?;
        if entry.compression != 0 && entry.compression != 8 {
            return None;
        }
        let mut file = File::open(&self.path).ok()?;
        let local_offset = self.zip_base + entry.local_offset as u64;
        file.seek(SeekFrom::Start(local_offset)).ok()?;
        let mut header = [0u8; 30];
        file.read_exact(&mut header).ok()?;
        if u32::from_le_bytes(header[0..4].try_into().ok()?) != LOCAL_SIGNATURE {
            return None;
        }
        let name_len = u16::from_le_bytes([header[26], header[27]]) as u64;
        let extra_len = u16::from_le_bytes([header[28], header[29]]) as u64;
        file.seek(SeekFrom::Start(local_offset + 30 + name_len + extra_len))
            .ok()?;
        let mut compressed = vec![0u8; entry.compressed_size as usize];
        file.read_exact(&mut compressed).ok()?;
        if entry.compression == 0 {
            return Some(compressed);
        }
        let mut decoder = flate2::read::DeflateDecoder::new(&compressed[..]);
        let mut out = Vec::with_capacity(entry.uncompressed_size as usize);
        decoder.read_to_end(&mut out).ok()?;
        Some(out)
    }
}

fn extra_is_invalid(cd_bytes: &[u8]) -> bool {
    cd_bytes.len() >= 4
        && u32::from_le_bytes(cd_bytes[..4].try_into().unwrap_or([0; 4])) != CENTRAL_SIGNATURE
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_FILE: AtomicUsize = AtomicUsize::new(0);

    fn temp_path(extension: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "arro-jls-archive-test-{}-{}.{}",
            std::process::id(),
            NEXT_FILE.fetch_add(1, Ordering::Relaxed),
            extension
        ))
    }

    fn build_zip(entries: &[(&str, &[u8], bool)], prefix: &[u8]) -> Vec<u8> {
        let mut out = prefix.to_vec();
        let base = out.len() as u32;
        let mut central = Vec::new();
        for (name, data, deflate) in entries {
            let compressed = if *deflate {
                let mut encoder =
                    flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                encoder.write_all(data).unwrap();
                encoder.finish().unwrap()
            } else {
                data.to_vec()
            };
            let method: u16 = if *deflate { 8 } else { 0 };
            let local_offset = out.len() as u32 - base;
            out.extend_from_slice(&LOCAL_SIGNATURE.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes()); // crc
            out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&compressed);
            central.extend_from_slice(&CENTRAL_SIGNATURE.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&method.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&local_offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let cd_offset = out.len() as u32 - base;
        out.extend_from_slice(&central);
        out.extend_from_slice(&EOCD_SIGNATURE);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(central.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn reads_stored_and_deflated_entries_with_prefix() {
        let path = temp_path("jmod");
        let bytes = build_zip(
            &[
                ("classes/java/lang/Demo.class", b"stored-bytes", false),
                ("classes/java/util/Other.class", b"deflated-bytes", true),
                ("classes/META-INF/readme.txt", b"ignored", false),
            ],
            b"JM\x01\x00",
        );
        std::fs::write(&path, bytes).unwrap();
        let archive = Archive::open(&path).expect("archive");
        assert!(archive.has_class("java/lang/Demo.class"));
        assert!(archive.has_class("java/util/Other.class"));
        assert!(!archive.has_class("META-INF/readme.txt"));
        assert_eq!(
            archive.read_class("java/lang/Demo.class").as_deref(),
            Some(b"stored-bytes".as_slice())
        );
        assert_eq!(
            archive.read_class("java/util/Other.class").as_deref(),
            Some(b"deflated-bytes".as_slice())
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn reads_regular_jar_without_prefix() {
        let path = temp_path("jar");
        let bytes = build_zip(&[("com/example/A.class", b"abc", true)], b"");
        std::fs::write(&path, bytes).unwrap();
        let archive = Archive::open(&path).expect("jar");
        assert_eq!(
            archive.read_class("com/example/A.class").as_deref(),
            Some(b"abc".as_slice())
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn resolves_highest_multi_release_class_entry() {
        let archive = Archive {
            path: PathBuf::new(),
            zip_base: 0,
            entries: [
                (
                    "p/Base.class".to_owned(),
                    Entry {
                        compression: 0,
                        compressed_size: 0,
                        uncompressed_size: 0,
                        local_offset: 0,
                    },
                ),
                (
                    "META-INF/versions/11/p/Base.class".to_owned(),
                    Entry {
                        compression: 0,
                        compressed_size: 0,
                        uncompressed_size: 0,
                        local_offset: 0,
                    },
                ),
                (
                    "META-INF/versions/17/p/Base.class".to_owned(),
                    Entry {
                        compression: 0,
                        compressed_size: 0,
                        uncompressed_size: 0,
                        local_offset: 0,
                    },
                ),
                (
                    "META-INF/versions/99/p/Base.class".to_owned(),
                    Entry {
                        compression: 0,
                        compressed_size: 0,
                        uncompressed_size: 0,
                        local_offset: 0,
                    },
                ),
                (
                    "META-INF/versions/9/p/Only.class".to_owned(),
                    Entry {
                        compression: 0,
                        compressed_size: 0,
                        uncompressed_size: 0,
                        local_offset: 0,
                    },
                ),
            ]
            .into_iter()
            .collect(),
        };
        assert_eq!(
            archive.resolve_class_entry("p/Base.class").as_deref(),
            Some("p/Base.class")
        );
        assert_eq!(
            archive.resolve_class_entry("p/Only.class").as_deref(),
            Some("META-INF/versions/9/p/Only.class")
        );
        assert!(archive.resolve_class_entry("p/Missing.class").is_none());
    }
}
