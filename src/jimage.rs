//! Minimal JDK `lib/modules` jimage reader.
//!
//! Runtime images without a `jmods` directory still bundle class files in the
//! jimage container (`lib/modules`). Only class resources are indexed; entries
//! stored with the built-in jimage compression are skipped, while default
//! uncompressed images are read lazily from their data offsets.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const JIMAGE_MAGIC: u32 = 0xCAFE_DADA;
const HEADER_SIZE: usize = 28;
const ATTRIBUTE_MODULE: usize = 1;
const ATTRIBUTE_PARENT: usize = 2;
const ATTRIBUTE_BASE: usize = 3;
const ATTRIBUTE_EXTENSION: usize = 4;
const ATTRIBUTE_OFFSET: usize = 5;
const ATTRIBUTE_COMPRESSED: usize = 6;
const ATTRIBUTE_UNCOMPRESSED: usize = 7;
const ATTRIBUTE_COUNT: usize = 8;

#[derive(Clone, Debug)]
struct Entry {
    offset: u64,
    size: usize,
    compressed_size: usize,
    module: u32,
}

pub struct JImage {
    path: PathBuf,
    data_offset: u64,
    entries: HashMap<String, Entry>,
    strings: Vec<u8>,
    modules: Vec<String>,
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset + 4)?;
    Some(u32::from_le_bytes(slice.try_into().ok()?))
}

fn read_location_attributes(locations: &[u8], offset: usize) -> Option<[u64; ATTRIBUTE_COUNT]> {
    let mut attributes = [0u64; ATTRIBUTE_COUNT];
    let mut cursor = offset;
    while cursor < locations.len() {
        let descriptor = locations[cursor];
        cursor += 1;
        if descriptor <= 7 {
            break;
        }
        let kind = (descriptor >> 3) as usize;
        if kind >= ATTRIBUTE_COUNT {
            return None;
        }
        let length = ((descriptor & 0x7) + 1) as usize;
        let end = cursor.checked_add(length)?;
        let bytes = locations.get(cursor..end)?;
        let mut value = 0u64;
        for byte in bytes {
            value = (value << 8) | u64::from(*byte);
        }
        attributes[kind] = value;
        cursor = end;
    }
    Some(attributes)
}

fn read_string(strings: &[u8], offset: usize) -> Option<&str> {
    let tail = strings.get(offset..)?;
    let end = tail.iter().position(|byte| *byte == 0)?;
    std::str::from_utf8(&tail[..end]).ok()
}

impl JImage {
    pub fn open(path: &Path) -> Option<Self> {
        let mut file = File::open(path).ok()?;
        let file_len = file.metadata().ok()?.len();
        if file_len < HEADER_SIZE as u64 {
            return None;
        }
        let mut header = [0u8; HEADER_SIZE];
        file.read_exact(&mut header).ok()?;
        if read_u32_le(&header, 0)? != JIMAGE_MAGIC {
            return None;
        }
        let version = read_u32_le(&header, 4)?;
        if version >> 16 != 1 {
            return None;
        }
        let table_length = read_u32_le(&header, 16)? as usize;
        let locations_size = read_u32_le(&header, 20)? as usize;
        let strings_size = read_u32_le(&header, 24)? as usize;
        if table_length == 0
            || table_length > 2_000_000
            || locations_size > 128 * 1024 * 1024
            || strings_size > 128 * 1024 * 1024
        {
            return None;
        }
        let redirect_size = table_length.checked_mul(4)?;
        let offsets_size = table_length.checked_mul(4)?;
        let offsets_start = HEADER_SIZE.checked_add(redirect_size)?;
        let locations_start = offsets_start.checked_add(offsets_size)?;
        let strings_start = locations_start.checked_add(locations_size)?;
        let data_start = strings_start.checked_add(strings_size)?;
        if data_start as u64 > file_len {
            return None;
        }
        file.seek(SeekFrom::Start(offsets_start as u64)).ok()?;
        let mut offset_bytes = vec![0u8; offsets_size];
        file.read_exact(&mut offset_bytes).ok()?;
        let mut locations = vec![0u8; locations_size];
        file.read_exact(&mut locations).ok()?;
        let mut strings = vec![0u8; strings_size];
        file.read_exact(&mut strings).ok()?;

        let mut entries = HashMap::new();
        let mut modules: Vec<String> = Vec::new();
        let mut module_ids: HashMap<String, u32> = HashMap::new();
        for index in 0..table_length {
            let Some(location_offset) =
                read_u32_le(&offset_bytes, index * 4).map(|value| value as usize)
            else {
                continue;
            };
            if location_offset >= locations_size {
                continue;
            }
            let Some(attributes) = read_location_attributes(&locations, location_offset) else {
                continue;
            };
            let extension = attributes[ATTRIBUTE_EXTENSION] as usize;
            if extension == 0 || extension >= strings_size {
                continue;
            }
            let Some(extension) = read_string(&strings, extension) else {
                continue;
            };
            if extension != "class" {
                continue;
            }
            let module_offset = attributes[ATTRIBUTE_MODULE] as usize;
            let module_id = if module_offset != 0 && module_offset < strings_size {
                match read_string(&strings, module_offset) {
                    Some(module) if !module.is_empty() => {
                        if let Some(id) = module_ids.get(module) {
                            *id
                        } else {
                            let id = modules.len() as u32;
                            modules.push(module.to_owned());
                            module_ids.insert(module.to_owned(), id);
                            id
                        }
                    }
                    _ => u32::MAX,
                }
            } else {
                u32::MAX
            };
            let base_offset = attributes[ATTRIBUTE_BASE] as usize;
            if base_offset >= strings_size {
                continue;
            }
            let Some(base) = read_string(&strings, base_offset) else {
                continue;
            };
            if base.is_empty() || base == "module-info" || base == "package-info" {
                continue;
            }
            let parent_offset = attributes[ATTRIBUTE_PARENT] as usize;
            let parent = if parent_offset != 0 && parent_offset < strings_size {
                read_string(&strings, parent_offset).unwrap_or("")
            } else {
                ""
            };
            let mut entry_name = String::with_capacity(parent.len() + base.len() + 8);
            if !parent.is_empty() {
                entry_name.push_str(parent);
                entry_name.push('/');
            }
            entry_name.push_str(base);
            entry_name.push_str(".class");
            let compressed_size = attributes[ATTRIBUTE_COMPRESSED] as usize;
            let offset = attributes[ATTRIBUTE_OFFSET];
            let size = attributes[ATTRIBUTE_UNCOMPRESSED] as usize;
            if offset >= file_len || size == 0 {
                continue;
            }
            if compressed_size == 0 && offset >= file_len {
                continue;
            }
            entries.insert(
                entry_name,
                Entry {
                    offset,
                    size,
                    compressed_size,
                    module: module_id,
                },
            );
        }
        if entries.is_empty() {
            return None;
        }
        Some(Self {
            path: path.to_path_buf(),
            data_offset: data_start as u64,
            entries,
            strings,
            modules,
        })
    }

    pub fn has_class(&self, internal_path: &str) -> bool {
        self.entries.contains_key(internal_path)
    }

    pub fn class_names(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(String::as_str)
    }

    pub fn sorted_class_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.entries.keys().map(String::as_str).collect();
        names.sort_unstable();
        names
    }

    pub fn class_module(&self, internal_path: &str) -> Option<&str> {
        self.entries
            .get(internal_path)
            .and_then(|entry| self.modules.get(entry.module as usize))
            .map(String::as_str)
    }

    pub fn module_names(&self) -> impl Iterator<Item = &str> {
        self.modules.iter().map(String::as_str)
    }

    pub fn has_module(&self, name: &str) -> bool {
        self.modules.iter().any(|module| module == name)
    }

    pub fn read_class(&self, internal_path: &str) -> Option<Vec<u8>> {
        let entry = self.entries.get(internal_path)?;
        let stored_size = if entry.compressed_size != 0 {
            entry.compressed_size
        } else {
            entry.size
        };
        let mut file = File::open(&self.path).ok()?;
        let start = self.data_offset.checked_add(entry.offset)?;
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut bytes = vec![0u8; stored_size];
        file.read_exact(&mut bytes).ok()?;
        if entry.compressed_size != 0 {
            bytes = self.decompress_resource(bytes)?;
        }
        Some(bytes)
    }

    fn string_bytes(&self, offset: usize) -> Option<&[u8]> {
        let tail = self.strings.get(offset..)?;
        let end = tail.iter().position(|byte| *byte == 0)?;
        Some(&tail[..end])
    }

    fn decompress_resource(&self, mut content: Vec<u8>) -> Option<Vec<u8>> {
        const HEADER_SIZE: usize = 29;
        for _ in 0..8 {
            if content.len() < HEADER_SIZE {
                return Some(content);
            }
            let little = content.starts_with(&0xCAFE_FAFAu32.to_le_bytes());
            let big = content.starts_with(&0xCAFE_FAFAu32.to_be_bytes());
            if !little && !big {
                return Some(content);
            }
            let read_u32 = |offset: usize| -> Option<u32> {
                let slice = content.get(offset..offset + 4)?;
                Some(if little {
                    u32::from_le_bytes(slice.try_into().ok()?)
                } else {
                    u32::from_be_bytes(slice.try_into().ok()?)
                })
            };
            let read_i64 = |offset: usize| -> Option<i64> {
                let slice = content.get(offset..offset + 8)?;
                Some(if little {
                    i64::from_le_bytes(slice.try_into().ok()?)
                } else {
                    i64::from_be_bytes(slice.try_into().ok()?)
                })
            };
            let compressed_size = read_i64(4)?;
            if compressed_size < 0 {
                return None;
            }
            let name_offset = read_u32(20)? as usize;
            let next = {
                let plugin_name = self.string_bytes(name_offset)?;
                let payload = content.get(HEADER_SIZE..)?;
                match plugin_name {
                    b"zip" => decompress_zip(payload)?,
                    b"compact-cp" => decompress_string_sharing(payload, &self.strings)?,
                    _ => return None,
                }
            };
            content = next;
        }
        None
    }
}

fn decompress_zip(payload: &[u8]) -> Option<Vec<u8>> {
    use flate2::read::ZlibDecoder;
    use std::io::Read;
    let mut decoder = ZlibDecoder::new(payload);
    let mut output = Vec::new();
    decoder.read_to_end(&mut output).ok()?;
    Some(output)
}

fn read_compressed_int(bytes: &[u8], cursor: &mut usize) -> Option<u32> {
    let header = *bytes.get(*cursor)?;
    *cursor += 1;
    let compressed = (header & 0x80) != 0;
    let (length, mut result) = if compressed {
        let length = ((header >> 5) & 3) as usize;
        let value = (header & 0x1F) as u32;
        (length.max(1), value)
    } else {
        (4usize, header as u32)
    };
    for _ in 1..length {
        let byte = *bytes.get(*cursor)?;
        *cursor += 1;
        result = (result << 8) | u32::from(byte);
    }
    Some(result)
}

fn decompress_flow(bytes: &[u8]) -> Option<Vec<u32>> {
    let mut values = Vec::new();
    let mut cursor = 0usize;
    while cursor < bytes.len() {
        let header = *bytes.get(cursor)?;
        let compressed = (header & 0x80) != 0;
        let length = if compressed {
            (((header >> 5) & 3) as usize).max(1)
        } else {
            4
        };
        if cursor + length > bytes.len() {
            return None;
        }
        let value = read_compressed_int(bytes, &mut cursor)?;
        values.push(value);
    }
    Some(values)
}

fn write_utf(output: &mut Vec<u8>, bytes: &[u8]) -> Option<()> {
    if bytes.len() > u16::MAX as usize {
        return None;
    }
    output.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    output.extend_from_slice(bytes);
    Some(())
}

fn decompress_string_sharing(payload: &[u8], strings: &[u8]) -> Option<Vec<u8>> {
    const SIZES: [usize; 21] = [
        0, 0, 0, 4, 4, 8, 8, 2, 2, 4, 4, 4, 4, 0, 0, 3, 2, 0, 4, 2, 2,
    ];
    let get_string = |index: u32| -> Option<&[u8]> {
        let tail = strings.get(index as usize..)?;
        let end = tail.iter().position(|byte| *byte == 0)?;
        Some(&tail[..end])
    };
    let mut cursor = 0usize;
    let header = payload.get(cursor..cursor + 8)?;
    cursor += 8;
    let mut output = Vec::with_capacity(payload.len());
    output.extend_from_slice(header);
    let count_bytes = payload.get(cursor..cursor + 2)?;
    let count = u16::from_be_bytes(count_bytes.try_into().ok()?) as usize;
    cursor += 2;
    output.extend_from_slice(count_bytes);
    let mut index = 1usize;
    while index < count {
        let tag = *payload.get(cursor)?;
        cursor += 1;
        match tag {
            1 => {
                let length_bytes = payload.get(cursor..cursor + 2)?;
                let length = u16::from_be_bytes(length_bytes.try_into().ok()?) as usize;
                cursor += 2;
                let data = payload.get(cursor..cursor + length)?;
                cursor += length;
                output.push(tag);
                output.extend_from_slice(length_bytes);
                output.extend_from_slice(data);
            }
            23 => {
                let string_index = read_compressed_int(payload, &mut cursor)?;
                let string = get_string(string_index)?;
                output.push(1);
                write_utf(&mut output, string)?;
            }
            25 => {
                let descriptor_index = read_compressed_int(payload, &mut cursor)?;
                let descriptor = get_string(descriptor_index)?;
                let indices_length = read_compressed_int(payload, &mut cursor)? as usize;
                let index_bytes = payload.get(cursor..cursor + indices_length)?;
                cursor += indices_length;
                let indices = decompress_flow(index_bytes)?;
                let mut reconstructed = Vec::new();
                let mut arg_index = 0usize;
                for byte in descriptor {
                    reconstructed.push(*byte);
                    if *byte == b'L' {
                        let package = get_string(*indices.get(arg_index)?)?;
                        arg_index += 1;
                        if !package.is_empty() {
                            reconstructed.extend_from_slice(package);
                            reconstructed.push(b'/');
                        }
                        let class_name = get_string(*indices.get(arg_index)?)?;
                        arg_index += 1;
                        reconstructed.extend_from_slice(class_name);
                    }
                }
                output.push(1);
                write_utf(&mut output, &reconstructed)?;
            }
            5 | 6 => {
                if index + 1 >= count {
                    return None;
                }
                output.push(tag);
                let data = payload.get(cursor..cursor + 8)?;
                cursor += 8;
                output.extend_from_slice(data);
                index += 1;
            }
            other => {
                output.push(other);
                let size = *SIZES.get(other as usize)?;
                let data = payload.get(cursor..cursor + size)?;
                cursor += size;
                output.extend_from_slice(data);
            }
        }
        index += 1;
    }
    output.extend_from_slice(payload.get(cursor..)?);
    Some(output)
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    fn attribute(kind: usize, value: u64) -> Vec<u8> {
        if value == 0 {
            return Vec::new();
        }
        let raw = value.to_be_bytes();
        let start = raw.iter().position(|byte| *byte != 0).unwrap_or(7);
        let bytes = &raw[start..];
        let mut out = vec![((kind as u8) << 3) | (bytes.len() as u8 - 1)];
        out.extend_from_slice(bytes);
        out
    }

    fn intern(strings: &mut Vec<u8>, offsets: &mut HashMap<String, usize>, text: &str) -> usize {
        if text.is_empty() {
            return 0;
        }
        if let Some(offset) = offsets.get(text) {
            return *offset;
        }
        let offset = strings.len();
        strings.extend_from_slice(text.as_bytes());
        strings.push(0);
        offsets.insert(text.to_owned(), offset);
        offset
    }

    /// Builds an uncompressed synthetic jimage from `(module, entry, bytes)`
    /// triples, where `entry` is a class path such as `java/lang/Foo.class`.
    pub(crate) fn build_test_image(entries: &[(&str, &str, &[u8])]) -> Vec<u8> {
        let mut strings = vec![0u8];
        let mut offsets: HashMap<String, usize> = HashMap::new();
        let mut locations = vec![0u8];
        let mut location_offsets = Vec::with_capacity(entries.len());
        let mut data = Vec::new();
        for (module, entry, bytes) in entries {
            let (parent, file) = match entry.rsplit_once('/') {
                Some((parent, file)) => (parent, file),
                None => ("", *entry),
            };
            let base = file.strip_suffix(".class").unwrap_or(file);
            let module_offset = intern(&mut strings, &mut offsets, module);
            let parent_offset = intern(&mut strings, &mut offsets, parent);
            let base_offset = intern(&mut strings, &mut offsets, base);
            let extension_offset = intern(&mut strings, &mut offsets, "class");
            let data_offset = data.len();
            data.extend_from_slice(bytes);
            location_offsets.push(locations.len() as u32);
            locations.extend(attribute(ATTRIBUTE_MODULE, module_offset as u64));
            locations.extend(attribute(ATTRIBUTE_PARENT, parent_offset as u64));
            locations.extend(attribute(ATTRIBUTE_BASE, base_offset as u64));
            locations.extend(attribute(ATTRIBUTE_EXTENSION, extension_offset as u64));
            locations.extend(attribute(ATTRIBUTE_OFFSET, data_offset as u64));
            locations.extend(attribute(ATTRIBUTE_UNCOMPRESSED, bytes.len() as u64));
            locations.push(0);
        }
        let table_length = entries.len() as u32;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&JIMAGE_MAGIC.to_le_bytes());
        bytes.extend_from_slice(&0x0001_0000u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&table_length.to_le_bytes());
        bytes.extend_from_slice(&(locations.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&(strings.len() as u32).to_le_bytes());
        for _ in 0..table_length {
            bytes.extend_from_slice(&0u32.to_le_bytes());
        }
        for offset in location_offsets {
            bytes.extend_from_slice(&offset.to_le_bytes());
        }
        bytes.extend_from_slice(&locations);
        bytes.extend_from_slice(&strings);
        bytes.extend_from_slice(&data);
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_FILE: AtomicUsize = AtomicUsize::new(0);

    fn temp_path() -> PathBuf {
        std::env::temp_dir().join(format!(
            "arro-jls-jimage-test-{}-{}.jimage",
            std::process::id(),
            NEXT_FILE.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[test]
    fn reads_uncompressed_class_resources() {
        // One table slot, one location describing "Foo.class", one string table.
        let mut locations = vec![0u8];
        let base_offset = 1usize;
        let extension_offset = 5usize;
        locations.extend_from_slice(&[3 << 3, base_offset as u8]);
        locations.extend_from_slice(&[4 << 3, extension_offset as u8]);
        locations.extend_from_slice(&[7 << 3, 4]);
        locations.push(0);
        let strings = b"\0Foo\0class\0";
        let data = b"ABCD";
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&JIMAGE_MAGIC.to_le_bytes());
        bytes.extend_from_slice(&0x0001_0000u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&(locations.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&(strings.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes()); // redirect slot
        bytes.extend_from_slice(&1u32.to_le_bytes()); // location offset
        bytes.extend_from_slice(&locations);
        bytes.extend_from_slice(strings);
        bytes.extend_from_slice(data);

        let path = temp_path();
        std::fs::write(&path, bytes).unwrap();
        let image = JImage::open(&path).expect("jimage");
        assert!(image.has_class("Foo.class"));
        assert_eq!(image.read_class("Foo.class").as_deref(), Some(&b"ABCD"[..]));
        let names: Vec<&str> = image.class_names().collect();
        assert_eq!(names, vec!["Foo.class"]);
        let _ = std::fs::remove_file(path);
    }

    fn attribute(kind: usize, value: u64) -> Vec<u8> {
        if value == 0 {
            return Vec::new();
        }
        let raw = value.to_be_bytes();
        let start = raw.iter().position(|byte| *byte != 0).unwrap_or(7);
        let bytes = &raw[start..];
        let mut out = vec![((kind as u8) << 3) | (bytes.len() as u8 - 1)];
        out.extend_from_slice(bytes);
        out
    }

    #[test]
    fn reads_compressed_zip_class_resources() {
        use flate2::Compression;
        use flate2::write::ZlibEncoder;
        use std::io::Write;
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(b"ABCD").unwrap();
        let compressed = encoder.finish().unwrap();
        let mut stored = Vec::new();
        stored.extend_from_slice(&0xCAFE_FAFAu32.to_le_bytes());
        stored.extend_from_slice(&(compressed.len() as i64).to_le_bytes());
        stored.extend_from_slice(&4i64.to_le_bytes());
        stored.extend_from_slice(&1u32.to_le_bytes()); // "zip"
        stored.extend_from_slice(&(-1i32).to_le_bytes());
        stored.push(1);
        stored.extend_from_slice(&compressed);

        let strings = b"\0zip\0Foo\0class\0";
        let mut locations = vec![0u8];
        locations.extend(attribute(ATTRIBUTE_BASE, 5));
        locations.extend(attribute(ATTRIBUTE_EXTENSION, 9));
        locations.extend(attribute(ATTRIBUTE_COMPRESSED, stored.len() as u64));
        locations.extend(attribute(ATTRIBUTE_UNCOMPRESSED, 4));
        locations.push(0);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&JIMAGE_MAGIC.to_le_bytes());
        bytes.extend_from_slice(&0x0001_0000u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&(locations.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&(strings.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&locations);
        bytes.extend_from_slice(strings);
        bytes.extend_from_slice(&stored);

        let path = temp_path();
        std::fs::write(&path, bytes).unwrap();
        let image = JImage::open(&path).expect("compressed jimage");
        assert_eq!(image.read_class("Foo.class").as_deref(), Some(&b"ABCD"[..]));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn decompresses_string_sharing_constant_pool() {
        let strings = b"\0java/lang\0String\0(L;)V\0";
        let mut payload = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 0x3D, 0, 3];
        payload.push(25);
        payload.push(0xB2); // descriptor offset 18
        payload.push(0xA2); // two compressed indices follow
        payload.extend_from_slice(&[0xA1, 0xAB]); // package 1, class 11
        payload.push(7);
        payload.extend_from_slice(&[0, 1]);
        payload.extend_from_slice(&[0, 0x21, 0, 1]);
        let output = decompress_string_sharing(&payload, strings).expect("decompress");
        assert_eq!(&output[..10], &payload[..10]);
        assert_eq!(output[10], 1);
        let length = u16::from_be_bytes([output[11], output[12]]) as usize;
        assert_eq!(&output[13..13 + length], b"(Ljava/lang/String;)V");
        assert_eq!(output[13 + length], 7);
        assert_eq!(&output[13 + length + 1..], &[0, 1, 0, 0x21, 0, 1]);
    }

    #[test]
    fn lists_module_names_from_jimage() {
        let bytes = test_support::build_test_image(&[
            ("java.base", "java/lang/Object.class", b"ABCD"),
            ("java.se", "module-info.class", b"ABCD"),
            ("java.sql", "java/sql/Connection.class", b"ABCD"),
            ("jdk.zipfs", "jdk/nio/zipfs/ZipFileSystem.class", b"ABCD"),
        ]);
        let path = temp_path();
        std::fs::write(&path, bytes).unwrap();
        let image = JImage::open(&path).expect("jimage");
        let mut modules: Vec<&str> = image.module_names().collect();
        modules.sort();
        assert_eq!(
            modules,
            vec!["java.base", "java.se", "java.sql", "jdk.zipfs"]
        );
        assert!(image.has_module("java.sql"));
        assert!(!image.has_module("java.desktop"));
        assert_eq!(
            image.class_module("java/lang/Object.class"),
            Some("java.base")
        );
        assert_eq!(image.class_module("module-info.class"), None);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn reads_real_jimage_when_test_jdk_is_configured() {
        let Some(jdk) = std::env::var_os("ARRO_JLS_TEST_JDK") else {
            return;
        };
        let jdk = PathBuf::from(jdk);
        let modules = jdk.join("lib").join("modules");
        if !modules.is_file() {
            return;
        }
        let image = JImage::open(&modules).expect("open jimage");
        assert!(image.has_class("java/lang/String.class"));
        let bytes = image.read_class("java/lang/Object.class").expect("Object");
        assert!(bytes.starts_with(&[0xCA, 0xFE, 0xBA, 0xBE]));
        assert!(image.class_names().count() > 1_000);
        if let Ok(release) = std::fs::read_to_string(jdk.join("release"))
            && let Some(modules) = release
                .lines()
                .find_map(|line| line.strip_prefix("MODULES="))
        {
            let mut expected: Vec<&str> = modules.trim_matches('"').split_whitespace().collect();
            let mut actual: Vec<&str> = image.module_names().collect();
            expected.sort();
            actual.sort();
            assert_eq!(actual, expected);
        }
    }
}
