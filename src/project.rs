//! Project layout detection: source roots, dependency jars and JDK location.
//! No build tool or JVM is executed; only declarative metadata is scanned.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

#[derive(Clone, Debug, Default)]
pub struct ProjectConfig {
    #[allow(dead_code)]
    pub root: PathBuf,
    pub source_roots: Vec<PathBuf>,
    pub class_dirs: Vec<PathBuf>,
    pub jars: Vec<PathBuf>,
    pub jmods_dir: Option<PathBuf>,
    pub rt_jars: Vec<PathBuf>,
    pub modules_image: Option<PathBuf>,
}

const SKIPPED_DIRS: &[&str] = &[
    ".git",
    ".idea",
    ".gradle",
    ".mvn",
    ".settings",
    ".arro-dev",
    "src-super",
    "node_modules",
    "target",
    "build",
    "out",
    "bin",
    "dist",
];

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
}

fn home_dir() -> Option<PathBuf> {
    env_dir("USERPROFILE").or_else(|| env_dir("HOME"))
}

fn parse_local_repository(settings_text: &str, home: Option<&Path>) -> Option<PathBuf> {
    let raw = tag_text(settings_text, "localRepository")?;
    let mut value = raw.trim().to_owned();
    if let Some(home) = home {
        let home_text = home.to_string_lossy();
        value = value.replace("${user.home}", &home_text);
    }
    if value.is_empty() || value.contains('$') {
        return None;
    }
    let path = PathBuf::from(value);
    if path.is_absolute() {
        Some(path)
    } else {
        home.map(|home| home.join(path))
    }
}

fn local_repository_from_settings(home: &Path) -> Option<PathBuf> {
    let settings_path =
        env_dir("ARRO_JLS_M2_SETTINGS").unwrap_or_else(|| home.join(".m2").join("settings.xml"));
    let text = fs::read_to_string(settings_path).ok()?;
    parse_local_repository(&text, Some(home))
}

fn settings_repository(settings_path: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(settings_path).ok()?;
    parse_local_repository(&text, home_dir().as_deref())
}

fn default_m2_repo() -> Option<PathBuf> {
    if let Some(explicit) = env_dir("ARRO_JLS_M2_REPO") {
        return Some(explicit);
    }
    if let Some(settings) = env_dir("ARRO_JLS_M2_SETTINGS") {
        if let Some(repo) = settings_repository(&settings) {
            return Some(repo);
        }
        if let Some(repo) = settings_repository(&settings.with_file_name("settings.xml")) {
            return Some(repo);
        }
    }
    if let Some(maven_home) = env_dir("MAVEN_USER_HOME") {
        if let Some(repo) = settings_repository(&maven_home.join("settings.xml")) {
            return Some(repo);
        }
        let repository = maven_home.join("repository");
        if repository.is_dir() || !maven_home.join("settings.xml").is_file() {
            return Some(repository);
        }
        return Some(maven_home);
    }
    let home = home_dir()?;
    local_repository_from_settings(&home).or_else(|| Some(home.join(".m2").join("repository")))
}

fn default_gradle_cache() -> Option<PathBuf> {
    env_dir("ARRO_JLS_GRADLE_CACHE")
        .or_else(|| {
            env_dir("GRADLE_USER_HOME")
                .map(|home| home.join("caches").join("modules-2").join("files-2.1"))
        })
        .or_else(|| {
            home_dir().map(|home| {
                home.join(".gradle")
                    .join("caches")
                    .join("modules-2")
                    .join("files-2.1")
            })
        })
}

#[derive(Default)]
struct ProjectFiles {
    jars: Vec<PathBuf>,
    poms: Vec<PathBuf>,
    gradle_scripts: Vec<PathBuf>,
    catalogs: Vec<PathBuf>,
    locks: Vec<PathBuf>,
    source_roots: Vec<PathBuf>,
    class_dirs: Vec<PathBuf>,
}

fn is_source_root_directory(path: &Path) -> bool {
    let normalized = path.to_string_lossy().replace('\\', "/");
    let parts: Vec<&str> = normalized.split('/').collect();
    if parts.len() < 3 {
        return false;
    }
    let tail = &parts[parts.len() - 3..];
    tail[0].eq_ignore_ascii_case("src")
        && !tail[1].is_empty()
        && ["java", "kotlin", "groovy", "scala"]
            .iter()
            .any(|lang| tail[2].eq_ignore_ascii_case(lang))
}

fn collect_build_class_dirs(build_dir: &Path, out: &mut Vec<PathBuf>) {
    for relative in [
        "classes/java/main",
        "classes/java/test",
        "classes/kotlin/main",
        "classes/kotlin/test",
        "classes/groovy/main",
        "classes/groovy/test",
        "classes/scala/main",
        "classes/scala/test",
    ] {
        let path = build_dir.join(relative);
        if path.is_dir() && !out.iter().any(|existing| existing == &path) {
            out.push(path);
        }
    }
    if build_dir.file_name().and_then(|name| name.to_str()) == Some("target") {
        for relative in ["classes", "test-classes"] {
            let path = build_dir.join(relative);
            if path.is_dir() && !out.iter().any(|existing| existing == &path) {
                out.push(path);
            }
        }
    }
}

fn collect_project_files(root: &Path) -> ProjectFiles {
    let mut result = ProjectFiles::default();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .collect();
        children.sort();
        for path in children.into_iter().rev() {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            if path.is_dir() {
                if name == "build" || name == "target" {
                    collect_build_class_dirs(&path, &mut result.class_dirs);
                }
                if !SKIPPED_DIRS.contains(&name) {
                    if is_source_root_directory(&path) {
                        result.source_roots.push(path.clone());
                    }
                    stack.push(path);
                }
            } else if name.ends_with(".jar")
                && !name.ends_with("-sources.jar")
                && !name.ends_with("-javadoc.jar")
                && name != "gradle-wrapper.jar"
            {
                result.jars.push(path);
            } else if name == "pom.xml" {
                result.poms.push(path);
            } else if name == "build.gradle" || name == "build.gradle.kts" {
                result.gradle_scripts.push(path);
            } else if name == "libs.versions.toml" {
                result.catalogs.push(path);
            } else if name == "dependencies.lock" {
                result.locks.push(path);
            }
        }
    }
    result
}

fn attr_value(tag: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=");
    let start = tag.find(&needle)? + needle.len();
    let quote = tag[start..].chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let rest = &tag[start + quote.len_utf8()..];
    let end = rest.find(quote)?;
    Some(rest[..end].to_owned())
}

fn parse_classpath_file(root: &Path, config: &mut ProjectConfig) {
    let path = root.join(".classpath");
    let Ok(text) = fs::read_to_string(&path) else {
        return;
    };
    for segment in text.split('<').skip(1) {
        let tag = segment.split('>').next().unwrap_or(segment);
        if !tag.trim_start().starts_with("classpathentry") {
            continue;
        }
        let kind = attr_value(tag, "kind").unwrap_or_default();
        let entry_path = attr_value(tag, "path").unwrap_or_default();
        if entry_path.is_empty() {
            continue;
        }
        let resolved = if Path::new(&entry_path).is_absolute() {
            PathBuf::from(&entry_path)
        } else {
            root.join(&entry_path)
        };
        match kind.as_str() {
            "src" => {
                if resolved.is_dir() && !config.source_roots.iter().any(|p| p == &resolved) {
                    config.source_roots.push(resolved);
                }
            }
            "lib" => {
                if resolved.is_file() {
                    if resolved
                        .extension()
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("jar"))
                        && !config.jars.iter().any(|p| p == &resolved)
                    {
                        config.jars.push(resolved);
                    }
                } else if resolved.is_dir() && !config.class_dirs.iter().any(|p| p == &resolved) {
                    config.class_dirs.push(resolved);
                }
            }
            "output" if resolved.is_dir() && !config.class_dirs.iter().any(|p| p == &resolved) => {
                config.class_dirs.push(resolved);
            }
            _ => {}
        }
    }
}

fn tag_text(block: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = block.find(&open)? + open.len();
    let end = block[start..].find(&close)?;
    let value = block[start..start + end].trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_owned())
    }
}

fn strip_xml_block(text: &str, tag: &str) -> String {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut result = String::new();
    let mut rest = text;
    while let Some(position) = rest.find(&open) {
        result.push_str(&rest[..position]);
        let after = &rest[position..];
        let Some(open_end) = after.find('>') else {
            break;
        };
        if after[..=open_end].trim_end().ends_with("/>") {
            rest = &after[open_end + 1..];
            continue;
        }
        if let Some(end) = after.find(&close) {
            rest = &after[end + close.len()..];
        } else {
            rest = "";
            break;
        }
    }
    result.push_str(rest);
    result
}

fn extract_xml_block<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)?;
    Some(&text[start..start + end])
}

fn parse_xml_properties(text: &str) -> HashMap<String, String> {
    let mut properties = HashMap::new();
    let mut rest = text;
    while let Some(lt) = rest.find('<') {
        let after = &rest[lt + 1..];
        let Some(gt) = after.find('>') else {
            break;
        };
        let tag = after[..gt].trim();
        if tag.starts_with('/') || tag.ends_with('/') || tag.is_empty() {
            rest = &after[gt + 1..];
            continue;
        }
        let close = format!("</{tag}>");
        let body = &after[gt + 1..];
        if let Some(end) = body.find(&close) {
            let value = body[..end].trim();
            if !value.is_empty() {
                properties.insert(tag.to_owned(), value.to_owned());
            }
            rest = &body[end + close.len()..];
        } else {
            rest = &after[gt + 1..];
        }
    }
    properties
}

fn substitute_properties(value: &str, properties: &HashMap<String, String>) -> String {
    let mut current = value.to_owned();
    for _ in 0..6 {
        let Some(start) = current.find("${") else {
            break;
        };
        let Some(rel_end) = current[start + 2..].find('}') else {
            break;
        };
        let end = start + 2 + rel_end;
        let key = &current[start + 2..end];
        let Some(replacement) = properties.get(key) else {
            break;
        };
        current.replace_range(start..=end, replacement);
    }
    current
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Coordinate {
    group: String,
    artifact: String,
    version: String,
    classifier: Option<String>,
}

impl Coordinate {
    fn from_parts(parts: &[&str]) -> Option<Self> {
        if parts.len() < 3 || parts.len() > 4 {
            return None;
        }
        if parts.iter().enumerate().any(|(index, part)| {
            part.is_empty()
                || part.contains('$')
                || part.contains('@')
                || (index != 2 && part.contains('+'))
        }) {
            return None;
        }
        let classifier = parts.get(3).map(|value| (*value).to_owned());
        Some(Self {
            group: parts[0].to_owned(),
            artifact: parts[1].to_owned(),
            version: parts[2].to_owned(),
            classifier,
        })
    }
}

fn is_dynamic_version(version: &str) -> bool {
    let trimmed = version.trim();
    trimmed.ends_with('+')
        || trimmed.starts_with('[')
        || trimmed.starts_with('(')
        || matches!(
            trimmed,
            "LATEST" | "RELEASE" | "latest.release" | "latest.integration"
        )
}

fn compare_versions(left: &str, right: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let left = left.trim_start_matches('v');
    let right = right.trim_start_matches('v');
    let mut left_parts = left.split(['.', '-', '_']);
    let mut right_parts = right.split(['.', '-', '_']);
    loop {
        match (left_parts.next(), right_parts.next()) {
            (None, None) => return left.cmp(right),
            (Some(l), Some(r)) => {
                let ordering = match (l.parse::<u64>(), r.parse::<u64>()) {
                    (Ok(l), Ok(r)) => l.cmp(&r),
                    _ => l.cmp(r),
                };
                if ordering != Ordering::Equal {
                    return ordering;
                }
            }
            (Some(l), None) => {
                if l.parse::<u64>().is_ok_and(|value| value == 0) {
                    continue;
                }
                return Ordering::Greater;
            }
            (None, Some(r)) => {
                if r.parse::<u64>().is_ok_and(|value| value == 0) {
                    continue;
                }
                return Ordering::Less;
            }
        }
    }
}

fn version_in_range(version: &str, pattern: &str) -> bool {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return false;
    }
    if pattern == "LATEST" || pattern == "RELEASE" || pattern == "latest.integration" {
        return true;
    }
    if pattern == "latest.release" {
        return !version.ends_with("-SNAPSHOT");
    }
    if let Some(prefix) = pattern.strip_suffix('+') {
        return version.starts_with(prefix);
    }
    if (pattern.starts_with('[') || pattern.starts_with('('))
        && (pattern.ends_with(']') || pattern.ends_with(')'))
    {
        let lower_inclusive = pattern.starts_with('[');
        let upper_inclusive = pattern.ends_with(']');
        let inner = &pattern[1..pattern.len() - 1];
        let Some((lower, upper)) = inner.split_once(',') else {
            return compare_versions(version, inner.trim()) == std::cmp::Ordering::Equal;
        };
        let lower = lower.trim();
        let upper = upper.trim();
        if !lower.is_empty() {
            let ordering = compare_versions(version, lower);
            if ordering == std::cmp::Ordering::Less
                || (!lower_inclusive && ordering == std::cmp::Ordering::Equal)
            {
                return false;
            }
        }
        if !upper.is_empty() {
            let ordering = compare_versions(version, upper);
            if ordering == std::cmp::Ordering::Greater
                || (!upper_inclusive && ordering == std::cmp::Ordering::Equal)
            {
                return false;
            }
        }
        return true;
    }
    version == pattern
}

fn list_version_dirs(base: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(base) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            entry.file_type().is_ok_and(|file_type| file_type.is_dir())
                && !entry.file_name().to_string_lossy().starts_with('.')
        })
        .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
        .collect()
}

fn resolve_version_pattern(versions: &[String], pattern: &str) -> Option<String> {
    let mut candidates: Vec<&String> = versions
        .iter()
        .filter(|version| version_in_range(version, pattern))
        .collect();
    candidates.sort_by(|left, right| compare_versions(left, right));
    candidates.pop().cloned()
}

fn resolve_maven_version(repo: &Path, coordinate: &Coordinate) -> Option<String> {
    if !is_dynamic_version(&coordinate.version) {
        return Some(coordinate.version.clone());
    }
    let base = repo
        .join(coordinate.group.replace('.', "/"))
        .join(&coordinate.artifact);
    let versions = list_version_dirs(&base);
    resolve_version_pattern(&versions, &coordinate.version)
}

fn resolve_gradle_version(cache: &Path, coordinate: &Coordinate) -> Option<String> {
    if !is_dynamic_version(&coordinate.version) {
        return Some(coordinate.version.clone());
    }
    let base = cache.join(&coordinate.group).join(&coordinate.artifact);
    let versions = list_version_dirs(&base);
    resolve_version_pattern(&versions, &coordinate.version)
}

#[derive(Clone, Debug, Default)]
struct EffectivePom {
    properties: HashMap<String, String>,
    management: HashMap<(String, String), String>,
    dependencies: Vec<PomDependency>,
}

#[derive(Clone, Debug)]
struct PomDependency {
    group: String,
    artifact: String,
    version: String,
    scope: String,
    kind: String,
    classifier: Option<String>,
    optional: bool,
}

impl PomDependency {
    fn usable_transitively(&self) -> bool {
        !self.optional
            && !matches!(
                self.scope.as_str(),
                "test" | "provided" | "system" | "import"
            )
    }

    fn coordinate(&self) -> Coordinate {
        Coordinate {
            group: self.group.clone(),
            artifact: self.artifact.clone(),
            version: self.version.clone(),
            classifier: self.classifier.clone(),
        }
    }
}

fn parse_pom_dependency_block(
    block: &str,
    properties: &HashMap<String, String>,
    management: &HashMap<(String, String), String>,
) -> Vec<PomDependency> {
    let mut dependencies = Vec::new();
    let mut rest = block;
    while let Some(start) = rest.find("<dependency>") {
        let after = &rest[start + "<dependency>".len()..];
        let Some(end) = after.find("</dependency>") else {
            break;
        };
        let dependency = &after[..end];
        let group =
            tag_text(dependency, "groupId").map(|value| substitute_properties(&value, properties));
        let artifact = tag_text(dependency, "artifactId")
            .map(|value| substitute_properties(&value, properties));
        let version = tag_text(dependency, "version")
            .map(|value| substitute_properties(&value, properties))
            .or_else(|| match (&group, &artifact) {
                (Some(group), Some(artifact)) => {
                    management.get(&(group.clone(), artifact.clone())).cloned()
                }
                _ => None,
            });
        let scope = tag_text(dependency, "scope")
            .map(|value| substitute_properties(&value, properties))
            .unwrap_or_default()
            .to_ascii_lowercase();
        let kind = tag_text(dependency, "type")
            .map(|value| substitute_properties(&value, properties))
            .unwrap_or_else(|| "jar".to_owned())
            .to_ascii_lowercase();
        let classifier = tag_text(dependency, "classifier")
            .map(|value| substitute_properties(&value, properties))
            .filter(|value| !value.is_empty() && !value.contains('$'));
        let optional = tag_text(dependency, "optional")
            .map(|value| substitute_properties(&value, properties))
            .is_some_and(|value| value.eq_ignore_ascii_case("true"));
        if let (Some(group), Some(artifact), Some(version)) = (group, artifact, version)
            && !group.contains('$')
            && !artifact.contains('$')
            && !version.contains('$')
        {
            dependencies.push(PomDependency {
                group,
                artifact,
                version,
                scope,
                kind,
                classifier,
                optional,
            });
        }
        rest = &after[end + "</dependency>".len()..];
    }
    dependencies
}

fn parse_parent_coordinates(text: &str) -> Option<(String, String, String)> {
    let block = extract_xml_block(text, "parent")?;
    Some((
        tag_text(block, "groupId")?,
        tag_text(block, "artifactId")?,
        tag_text(block, "version")?,
    ))
}

fn parent_relative_path(parent_block: &str) -> Option<String> {
    let open = "<relativePath";
    let start = parent_block.find(open)?;
    let after = &parent_block[start + open.len()..];
    let gt = after.find('>')?;
    if after[..gt].trim_end().ends_with('/') {
        return Some(String::new());
    }
    let body = &after[gt + 1..];
    let end = body.find("</relativePath>")?;
    Some(body[..end].trim().to_owned())
}

fn resolve_parent_file(base_dir: &Path, parent_block: &str) -> Option<PathBuf> {
    let relative = parent_relative_path(parent_block).unwrap_or_else(|| "../pom.xml".to_owned());
    if relative.is_empty() {
        return None;
    }
    let candidate = base_dir.join(&relative);
    if candidate.is_file() {
        return Some(candidate);
    }
    if candidate.is_dir() {
        let pom = candidate.join("pom.xml");
        if pom.is_file() {
            return Some(pom);
        }
    }
    None
}

fn effective_pom(
    text: &str,
    repo: Option<&Path>,
    base_dir: Option<&Path>,
    visited: &mut HashSet<(String, String, String)>,
    visited_files: &mut HashSet<PathBuf>,
    depth: usize,
) -> EffectivePom {
    let parent_block = extract_xml_block(text, "parent");
    let parent = if let Some((group, artifact, version)) = parse_parent_coordinates(text)
        && depth < 8
    {
        let local_parent = base_dir
            .and_then(|base| parent_block.and_then(|block| resolve_parent_file(base, block)))
            .and_then(|parent_path| {
                if !visited_files.insert(parent_path.clone()) {
                    return None;
                }
                let parent_text = fs::read_to_string(&parent_path).ok()?;
                let parent_base = parent_path
                    .parent()
                    .map(|path| path.to_path_buf())
                    .unwrap_or_default();
                Some(effective_pom(
                    &parent_text,
                    repo,
                    Some(parent_base.as_path()),
                    visited,
                    visited_files,
                    depth + 1,
                ))
            });
        if let Some(local_parent) = local_parent {
            local_parent
        } else if let Some(repo) = repo
            && visited.insert((group.clone(), artifact.clone(), version.clone()))
        {
            let parent_path = m2_pom_path(repo, &group, &artifact, &version);
            fs::read_to_string(&parent_path)
                .ok()
                .map(|parent_text| {
                    let parent_base = parent_path
                        .parent()
                        .map(|path| path.to_path_buf())
                        .unwrap_or_default();
                    effective_pom(
                        &parent_text,
                        Some(repo),
                        Some(parent_base.as_path()),
                        visited,
                        visited_files,
                        depth + 1,
                    )
                })
                .unwrap_or_default()
        } else {
            EffectivePom::default()
        }
    } else {
        EffectivePom::default()
    };
    let without_parent = strip_xml_block(text, "parent");
    let without_management = strip_xml_block(&without_parent, "dependencyManagement");
    let without_build = strip_xml_block(&without_management, "build");
    let without_profiles = strip_xml_block(&without_build, "profiles");
    let header = strip_xml_block(&without_profiles, "dependencies");
    let mut properties = parent.properties.clone();
    if let Some(properties_block) = extract_xml_block(text, "properties") {
        for (key, value) in parse_xml_properties(properties_block) {
            properties.insert(key, value);
        }
    }
    let group = tag_text(&header, "groupId").or_else(|| properties.get("project.groupId").cloned());
    let artifact =
        tag_text(&header, "artifactId").or_else(|| properties.get("project.artifactId").cloned());
    let version =
        tag_text(&header, "version").or_else(|| properties.get("project.version").cloned());
    if let Some(group) = &group {
        properties.insert("project.groupId".to_owned(), group.clone());
    }
    if let Some(artifact) = &artifact {
        properties.insert("project.artifactId".to_owned(), artifact.clone());
    }
    if let Some(version) = &version {
        properties.insert("project.version".to_owned(), version.clone());
    }
    // Resolve properties that reference other properties (including inherited).
    for _ in 0..6 {
        let snapshot: Vec<(String, String)> = properties
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        for (key, value) in snapshot {
            let resolved = substitute_properties(&value, &properties);
            properties.insert(key, resolved);
        }
    }

    let mut management = parent.management.clone();
    if let Some(management_block) = extract_xml_block(&without_parent, "dependencyManagement")
        && let Some(dependencies) = extract_xml_block(management_block, "dependencies")
    {
        for dependency in parse_pom_dependency_block(dependencies, &properties, &management) {
            if dependency.scope == "import" {
                if dependency.kind == "pom"
                    && let Some(repo) = repo
                    && depth < 8
                    && visited.insert((
                        dependency.group.clone(),
                        dependency.artifact.clone(),
                        dependency.version.clone(),
                    ))
                {
                    let bom_path = m2_pom_path(
                        repo,
                        &dependency.group,
                        &dependency.artifact,
                        &dependency.version,
                    );
                    if let Ok(bom_text) = fs::read_to_string(&bom_path) {
                        let bom_base = bom_path
                            .parent()
                            .map(|path| path.to_path_buf())
                            .unwrap_or_default();
                        let bom = effective_pom(
                            &bom_text,
                            Some(repo),
                            Some(bom_base.as_path()),
                            visited,
                            visited_files,
                            depth + 1,
                        );
                        for (key, value) in bom.management {
                            management.insert(key, value);
                        }
                    }
                }
                continue;
            }
            management.insert(
                (dependency.group.clone(), dependency.artifact.clone()),
                dependency.version.clone(),
            );
        }
    }
    let local_dependencies = extract_xml_block(&without_profiles, "dependencies")
        .map(|block| parse_pom_dependency_block(block, &properties, &management))
        .unwrap_or_default();
    let mut dependencies = parent.dependencies;
    dependencies.extend(local_dependencies);
    EffectivePom {
        properties,
        management,
        dependencies,
    }
}

fn effective_pom_from_text(
    text: &str,
    repo: Option<&Path>,
    base_dir: Option<&Path>,
) -> EffectivePom {
    let mut visited = HashSet::new();
    let mut visited_files = HashSet::new();
    effective_pom(text, repo, base_dir, &mut visited, &mut visited_files, 0)
}

fn m2_pom_path(repo: &Path, group: &str, artifact: &str, version: &str) -> PathBuf {
    repo.join(group.replace('.', "/"))
        .join(artifact)
        .join(version)
        .join(format!("{artifact}-{version}.pom"))
}

fn parse_pom_dependencies(
    text: &str,
    m2_repo: Option<&Path>,
    base_dir: Option<&Path>,
) -> Vec<Coordinate> {
    effective_pom_from_text(text, m2_repo, base_dir)
        .dependencies
        .into_iter()
        .filter(|dependency| !matches!(dependency.scope.as_str(), "import" | "system"))
        .map(|dependency| dependency.coordinate())
        .collect()
}

fn normalize_catalog_alias(name: &str) -> String {
    name.trim()
        .trim_matches(|ch| ch == '"' || ch == '\'')
        .chars()
        .map(|ch| match ch {
            '-' | '_' => '.',
            other => other.to_ascii_lowercase(),
        })
        .collect()
}

fn strip_toml_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    for (index, ch) in line.char_indices() {
        match quote {
            Some(active) if ch == active => quote = None,
            Some(_) => {}
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch == '#' => return &line[..index],
            None => {}
        }
    }
    line
}

fn strip_slash_comments(text: &str) -> String {
    let mut result = String::new();
    for line in text.lines() {
        let mut quote: Option<char> = None;
        let mut cut = line.len();
        let mut chars = line.char_indices().peekable();
        while let Some((index, ch)) = chars.next() {
            match quote {
                Some(active) if ch == active => quote = None,
                Some(_) => {}
                None if ch == '"' || ch == '\'' => quote = Some(ch),
                None if ch == '/' && chars.peek().is_some_and(|(_, next)| *next == '/') => {
                    cut = index;
                    break;
                }
                None => {}
            }
        }
        result.push_str(&line[..cut]);
        result.push('\n');
    }
    result
}

fn parse_inline_toml_table(value: &str) -> HashMap<String, String> {
    let inner = value
        .trim()
        .trim_start_matches('{')
        .trim_end_matches('}')
        .trim();
    let mut fields = HashMap::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut parts = Vec::new();
    for ch in inner.chars() {
        match quote {
            Some(active) if ch == active => {
                quote = None;
                current.push(ch);
            }
            Some(_) => current.push(ch),
            None if ch == '"' || ch == '\'' => {
                quote = Some(ch);
                current.push(ch);
            }
            None if ch == ',' => {
                parts.push(std::mem::take(&mut current));
            }
            None => current.push(ch),
        }
    }
    if !current.trim().is_empty() {
        parts.push(current);
    }
    for part in parts {
        let Some((key, raw)) = part.split_once('=') else {
            continue;
        };
        let value = raw.trim().trim_matches('"').trim_matches('\'').to_owned();
        fields.insert(key.trim().to_owned(), value);
    }
    fields
}

/// Parses `gradle/libs.versions.toml` libraries into coordinates.
fn parse_version_catalog(text: &str) -> HashMap<String, Coordinate> {
    let mut section = String::new();
    let mut versions: HashMap<String, String> = HashMap::new();
    let mut libraries: Vec<(String, String)> = Vec::new();
    for raw_line in text.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_owned();
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = normalize_catalog_alias(key);
        let value = value.trim();
        if section == "versions" {
            versions.insert(key, value.trim_matches('"').trim_matches('\'').to_owned());
        } else if section == "libraries" {
            libraries.push((key, value.to_owned()));
        }
    }
    let mut coordinates = HashMap::new();
    for (key, value) in libraries {
        let mut group = None;
        let mut artifact = None;
        let mut version = None;
        if value.starts_with('{') {
            let fields = parse_inline_toml_table(&value);
            if let Some(module) = fields.get("module")
                && let Some((g, a)) = module.split_once(':')
            {
                group = Some(g.to_owned());
                artifact = Some(a.to_owned());
            } else {
                group = fields.get("group").cloned();
                artifact = fields.get("name").cloned();
            }
            version = fields.get("version").cloned().or_else(|| {
                fields.get("version.ref").and_then(|reference| {
                    versions.get(&normalize_catalog_alias(reference)).cloned()
                })
            });
        } else {
            let coordinate = value.trim_matches('"').trim_matches('\'');
            let parts: Vec<&str> = coordinate.split(':').collect();
            if let Some(parsed) = Coordinate::from_parts(&parts) {
                coordinates.insert(key, parsed);
                continue;
            }
        }
        if let (Some(group), Some(artifact), Some(version)) = (group, artifact, version)
            && !group.contains('$')
            && !artifact.contains('$')
            && !version.contains('$')
        {
            coordinates.insert(
                key,
                Coordinate {
                    group,
                    artifact,
                    version,
                    classifier: None,
                },
            );
        }
    }
    coordinates
}

fn collect_locked_versions(
    value: &serde_json::Value,
    locked: &mut HashMap<(String, String), String>,
) {
    let Some(object) = value.as_object() else {
        return;
    };
    for (key, child) in object {
        if let Some((group, artifact)) = key.split_once(':')
            && !group.is_empty()
            && !artifact.is_empty()
            && let Some(version) = child.get("locked").and_then(serde_json::Value::as_str)
            && !version.is_empty()
            && !version.contains('$')
        {
            locked.insert((group.to_owned(), artifact.to_owned()), version.to_owned());
        }
        collect_locked_versions(child, locked);
    }
}

fn parse_gradle_dependencies(
    text: &str,
    catalog: &HashMap<String, Coordinate>,
    locked: &HashMap<(String, String), String>,
) -> Vec<Coordinate> {
    const CONFIGS: &[&str] = &[
        "implementation",
        "api",
        "compileOnly",
        "runtimeOnly",
        "testImplementation",
        "testCompileOnly",
        "testRuntimeOnly",
        "annotationProcessor",
        "kapt",
        "compile",
        "testCompile",
    ];
    let text = strip_slash_comments(text);
    let mut coordinates = Vec::new();
    for config in CONFIGS {
        let mut search = 0usize;
        while let Some(found) = text[search..].find(config) {
            let start = search + found;
            let before_ok = start == 0
                || !text[..start]
                    .chars()
                    .next_back()
                    .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_');
            let after_name = start + config.len();
            let after_ok = text[after_name..]
                .chars()
                .next()
                .is_none_or(|ch| !(ch.is_ascii_alphanumeric() || ch == '_'));
            search = after_name;
            if !before_ok || !after_ok {
                continue;
            }
            let rest = text[after_name..].trim_start();
            let rest = rest.strip_prefix('(').unwrap_or(rest).trim_start();
            if let Some(accessor) = rest.strip_prefix("libs.") {
                let end = accessor
                    .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '.'))
                    .unwrap_or(accessor.len());
                let alias = normalize_catalog_alias(&accessor[..end]);
                if let Some(coordinate) = catalog.get(&alias) {
                    coordinates.push(coordinate.clone());
                }
                continue;
            }
            let Some(quote) = rest.chars().next().filter(|ch| *ch == '\'' || *ch == '"') else {
                continue;
            };
            let body = &rest[quote.len_utf8()..];
            let Some(end) = body.find(quote) else {
                continue;
            };
            let candidate = &body[..end];
            let parts: Vec<&str> = candidate.split(':').collect();
            if let Some(parsed) = Coordinate::from_parts(&parts) {
                coordinates.push(parsed);
            } else if parts.len() == 2 || (parts.len() == 3 && parts[2].is_empty()) {
                let group = parts[0];
                let artifact = parts[1];
                if let Some(version) = locked
                    .get(&(group.to_owned(), artifact.to_owned()))
                    .or_else(|| locked.get(&(group.to_owned(), artifact.to_owned())))
                {
                    coordinates.push(Coordinate {
                        group: group.to_owned(),
                        artifact: artifact.to_owned(),
                        version: version.clone(),
                        classifier: None,
                    });
                }
            }
        }
    }
    coordinates
}

fn m2_jar(repo: &Path, coordinate: &Coordinate) -> Option<PathBuf> {
    let classifier = coordinate
        .classifier
        .as_ref()
        .map(|classifier| format!("-{classifier}"))
        .unwrap_or_default();
    let directory = repo
        .join(coordinate.group.replace('.', "/"))
        .join(&coordinate.artifact)
        .join(&coordinate.version);
    let path = directory.join(format!(
        "{}-{}{}.jar",
        coordinate.artifact, coordinate.version, classifier
    ));
    if path.is_file() {
        return Some(path);
    }
    if let Some(base) = coordinate.version.strip_suffix("-SNAPSHOT") {
        let prefix = format!("{}-{base}-", coordinate.artifact);
        let suffix = format!("{classifier}.jar");
        let mut timestamped: Vec<PathBuf> = fs::read_dir(&directory)
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file()
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(&suffix))
            })
            .collect();
        timestamped.sort();
        if let Some(path) = timestamped.pop() {
            return Some(path);
        }
    }
    None
}

fn m2_pom_path_for(repo: &Path, coordinate: &Coordinate) -> Option<PathBuf> {
    let path = m2_pom_path(
        repo,
        &coordinate.group,
        &coordinate.artifact,
        &coordinate.version,
    );
    if path.is_file() {
        return Some(path);
    }
    if let Some(base) = coordinate.version.strip_suffix("-SNAPSHOT") {
        let directory = repo
            .join(coordinate.group.replace('.', "/"))
            .join(&coordinate.artifact)
            .join(&coordinate.version);
        let prefix = format!("{}-{base}-", coordinate.artifact);
        let mut timestamped: Vec<PathBuf> = fs::read_dir(directory)
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file()
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(".pom"))
            })
            .collect();
        timestamped.sort();
        return timestamped.pop();
    }
    None
}

fn gradle_cached_jar(cache: &Path, coordinate: &Coordinate) -> Option<PathBuf> {
    let dir = cache
        .join(&coordinate.group)
        .join(&coordinate.artifact)
        .join(&coordinate.version);
    let classifier = coordinate
        .classifier
        .as_ref()
        .map(|classifier| format!("-{classifier}"))
        .unwrap_or_default();
    let file_name = format!(
        "{}-{}{}.jar",
        coordinate.artifact, coordinate.version, classifier
    );
    let mut stack = vec![(dir, 0usize)];
    while let Some((current, depth)) = stack.pop() {
        if depth > 3 {
            continue;
        }
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push((path, depth + 1));
            } else if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name == file_name)
            {
                return Some(path);
            }
        }
    }
    None
}

fn push_unique(list: &mut Vec<PathBuf>, path: PathBuf) {
    if path.is_file() && !list.iter().any(|existing| existing == &path) {
        list.push(path);
    }
}

fn resolve_coordinates(
    coordinates: &[Coordinate],
    m2_repo: Option<&Path>,
    gradle_cache: Option<&Path>,
    jars: &mut Vec<PathBuf>,
) {
    let mut queue: VecDeque<Coordinate> = coordinates.iter().cloned().collect();
    let mut visited: HashSet<Coordinate> = HashSet::new();
    while let Some(coordinate) = queue.pop_front() {
        if !visited.insert(coordinate.clone()) {
            continue;
        }
        if visited.len() > 4096 {
            break;
        }
        let mut pom_text: Option<(String, Option<PathBuf>)> = None;
        let mut found_jar = false;
        if let Some(repo) = m2_repo {
            let m2_coordinate =
                resolve_maven_version(repo, &coordinate).map(|version| Coordinate {
                    version,
                    ..coordinate.clone()
                });
            if let Some(m2_coordinate) = m2_coordinate {
                if let Some(path) = m2_jar(repo, &m2_coordinate) {
                    push_unique(jars, path);
                    found_jar = true;
                }
                if let Some(pom_path) = m2_pom_path_for(repo, &m2_coordinate)
                    && let Ok(text) = fs::read_to_string(&pom_path)
                {
                    pom_text = Some((text, pom_path.parent().map(|p| p.to_path_buf())));
                }
            }
        }
        if !found_jar
            && let Some(cache) = gradle_cache
            && let Some(version) = resolve_gradle_version(cache, &coordinate)
            && let Some(path) = gradle_cached_jar(
                cache,
                &Coordinate {
                    version,
                    ..coordinate.clone()
                },
            )
        {
            push_unique(jars, path);
            if pom_text.is_none()
                && let Some(repo) = m2_repo
                && let Some(m2_coordinate) =
                    resolve_maven_version(repo, &coordinate).map(|version| Coordinate {
                        version,
                        ..coordinate.clone()
                    })
                && let Some(pom_path) = m2_pom_path_for(repo, &m2_coordinate)
                && let Ok(text) = fs::read_to_string(&pom_path)
            {
                pom_text = Some((text, pom_path.parent().map(|p| p.to_path_buf())));
            }
        }
        if let Some((text, base_dir)) = pom_text {
            for dependency in
                effective_pom_from_text(&text, m2_repo, base_dir.as_deref()).dependencies
            {
                if dependency.usable_transitively() {
                    queue.push_back(dependency.coordinate());
                }
            }
        }
    }
}

fn detect_jdk(config: &mut ProjectConfig, candidates: &[Option<PathBuf>]) {
    for candidate in candidates.iter().flatten() {
        let jmods = candidate.join("jmods");
        if jmods.is_dir()
            && fs::read_dir(&jmods).is_ok_and(|mut entries| {
                entries.any(|entry| {
                    entry.ok().is_some_and(|entry| {
                        entry
                            .path()
                            .extension()
                            .and_then(|ext| ext.to_str())
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("jmod"))
                    })
                })
            })
        {
            config.jmods_dir = Some(jmods);
            return;
        }
        for relative in ["jre/lib/rt.jar", "lib/rt.jar"] {
            let rt = candidate.join(relative);
            if rt.is_file() {
                push_unique(&mut config.rt_jars, rt);
            }
        }
        if !config.rt_jars.is_empty() {
            return;
        }
        for relative in ["lib/modules", "jre/lib/modules"] {
            let modules = candidate.join(relative);
            if modules.is_file() {
                config.modules_image = Some(modules);
                return;
            }
        }
    }
}

fn jdk_dir_name_matches(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "jdk", "jre", "java", "zulu", "temurin", "corretto", "liberica", "graalvm", "semeru",
        "adoptium", "openj9", "jbr",
    ]
    .iter()
    .any(|keyword| lower.contains(keyword))
}

fn discover_jdk_in_bases(bases: &[PathBuf]) -> Vec<PathBuf> {
    let mut result = Vec::new();
    for base in bases {
        let Ok(entries) = fs::read_dir(base) else {
            continue;
        };
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(jdk_dir_name_matches)
            })
            .collect();
        dirs.sort();
        for dir in dirs {
            if result.len() >= 64 {
                break;
            }
            let home = dir.join("Contents").join("Home");
            if home.is_dir() {
                result.push(home);
            }
            result.push(dir);
        }
    }
    result
}

fn standard_jdk_candidates() -> Vec<PathBuf> {
    let mut bases = Vec::new();
    if let Some(program_files) = env_dir("ProgramFiles") {
        for relative in [
            "Java",
            "Eclipse Adoptium",
            "AdoptOpenJDK",
            "Microsoft",
            "Zulu",
            "BellSoft",
            "Amazon Corretto",
        ] {
            bases.push(program_files.join(relative));
        }
        bases.push(program_files.join("BellSoft").join("LibericaJDK"));
    }
    if let Some(program_files_x86) = env_dir("ProgramFiles(x86)") {
        bases.push(program_files_x86.join("Java"));
    }
    if let Some(local_app_data) = env_dir("LOCALAPPDATA") {
        bases.push(local_app_data.join("Programs"));
    }
    if let Some(home) = home_dir() {
        bases.push(home.join(".jdks"));
        bases.push(home.join(".sdkman").join("candidates").join("java"));
    }
    for base in [
        "/usr/lib/jvm",
        "/usr/java",
        "/opt/java",
        "/Library/Java/JavaVirtualMachines",
    ] {
        bases.push(PathBuf::from(base));
    }
    discover_jdk_in_bases(&bases)
}

#[derive(Default, Clone, Debug)]
struct GeneratedInfo {
    roots_present: bool,
    output_present: bool,
    packages: HashSet<String>,
    generators_configured: bool,
}

static GENERATED_INFO: OnceLock<RwLock<GeneratedInfo>> = OnceLock::new();

fn generated_info_cell() -> &'static RwLock<GeneratedInfo> {
    GENERATED_INFO.get_or_init(|| RwLock::new(GeneratedInfo::default()))
}

fn generated_info_snapshot() -> GeneratedInfo {
    generated_info_cell()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn is_java_identifier_segment(segment: &str) -> bool {
    let mut chars = segment.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_alphabetic() || first == '_' || first == '$')
        && chars.all(|ch| ch.is_alphanumeric() || ch == '_' || ch == '$')
}

fn package_from_relative_path(path: &Path) -> Option<String> {
    let parts: Vec<&str> = path
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect();
    let java_index = parts.iter().rposition(|part| *part == "java")?;
    let suffix = &parts[java_index + 1..];
    if suffix.is_empty()
        || suffix
            .iter()
            .any(|segment| !is_java_identifier_segment(segment))
    {
        return None;
    }
    let first = suffix[0].chars().next()?;
    if !first.is_lowercase() {
        return None;
    }
    Some(suffix.join("."))
}

fn scan_generated_root(root: &Path, info: &mut GeneratedInfo) {
    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0usize;
    while let Some(dir) = stack.pop() {
        visited += 1;
        if visited > 20000 {
            break;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if file_type.is_dir() {
                if let Ok(relative) = path.strip_prefix(root)
                    && let Some(package) = package_from_relative_path(relative)
                {
                    info.packages.insert(package);
                }
                stack.push(path);
            } else if file_type.is_file()
                && path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("java"))
            {
                info.output_present = true;
                if let Ok(bytes) = fs::read(&path)
                    && let Ok(text) = std::str::from_utf8(&bytes[..bytes.len().min(16 * 1024)])
                {
                    for line in text.lines().take(80) {
                        let trimmed = line.trim();
                        if let Some(rest) = trimmed.strip_prefix("package ") {
                            if let Some(package) = rest.split(';').next() {
                                let package = package.trim();
                                if !package.is_empty() {
                                    info.packages.insert(package.to_owned());
                                }
                            }
                            break;
                        }
                    }
                }
            }
        }
    }
}

const GENERATOR_MARKERS: &[&str] = &[
    "openapi-generator",
    "swagger-codegen",
    "mapstruct",
    "immutables",
    "auto-value",
    "autovalue",
    "auto-service",
    "autoservice",
    "protobuf",
    "protoc",
    "antlr",
    "jaxb",
    "xjc",
    "querydsl",
    "dagger",
    "grpc",
    "avro",
    "jsonschema2pojo",
];

fn generators_configured(root: &Path) -> bool {
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        visited += 1;
        if depth > 3 || visited > 400 {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if file_type.is_dir() {
                if matches!(
                    name.as_str(),
                    ".git"
                        | ".gradle"
                        | ".mvn"
                        | ".idea"
                        | "node_modules"
                        | "target"
                        | "build"
                        | "out"
                ) {
                    continue;
                }
                stack.push((entry.path(), depth + 1));
            } else if file_type.is_file()
                && matches!(
                    name.as_str(),
                    "pom.xml" | "build.gradle" | "build.gradle.kts"
                )
                && let Ok(bytes) = fs::read(entry.path())
            {
                let text = String::from_utf8_lossy(&bytes[..bytes.len().min(2 * 1024 * 1024)]);
                let lower = text.to_ascii_lowercase();
                if GENERATOR_MARKERS
                    .iter()
                    .any(|marker| lower.contains(marker))
                {
                    return true;
                }
            }
        }
    }
    false
}

pub fn configure_generated(root: &Path) {
    let mut info = GeneratedInfo {
        generators_configured: generators_configured(root),
        ..GeneratedInfo::default()
    };
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut visited = 0usize;
    let mut generated_roots = Vec::new();
    while let Some((dir, depth)) = stack.pop() {
        visited += 1;
        if depth > 6 || visited > 2000 {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_dir() {
                continue;
            }
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if name == "generated"
                || name.starts_with("generated-")
                || name.starts_with("generated_")
            {
                generated_roots.push(path);
                continue;
            }
            if matches!(name.as_str(), "target" | "build" | "out") {
                if let Ok(children) = fs::read_dir(&path) {
                    for child in children.flatten() {
                        let child_name = child.file_name().to_string_lossy().to_ascii_lowercase();
                        if child.file_type().map(|t| t.is_dir()).unwrap_or(false)
                            && (child_name == "generated"
                                || child_name.starts_with("generated-")
                                || child_name.starts_with("generated_"))
                        {
                            generated_roots.push(child.path());
                        }
                    }
                }
                continue;
            }
            if matches!(
                name.as_str(),
                ".git" | ".gradle" | ".mvn" | ".idea" | "node_modules" | "bin" | "dist"
            ) {
                continue;
            }
            stack.push((path, depth + 1));
        }
    }
    for generated_root in generated_roots {
        info.roots_present = true;
        scan_generated_root(&generated_root, &mut info);
    }
    {
        let mut guard = generated_info_cell()
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = info;
    }
}

fn plausible_generated_package(package: &str) -> bool {
    package.split('.').any(|segment| {
        let segment = segment.to_ascii_lowercase();
        matches!(
            segment.as_str(),
            "gen"
                | "generated"
                | "proto"
                | "protobuf"
                | "grpc"
                | "openapi"
                | "swagger"
                | "jooq"
                | "querydsl"
                | "antlr"
                | "jaxb"
                | "immutables"
                | "mapper"
        )
    })
}

fn plausible_generated_type_name(name: &str) -> bool {
    let name = name.rsplit('.').next().unwrap_or(name);
    name.starts_with("AutoValue_")
        || name.starts_with("Immutable")
        || name.starts_with("Dagger")
        || name.starts_with("AutoService_")
        || name.ends_with("Impl")
        || name.ends_with("Builder")
        || name.ends_with("Mapper")
        || name.ends_with("Dto")
        || name.ends_with("DTO")
}

/// Whether an unresolved import may plausibly name a generated type.
pub fn import_may_be_generated(path: &str) -> bool {
    let info = generated_info_snapshot();
    let Some((package, simple)) = path.rsplit_once('.') else {
        return false;
    };
    if info.packages.contains(package) {
        return true;
    }
    if info.generators_configured {
        if !info.output_present
            && (plausible_generated_package(package) || plausible_generated_type_name(simple))
        {
            return true;
        }
        if info.output_present
            && info.packages.is_empty()
            && (plausible_generated_package(package) || plausible_generated_type_name(simple))
        {
            return true;
        }
    }
    if info.roots_present
        && !info.output_present
        && info.generators_configured
        && plausible_generated_type_name(simple)
    {
        return true;
    }
    false
}

/// Whether an unresolved simple type may plausibly be generated.
pub fn type_may_be_generated(package: &str, name: &str, generator_annotation: bool) -> bool {
    let info = generated_info_snapshot();
    let simple = name.rsplit('.').next().unwrap_or(name);
    if generator_annotation && plausible_generated_type_name(simple) {
        return true;
    }
    if info.packages.contains(package) {
        return true;
    }
    if info.generators_configured
        && !info.output_present
        && (plausible_generated_package(package) || plausible_generated_type_name(simple))
    {
        return true;
    }
    if info.generators_configured
        && info.output_present
        && info.packages.is_empty()
        && (plausible_generated_package(package) || plausible_generated_type_name(simple))
    {
        return true;
    }
    false
}

const GENERATOR_ANNOTATIONS: &[&str] = &[
    "Mapper",
    "AutoValue",
    "Immutable",
    "AutoService",
    "Component",
    "Module",
    "DaggerComponent",
];

/// Detects a known code-generator annotation in source text.
pub fn text_has_generator_annotation(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while let Some(found) = text[index..].find('@') {
        let mut cursor = index + found + 1;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        let start = cursor;
        while cursor < bytes.len()
            && (bytes[cursor].is_ascii_alphanumeric()
                || bytes[cursor] == b'_'
                || bytes[cursor] == b'$'
                || bytes[cursor] == b'.')
        {
            cursor += 1;
        }
        let full = &text[start..cursor];
        let simple = full.rsplit('.').next().unwrap_or(full);
        if GENERATOR_ANNOTATIONS.contains(&simple) {
            return true;
        }
        index = index + found + 1;
    }
    false
}

pub fn detect(root: &Path) -> ProjectConfig {
    configure_generated(root);
    let m2 = default_m2_repo();
    let gradle = default_gradle_cache();
    let mut candidates = vec![
        env_dir("ARRO_JLS_JDK_HOME"),
        env_dir("JAVA_HOME"),
        env_dir("IDE_JAVA_HOME"),
        env_dir("JDK_HOME"),
    ];
    candidates.extend(standard_jdk_candidates().into_iter().map(Some));
    detect_with(root, &candidates, m2.as_deref(), gradle.as_deref())
}

fn detect_with(
    root: &Path,
    jdk_candidates: &[Option<PathBuf>],
    m2_repo: Option<&Path>,
    gradle_cache: Option<&Path>,
) -> ProjectConfig {
    let mut config = ProjectConfig {
        root: root.to_path_buf(),
        ..Default::default()
    };
    for relative in [
        "src/main/java",
        "src/test/java",
        "src/main/kotlin",
        "src/test/kotlin",
        "src/main/groovy",
        "src/test/groovy",
        "src/main/scala",
        "src/test/scala",
        "src",
    ] {
        let path = root.join(relative);
        if path.is_dir() {
            config.source_roots.push(path);
        }
    }
    for relative in [
        "target/classes",
        "target/test-classes",
        "build/classes/java/main",
        "build/classes/java/test",
        "build/classes/kotlin/main",
        "build/classes/kotlin/test",
        "build/classes/groovy/main",
        "build/classes/groovy/test",
        "build/classes/scala/main",
        "build/classes/scala/test",
        "out/production/classes",
    ] {
        let path = root.join(relative);
        if path.is_dir() {
            config.class_dirs.push(path);
        }
    }
    parse_classpath_file(root, &mut config);

    // Project metadata is collected in a single filesystem pass.
    let project_files = collect_project_files(root);
    for source_root in &project_files.source_roots {
        if !config
            .source_roots
            .iter()
            .any(|existing| existing == source_root)
        {
            config.source_roots.push(source_root.clone());
        }
    }
    for class_dir in &project_files.class_dirs {
        if !config
            .class_dirs
            .iter()
            .any(|existing| existing == class_dir)
        {
            config.class_dirs.push(class_dir.clone());
        }
    }
    for jar in project_files.jars {
        push_unique(&mut config.jars, jar);
    }

    // Maven pom dependencies, resolved transitively from the local repository.
    let mut coordinates = Vec::new();
    for pom in &project_files.poms {
        if let Ok(text) = fs::read_to_string(pom) {
            coordinates.extend(parse_pom_dependencies(&text, m2_repo, pom.parent()));
        }
    }
    // Gradle version catalog + build script dependencies.
    let mut catalog: HashMap<String, Coordinate> = HashMap::new();
    for catalog_file in &project_files.catalogs {
        if let Ok(text) = fs::read_to_string(catalog_file) {
            catalog.extend(parse_version_catalog(&text));
        }
    }
    let mut locked: HashMap<(String, String), String> = HashMap::new();
    for lock in &project_files.locks {
        if let Ok(text) = fs::read_to_string(lock)
            && let Ok(value) = serde_json::from_str::<serde_json::Value>(&text)
        {
            collect_locked_versions(&value, &mut locked);
        }
    }
    for script in &project_files.gradle_scripts {
        if let Ok(text) = fs::read_to_string(script) {
            coordinates.extend(parse_gradle_dependencies(&text, &catalog, &locked));
        }
    }
    for ((group, artifact), version) in &locked {
        coordinates.push(Coordinate {
            group: group.clone(),
            artifact: artifact.clone(),
            version: version.clone(),
            classifier: None,
        });
    }
    let mut seen_coordinates: HashSet<Coordinate> = HashSet::new();
    coordinates.retain(|coordinate| seen_coordinates.insert(coordinate.clone()));
    resolve_coordinates(&coordinates, m2_repo, gradle_cache, &mut config.jars);

    detect_jdk(&mut config, jdk_candidates);
    config
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("arro-jls-project-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn detects_source_roots_local_jars_and_classpath_file() {
        let root = temp_root("layout");
        fs::create_dir_all(root.join("src/main/java")).unwrap();
        fs::create_dir_all(root.join("libs")).unwrap();
        fs::write(root.join("libs/local.jar"), b"jar").unwrap();
        fs::create_dir_all(root.join("target/classes")).unwrap();
        fs::write(root.join("target/classes/output.jar"), b"ignored").unwrap();
        fs::write(
            root.join(".classpath"),
            "<classpath><classpathentry kind=\"src\" path=\"src/extra\"/><classpathentry kind=\"lib\" path=\"libs/other.jar\"/></classpath>",
        )
        .unwrap();
        fs::write(root.join("libs/other.jar"), b"jar").unwrap();
        fs::create_dir_all(root.join("src/extra")).unwrap();
        fs::create_dir_all(root.join("modules/app/src/main/java")).unwrap();
        fs::create_dir_all(root.join("modules/lib/src/test/java")).unwrap();
        fs::write(root.join("settings.gradle"), "include 'app', 'lib'\n").unwrap();
        let config = detect_with(&root, &[], None, None);
        assert!(
            config
                .source_roots
                .iter()
                .any(|path| path.ends_with("src/main/java"))
        );
        assert!(
            config
                .source_roots
                .iter()
                .any(|path| path.ends_with("src/extra"))
        );
        assert!(
            config
                .source_roots
                .iter()
                .any(|path| path.ends_with("modules/app/src/main/java"))
        );
        assert!(
            config
                .source_roots
                .iter()
                .any(|path| path.ends_with("modules/lib/src/test/java"))
        );
        assert!(
            config
                .jars
                .iter()
                .any(|path| path.ends_with("libs/local.jar"))
        );
        assert!(
            config
                .jars
                .iter()
                .any(|path| path.ends_with("libs/other.jar"))
        );
        assert!(
            !config
                .jars
                .iter()
                .any(|path| path.to_string_lossy().contains("target"))
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn parses_maven_and_gradle_dependencies_and_resolves_local_repos() {
        let root = temp_root("deps");
        let m2 = root.join("m2");
        let gradle = root.join("gradle-cache");
        let pom = "<project><version>1.0.0</version><dependencies><dependency><groupId>com.example</groupId><artifactId>widgets</artifactId><version>2.3.4</version></dependency></dependencies></project>";
        let jar = m2.join("com/example/widgets/2.3.4/widgets-2.3.4.jar");
        fs::create_dir_all(jar.parent().unwrap()).unwrap();
        fs::write(&jar, b"jar").unwrap();
        fs::write(root.join("pom.xml"), pom).unwrap();

        let gradle_jar = gradle
            .join("org.demo")
            .join("lib")
            .join("1.2.3")
            .join("abcdef")
            .join("lib-1.2.3.jar");
        fs::create_dir_all(gradle_jar.parent().unwrap()).unwrap();
        fs::write(&gradle_jar, b"jar").unwrap();
        fs::write(
            root.join("build.gradle"),
            "dependencies {\n  implementation 'org.demo:lib:1.2.3'\n  testImplementation(\"junit:junit:4.13.2\")\n}\n",
        )
        .unwrap();

        let config = detect_with(&root, &[], Some(&m2), Some(&gradle));
        assert!(
            config.jars.iter().any(|path| path == &jar),
            "{:?}",
            config.jars
        );
        assert!(
            config.jars.iter().any(|path| path == &gradle_jar),
            "{:?}",
            config.jars
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn resolves_transitive_maven_dependencies_and_gradle_version_catalogs() {
        let base = temp_root("transitive");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let m2 = base.join("m2");
        let gradle = base.join("gradle-cache");
        let write_jar = |group: &str, artifact: &str, version: &str| -> PathBuf {
            let path = m2
                .join(group.replace('.', "/"))
                .join(artifact)
                .join(version)
                .join(format!("{artifact}-{version}.jar"));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"jar").unwrap();
            path
        };
        let write_pom = |group: &str, artifact: &str, version: &str, body: &str| {
            let path = m2
                .join(group.replace('.', "/"))
                .join(artifact)
                .join(version)
                .join(format!("{artifact}-{version}.pom"));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        };

        let app_jar = write_jar("org.test", "app", "1.0");
        write_pom(
            "org.test",
            "app",
            "1.0",
            "<project><groupId>org.test</groupId><artifactId>app</artifactId><version>1.0</version><dependencies><dependency><groupId>org.test</groupId><artifactId>lib</artifactId><version>2.0</version></dependency></dependencies></project>",
        );
        let lib_jar = write_jar("org.test", "lib", "2.0");
        write_pom(
            "org.test",
            "lib",
            "2.0",
            "<project><groupId>org.test</groupId><artifactId>lib</artifactId><version>2.0</version><properties><base.version>3.0</base.version></properties><dependencies><dependency><groupId>org.test</groupId><artifactId>base</artifactId><version>${base.version}</version></dependency><dependency><groupId>org.test</groupId><artifactId>testskip</artifactId><version>1.0</version><scope>test</scope></dependency><dependency><groupId>org.test</groupId><artifactId>optskip</artifactId><version>1.0</version><optional>true</optional></dependency><dependency><groupId>org.test</groupId><artifactId>provskip</artifactId><version>1.0</version><scope>provided</scope></dependency></dependencies></project>",
        );
        let base_jar = write_jar("org.test", "base", "3.0");
        let _ = write_jar("org.test", "testskip", "1.0");
        let _ = write_jar("org.test", "optskip", "1.0");
        let _ = write_jar("org.test", "provskip", "1.0");

        fs::write(
            root.join("pom.xml"),
            "<project><parent><groupId>org.test</groupId><artifactId>parent</artifactId><version>9.9</version></parent><groupId>app</groupId><artifactId>root</artifactId><version>1.0</version><dependencies><dependency><groupId>org.test</groupId><artifactId>app</artifactId><version>1.0</version></dependency></dependencies></project>",
        )
        .unwrap();

        fs::create_dir_all(root.join("gradle")).unwrap();
        fs::write(
            root.join("gradle/libs.versions.toml"),
            "[versions]\ndemo = \"1.2.3\"\n\n[libraries]\ndemo-lib = { module = \"org.demo:demo-lib\", version.ref = \"demo\" }\n",
        )
        .unwrap();
        fs::write(
            root.join("build.gradle"),
            "dependencies {\n  implementation(libs.demo.lib)\n  // implementation(libs.commented.out)\n}\n",
        )
        .unwrap();
        let demo_jar = gradle
            .join("org.demo")
            .join("demo-lib")
            .join("1.2.3")
            .join("hash")
            .join("demo-lib-1.2.3.jar");
        fs::create_dir_all(demo_jar.parent().unwrap()).unwrap();
        fs::write(&demo_jar, b"jar").unwrap();

        let config = detect_with(&root, &[], Some(&m2), Some(&gradle));
        for expected in [&app_jar, &lib_jar, &base_jar, &demo_jar] {
            assert!(
                config.jars.contains(expected),
                "missing {expected:?} in {:?}",
                config.jars
            );
        }
        for skipped in ["testskip", "optskip", "provskip", "commented"] {
            assert!(
                !config
                    .jars
                    .iter()
                    .any(|path| path.to_string_lossy().contains(skipped)),
                "unexpected transitive dependency {skipped}: {:?}",
                config.jars
            );
        }
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn resolves_dynamic_and_snapshot_versions() {
        let base = temp_root("dynamic");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let m2 = base.join("m2");
        let gradle = base.join("gradle-cache");
        for version in ["1.0.0", "1.2.0", "2.0.0"] {
            let path = m2
                .join("com/dyn/lib")
                .join(version)
                .join(format!("lib-{version}.jar"));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"jar").unwrap();
        }
        let snapshot_jar = m2.join("com/dyn/snap/1.0-SNAPSHOT/snap-1.0-20240101.100000-1.jar");
        fs::create_dir_all(snapshot_jar.parent().unwrap()).unwrap();
        fs::write(&snapshot_jar, b"jar").unwrap();
        fs::write(
            root.join("pom.xml"),
            "<project><groupId>com.dyn</groupId><artifactId>app</artifactId><version>1.0</version><dependencies><dependency><groupId>com.dyn</groupId><artifactId>lib</artifactId><version>[1.0,2.0)</version></dependency><dependency><groupId>com.dyn</groupId><artifactId>snap</artifactId><version>1.0-SNAPSHOT</version></dependency></dependencies></project>",
        )
        .unwrap();

        for version in ["1.0", "1.4"] {
            let path = gradle
                .join("org.gradle/dynlib")
                .join(version)
                .join("hash")
                .join(format!("dynlib-{version}.jar"));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"jar").unwrap();
        }
        fs::write(
            root.join("build.gradle"),
            "dependencies {\n  implementation 'org.gradle:dynlib:1.+'\n}\n",
        )
        .unwrap();

        let config = detect_with(&root, &[], Some(&m2), Some(&gradle));
        assert!(
            config
                .jars
                .iter()
                .any(|path| path.ends_with("com/dyn/lib/1.2.0/lib-1.2.0.jar")),
            "{:?}",
            config.jars
        );
        assert!(
            !config
                .jars
                .iter()
                .any(|path| path.to_string_lossy().contains("2.0.0")),
            "{:?}",
            config.jars
        );
        assert!(config.jars.contains(&snapshot_jar), "{:?}", config.jars);
        assert!(
            config
                .jars
                .iter()
                .any(|path| path.to_string_lossy().ends_with("dynlib-1.4.jar")),
            "{:?}",
            config.jars
        );
        assert!(
            !config
                .jars
                .iter()
                .any(|path| path.to_string_lossy().ends_with("dynlib-1.0.jar")),
            "{:?}",
            config.jars
        );
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn resolves_maven_parent_bom_imports_properties_and_classifiers() {
        let base = temp_root("maven-bom");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let m2 = base.join("m2");
        let gradle = base.join("gradle-cache");
        let write_pom = |group: &str, artifact: &str, version: &str, body: &str| {
            let path = m2
                .join(group.replace('.', "/"))
                .join(artifact)
                .join(version)
                .join(format!("{artifact}-{version}.pom"));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        };
        write_pom(
            "com.test",
            "parent",
            "1.0",
            "<project><groupId>com.test</groupId><artifactId>parent</artifactId><version>1.0</version><packaging>pom</packaging><properties><lib.version>2.0</lib.version><managed.version>3.0</managed.version></properties><dependencyManagement><dependencies><dependency><groupId>com.test</groupId><artifactId>managed</artifactId><version>${managed.version}</version></dependency></dependencies></dependencyManagement><dependencies><dependency><groupId>com.test</groupId><artifactId>inherited</artifactId><version>2.0</version></dependency></dependencies></project>",
        );
        write_pom(
            "com.test",
            "bom",
            "4.0",
            "<project><groupId>com.test</groupId><artifactId>bom</artifactId><version>4.0</version><packaging>pom</packaging><properties><bomdep.version>5.0</bomdep.version></properties><dependencyManagement><dependencies><dependency><groupId>com.test</groupId><artifactId>bomdep</artifactId><version>${bomdep.version}</version></dependency></dependencies></dependencyManagement></project>",
        );
        let create_jar = |artifact: &str, version: &str, classifier: Option<&str>| -> PathBuf {
            let suffix = classifier
                .map(|classifier| format!("-{classifier}"))
                .unwrap_or_default();
            let path = m2
                .join("com/test")
                .join(artifact)
                .join(version)
                .join(format!("{artifact}-{version}{suffix}.jar"));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"jar").unwrap();
            path
        };
        let lib_jar = create_jar("lib", "2.0", None);
        let managed_jar = create_jar("managed", "3.0", None);
        let bom_jar = create_jar("bomdep", "5.0", None);
        let inherited_jar = create_jar("inherited", "2.0", None);
        let native_jar = create_jar("native", "1.2.3", Some("linux-x86_64"));

        fs::write(
            root.join("pom.xml"),
            "<project><parent><groupId>com.test</groupId><artifactId>parent</artifactId><version>1.0</version></parent><artifactId>app</artifactId><version>1.0</version><dependencyManagement><dependencies><dependency><groupId>com.test</groupId><artifactId>bom</artifactId><version>4.0</version><type>pom</type><scope>import</scope></dependency></dependencies></dependencyManagement><dependencies><dependency><groupId>com.test</groupId><artifactId>lib</artifactId><version>${lib.version}</version></dependency><dependency><groupId>com.test</groupId><artifactId>managed</artifactId></dependency><dependency><groupId>com.test</groupId><artifactId>bomdep</artifactId></dependency><dependency><groupId>com.test</groupId><artifactId>native</artifactId><version>1.2.3</version><classifier>linux-x86_64</classifier></dependency></dependencies></project>",
        )
        .unwrap();

        fs::write(
            root.join("build.gradle"),
            "dependencies {\n  implementation 'org.demo:native:9.9:arm64'\n}\n",
        )
        .unwrap();
        let gradle_classifier_jar = gradle
            .join("org.demo")
            .join("native")
            .join("9.9")
            .join("hash")
            .join("native-9.9-arm64.jar");
        fs::create_dir_all(gradle_classifier_jar.parent().unwrap()).unwrap();
        fs::write(&gradle_classifier_jar, b"jar").unwrap();

        let config = detect_with(&root, &[], Some(&m2), Some(&gradle));
        for expected in [
            &lib_jar,
            &managed_jar,
            &bom_jar,
            &inherited_jar,
            &native_jar,
            &gradle_classifier_jar,
        ] {
            assert!(
                config.jars.contains(expected),
                "missing {expected:?} in {:?}",
                config.jars
            );
        }
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn discovers_standard_jdk_installations() {
        let base = temp_root("jdk-discovery");
        let candidates_root = base.join("Programs");
        let jdk = candidates_root.join("temurin-21-jdk");
        fs::create_dir_all(jdk.join("jmods")).unwrap();
        fs::write(jdk.join("jmods/java.base.jmod"), b"jmod").unwrap();
        let unrelated = candidates_root.join("SomeOtherApp");
        fs::create_dir_all(&unrelated).unwrap();
        let discovered = discover_jdk_in_bases(&[candidates_root]);
        assert!(discovered.contains(&jdk), "{discovered:?}");
        assert!(!discovered.contains(&unrelated), "{discovered:?}");
        let mut config = ProjectConfig::default();
        detect_jdk(&mut config, &[Some(jdk.clone())]);
        assert_eq!(config.jmods_dir, Some(jdk.join("jmods")));
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn resolves_maven_relative_parent_and_settings_repository() {
        let base = temp_root("relative-parent");
        let root = base.join("root");
        let app = root.join("app");
        let m2 = base.join("m2");
        fs::create_dir_all(&app).unwrap();
        let managed_jar = m2.join("com/test/managed/2.5/managed-2.5.jar");
        fs::create_dir_all(managed_jar.parent().unwrap()).unwrap();
        fs::write(&managed_jar, b"jar").unwrap();
        fs::write(
            root.join("pom.xml"),
            "<project><groupId>com.test</groupId><artifactId>parent</artifactId><version>1.0</version><packaging>pom</packaging><properties><managed.version>2.5</managed.version></properties><dependencyManagement><dependencies><dependency><groupId>com.test</groupId><artifactId>managed</artifactId><version>${managed.version}</version></dependency></dependencies></dependencyManagement></project>",
        )
        .unwrap();
        fs::write(
            app.join("pom.xml"),
            "<project><parent><groupId>com.test</groupId><artifactId>parent</artifactId><version>1.0</version><relativePath>../pom.xml</relativePath></parent><artifactId>app</artifactId><version>1.0</version><dependencies><dependency><groupId>com.test</groupId><artifactId>managed</artifactId></dependency></dependencies></project>",
        )
        .unwrap();
        let config = detect_with(&root, &[], Some(&m2), None);
        assert!(
            config.jars.contains(&managed_jar),
            "relative parent dependencyManagement not applied: {:?}",
            config.jars
        );

        let home = base.join("home");
        let settings =
            "<settings><localRepository>${user.home}/custom-repo</localRepository></settings>";
        assert_eq!(
            parse_local_repository(settings, Some(&home)),
            Some(home.join("custom-repo"))
        );
        assert_eq!(
            parse_local_repository("<settings></settings>", Some(&home)),
            None
        );
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn detects_jmods_and_legacy_rt_jar() {
        let root = temp_root("jdk");
        let jdk = root.join("jdk");
        fs::create_dir_all(jdk.join("jmods")).unwrap();
        fs::write(jdk.join("jmods/java.base.jmod"), b"jmod").unwrap();
        let mut config = ProjectConfig::default();
        detect_jdk(&mut config, &[Some(jdk.clone())]);
        assert_eq!(config.jmods_dir, Some(jdk.join("jmods")));

        let jdk8 = root.join("jdk8");
        fs::create_dir_all(jdk8.join("jre/lib")).unwrap();
        fs::write(jdk8.join("jre/lib/rt.jar"), b"rt").unwrap();
        let mut config = ProjectConfig::default();
        detect_jdk(&mut config, &[Some(jdk8.clone())]);
        assert_eq!(config.jmods_dir, None);
        assert_eq!(config.rt_jars, vec![jdk8.join("jre/lib/rt.jar")]);

        let jimage_jdk = root.join("jimage-jdk");
        fs::create_dir_all(jimage_jdk.join("lib")).unwrap();
        fs::write(jimage_jdk.join("lib/modules"), b"modules").unwrap();
        let mut config = ProjectConfig::default();
        detect_jdk(&mut config, &[Some(jimage_jdk.clone())]);
        assert_eq!(config.modules_image, Some(jimage_jdk.join("lib/modules")));
        let _ = fs::remove_dir_all(root);
    }
}
