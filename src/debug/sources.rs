//! Finding source files for classes and output folders of the project.

#![allow(
    clippy::collapsible_if,
    clippy::collapsible_match,
    clippy::too_many_arguments,
    clippy::if_same_then_else,
    clippy::manual_inspect,
    clippy::manual_is_multiple_of,
    clippy::manual_strip,
    clippy::manual_unwrap_or_default,
    clippy::map_identity,
    clippy::match_like_matches_macro,
    clippy::needless_question_mark,
    clippy::needless_return,
    clippy::single_match,
    clippy::useless_conversion,
    clippy::useless_format,
    clippy::wrong_self_convention,
    clippy::bool_comparison,
    clippy::drain_collect,
    clippy::identity_op,
    clippy::io_other_error
)]
use std::fs;
use std::path::{Path, PathBuf};

use crate::project;

#[derive(Clone, Debug, Default)]
pub struct ProjectInfo {
    pub root: Option<PathBuf>,
    pub project: Option<String>,
    pub source_roots: Vec<PathBuf>,
    pub outputs: Vec<PathBuf>,
    /// Extra source roots the client gave on attach.
    pub extra_sources: Vec<PathBuf>,
}

impl ProjectInfo {
    pub fn detect(root: Option<PathBuf>) -> Self {
        let mut info = Self {
            root: root.clone(),
            ..Self::default()
        };
        if let Some(root) = &root {
            let config = project::detect(root);
            info.source_roots = config.source_roots;
            info.outputs = config.class_dirs;
            for relative in [
                "src/main/java",
                "src/test/java",
                "src",
                "target/classes",
                "target/test-classes",
                "build/classes/java/main",
                "build/classes/java/test",
                "out/production/classes",
                "out/classes",
            ] {
                let path = root.join(relative);
                if relative.starts_with("src") {
                    if path.is_dir() && !info.source_roots.contains(&path) {
                        info.source_roots.push(path);
                    }
                } else if path.is_dir() && !info.outputs.contains(&path) {
                    info.outputs.push(path);
                }
            }
        }
        info
    }

    pub fn add_source_paths(&mut self, paths: &[String]) {
        for path in paths {
            let path = PathBuf::from(path);
            if path.is_dir() && !self.extra_sources.contains(&path) {
                self.extra_sources.push(path);
            }
        }
    }

    /// The source file for `package` and the `SourceFile` attribute of a class.
    pub fn source_file(&self, package: &str, source_file: &str) -> Option<PathBuf> {
        if source_file.is_empty() || source_file.contains(['/', '\\']) {
            return None;
        }
        let relative = if package.is_empty() {
            PathBuf::from(source_file)
        } else {
            let mut path = PathBuf::new();
            for part in package.split('.') {
                path.push(part);
            }
            path.push(source_file);
            path
        };
        let roots = self.extra_sources.iter().chain(self.source_roots.iter());
        for root in roots {
            let candidate = root.join(&relative);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        // A source root may not be known yet (a new project); try the root itself.
        if let Some(root) = &self.root {
            let candidate = root.join(&relative);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    }

    /// Whether `path` is the source file of a prepared class with the package and
    /// source name given.
    pub fn matches_source(&self, expected: &Path, package: &str, source_file: &str) -> bool {
        let Some(found) = self.source_file(package, source_file) else {
            return false;
        };
        same_path(&found, expected)
    }

    /// Output folders that exist right now.
    pub fn current_outputs(&self) -> Vec<PathBuf> {
        let mut outputs: Vec<PathBuf> = self
            .outputs
            .iter()
            .filter(|path| path.is_dir())
            .cloned()
            .collect();
        if let Some(root) = &self.root {
            for relative in [
                "target/classes",
                "target/test-classes",
                "build/classes/java/main",
                "build/classes/java/test",
                "out/production/classes",
                "out/classes",
            ] {
                let path = root.join(relative);
                if path.is_dir() && !outputs.contains(&path) {
                    outputs.push(path);
                }
            }
        }
        outputs.sort();
        outputs.dedup();
        outputs
    }
}

/// Extracts the Java source of an external class (JDK or library) from
/// `src.zip` or a sibling `-sources.jar`, writing it to the shared cache.
pub fn extract_external_source(class_name: &str) -> Option<PathBuf> {
    if class_name.is_empty() || class_name.starts_with('[') {
        return None;
    }
    let index = crate::builtins::builtins();
    let _ = index.find_external_fqn(class_name);
    let origin = crate::builtins::external_class_origin(class_name)?;
    let class_stem = origin.entry.strip_suffix(".class")?;
    let outer = class_stem.split('$').next()?;
    let source_relative = format!("{outer}.java");
    let (source_archive, module) = match origin.kind {
        crate::builtins::ExternalKind::Jar => {
            let file_name = origin.archive.file_name()?.to_str()?;
            let stem = file_name.strip_suffix(".jar")?;
            let candidate = origin.archive.with_file_name(format!("{stem}-sources.jar"));
            if !candidate.is_file() {
                return None;
            }
            (candidate, None)
        }
        crate::builtins::ExternalKind::Jmod => {
            let jdk = origin.archive.parent()?.parent()?;
            let candidate = jdk.join("lib").join("src.zip");
            if !candidate.is_file() {
                return None;
            }
            (candidate, origin.module.clone())
        }
        crate::builtins::ExternalKind::JImage => {
            let lib = origin.archive.parent()?;
            let candidate = lib.join("src.zip");
            if !candidate.is_file() {
                return None;
            }
            (candidate, origin.module.clone())
        }
    };
    let archive = crate::archive::Archive::open_all(&source_archive)?;
    let mut candidates = Vec::new();
    if let Some(module) = module
        && !module.is_empty()
    {
        candidates.push(format!("{module}/{source_relative}"));
    }
    candidates.push(source_relative);
    let (entry_name, bytes) = candidates.iter().find_map(|candidate| {
        archive
            .read_entry(candidate)
            .map(|bytes| (candidate.clone(), bytes))
    })?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(&source_archive, &mut hasher);
    let cache_dir = std::env::temp_dir()
        .join("arro-jls-sources")
        .join(format!("{:016x}", std::hash::Hasher::finish(&hasher)));
    let safe_relative: PathBuf = entry_name
        .split('/')
        .filter(|part| !part.is_empty() && *part != "." && *part != "..")
        .collect();
    if safe_relative.as_os_str().is_empty() {
        return None;
    }
    let target = cache_dir.join(safe_relative);
    if target.is_file() && fs::read_to_string(&target).ok().as_deref() == Some(text.as_str()) {
        return Some(target);
    }
    let parent = target.parent()?;
    fs::create_dir_all(parent).ok()?;
    fs::write(&target, &text).ok()?;
    Some(target)
}

pub fn same_path(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(a), Ok(b)) => a == b,
        _ => {
            let a = left.to_string_lossy().replace('\\', "/");
            let b = right.to_string_lossy().replace('\\', "/");
            if cfg!(windows) {
                a.eq_ignore_ascii_case(&b)
            } else {
                a == b
            }
        }
    }
}

/// The package name of a class signature such as `Lcom/example/Foo$Bar;`.
pub fn package_of_signature(signature: &str) -> String {
    let body = signature
        .trim_start_matches('L')
        .trim_end_matches(';')
        .trim_matches('[');
    match body.rfind('/') {
        Some(at) => body[..at].replace('/', "."),
        None => String::new(),
    }
}

/// The class file relative location of a class signature, e.g. `com/example/Foo`.
pub fn class_path_of_signature(signature: &str) -> String {
    signature
        .trim_start_matches('L')
        .trim_end_matches(';')
        .to_owned()
}

pub fn class_name_of_signature(signature: &str) -> String {
    class_path_of_signature(signature).replace('/', ".")
}

/// Collects all `.class` files under an output folder with their JVM internal name.
pub fn class_files(output: &Path) -> Vec<(PathBuf, String)> {
    let mut found = Vec::new();
    collect_classes(output, output, &mut found, 0);
    found.sort_by(|a, b| a.1.cmp(&b.1));
    found
}

fn collect_classes(root: &Path, directory: &Path, out: &mut Vec<(PathBuf, String)>, depth: usize) {
    if depth > 64 || out.len() > 50_000 {
        return;
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            collect_classes(root, &path, out, depth + 1);
            continue;
        }
        if !path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("class"))
        {
            continue;
        }
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        let mut name = relative.to_string_lossy().replace('\\', "/");
        if let Some(stripped) = name.strip_suffix(".class") {
            name = stripped.to_owned();
        }
        if name.ends_with("module-info") || name.ends_with("package-info") {
            continue;
        }
        out.push((path, name));
    }
}
