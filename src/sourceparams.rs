//! Lazy parameter-name lookup for external JDK/classpath methods whose class
//! files lack `MethodParameters`. Names are read from `-sources.jar` or the
//! JDK `src.zip` only when a signature is actually rendered.
#![allow(clippy::collapsible_if)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Clone, Debug)]
struct ParamDecl {
    name: Option<String>,
    type_hint: String,
}

#[derive(Clone, Debug, Default)]
struct TypeDeclInfo {
    methods: HashMap<String, Vec<Vec<ParamDecl>>>,
    constructors: Vec<Vec<ParamDecl>>,
}

#[derive(Clone, Debug, Default)]
struct SourceFileIndex {
    types: HashMap<String, TypeDeclInfo>,
}

type Cache = Mutex<HashMap<String, Option<Arc<SourceFileIndex>>>>;
type OriginCache = Mutex<HashMap<String, Option<crate::builtins::ExternalOrigin>>>;
struct QueryEntry {
    is_constructor: bool,
    arity: usize,
    hints: String,
    result: Option<Arc<Vec<String>>>,
}

type QueryCache = Mutex<HashMap<String, HashMap<String, Vec<QueryEntry>>>>;
type ArchiveCache = Mutex<HashMap<PathBuf, Option<Arc<crate::archive::Archive>>>>;

fn cache() -> &'static Cache {
    static CACHE: OnceLock<Cache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn origin_cache() -> &'static OriginCache {
    static CACHE: OnceLock<OriginCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn query_cache() -> &'static QueryCache {
    static CACHE: OnceLock<QueryCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn archive_cache() -> &'static ArchiveCache {
    static CACHE: OnceLock<ArchiveCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Drops all cached source indexes and lookups (called when the project
/// classpath or JDK configuration changes).
pub fn clear() {
    if let Ok(mut cache) = cache().lock() {
        cache.clear();
    }
    if let Ok(mut cache) = origin_cache().lock() {
        cache.clear();
    }
    if let Ok(mut cache) = query_cache().lock() {
        cache.clear();
    }
    if let Ok(mut cache) = archive_cache().lock() {
        cache.clear();
    }
}

fn open_archive(path: &std::path::Path) -> Option<Arc<crate::archive::Archive>> {
    if let Ok(cache) = archive_cache().lock() {
        if let Some(found) = cache.get(path) {
            return found.clone();
        }
    }
    let archive = crate::archive::Archive::open_all(path).map(Arc::new);
    if let Ok(mut cache) = archive_cache().lock() {
        if cache.len() > 8 {
            cache.clear();
        }
        cache.insert(path.to_path_buf(), archive.clone());
    }
    archive
}

fn cached_origin(fqn: &str) -> Option<crate::builtins::ExternalOrigin> {
    if let Ok(cache) = origin_cache().lock() {
        if let Some(found) = cache.get(fqn) {
            return found.clone();
        }
    }
    let origin = crate::builtins::external_class_origin(fqn);
    if let Ok(mut cache) = origin_cache().lock() {
        if cache.len() > 4096 {
            cache.clear();
        }
        cache.insert(fqn.to_owned(), origin.clone());
    }
    origin
}

fn source_archive_for(
    origin: &crate::builtins::ExternalOrigin,
) -> Option<(PathBuf, Option<String>)> {
    use crate::builtins::ExternalKind;
    match origin.kind {
        ExternalKind::Jar => {
            let file_name = origin.archive.file_name()?.to_str()?;
            let stem = file_name.strip_suffix(".jar")?;
            let candidate = origin.archive.with_file_name(format!("{stem}-sources.jar"));
            if candidate.is_file() {
                Some((candidate, None))
            } else {
                None
            }
        }
        ExternalKind::Jmod => {
            let jdk = origin.archive.parent()?.parent()?;
            let candidate = jdk.join("lib").join("src.zip");
            candidate
                .is_file()
                .then(|| (candidate, origin.module.clone()))
        }
        ExternalKind::JImage => {
            let lib = origin.archive.parent()?;
            let candidate = lib.join("src.zip");
            candidate
                .is_file()
                .then(|| (candidate, origin.module.clone()))
        }
    }
}

fn relative_type_path(fqn: &str, outer_name: &str) -> Vec<String> {
    let parts: Vec<&str> = fqn.split('.').collect();
    if let Some(position) = parts.iter().rposition(|part| *part == outer_name) {
        parts[position..]
            .iter()
            .map(|part| (*part).to_owned())
            .collect()
    } else {
        vec![outer_name.to_owned()]
    }
}

fn type_hint(type_part: &str) -> String {
    let mut out = String::new();
    let mut angle = 0i32;
    for ch in type_part.chars() {
        match ch {
            '<' => angle += 1,
            '>' => angle = (angle - 1).max(0),
            _ if angle == 0 => out.push(ch),
            _ => {}
        }
    }
    let trimmed = out
        .trim()
        .trim_end_matches("...")
        .trim_end_matches("[]")
        .trim();
    let hint = trimmed
        .rsplit(|ch: char| ch.is_whitespace() || ch == '.' || ch == '$')
        .next()
        .unwrap_or("")
        .trim_end_matches("[]")
        .trim_end_matches('.')
        .trim();
    hint.to_owned()
}

fn split_params(inner: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut angle = 0i32;
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let mut brace = 0i32;
    for (index, ch) in inner.char_indices() {
        match ch {
            '<' => angle += 1,
            '>' => angle = (angle - 1).max(0),
            '(' => paren += 1,
            ')' => paren = (paren - 1).max(0),
            '[' => bracket += 1,
            ']' => bracket = (bracket - 1).max(0),
            '{' => brace += 1,
            '}' => brace = (brace - 1).max(0),
            ',' if angle == 0 && paren == 0 && bracket == 0 && brace == 0 => {
                parts.push(&inner[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(&inner[start..]);
    parts
}

fn param_decl(part: &str) -> Option<ParamDecl> {
    let mut rest = part.trim();
    if rest.is_empty() {
        return None;
    }
    // C-style array brackets after the parameter name.
    loop {
        let trimmed = rest.trim_end();
        if let Some(stripped) = trimmed.strip_suffix("[]") {
            rest = stripped.trim_end();
        } else {
            rest = trimmed;
            break;
        }
    }
    let end = rest.len();
    let mut start = end;
    for (index, ch) in rest.char_indices().rev() {
        if crate::java::is_ident_continue(ch) {
            start = index;
        } else {
            break;
        }
    }
    let name = if start < end
        && rest[start..]
            .chars()
            .next()
            .is_some_and(crate::java::is_ident_start)
    {
        Some(rest[start..end].to_owned())
    } else {
        None
    };
    let type_part = match &name {
        Some(_) => &rest[..start],
        None => rest,
    };
    Some(ParamDecl {
        name,
        type_hint: type_hint(type_part),
    })
}

fn detail_params(detail: &str) -> Option<Vec<ParamDecl>> {
    let open = detail.find('(')?;
    let mut depth = 0i32;
    let mut close = None;
    for (offset, ch) in detail[open..].char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(open + offset);
                    break;
                }
            }
            _ => {}
        }
    }
    let close = close?;
    let inner = &detail[open + 1..close];
    if inner.trim().is_empty() {
        return Some(Vec::new());
    }
    Some(
        split_params(inner)
            .into_iter()
            .filter_map(param_decl)
            .collect(),
    )
}

fn type_paths(index: &crate::java::JavaIndex) -> HashMap<usize, String> {
    let mut paths = HashMap::new();
    for (symbol_index, symbol) in index.symbols.iter().enumerate() {
        if !symbol.kind.is_type() {
            continue;
        }
        let mut chain = vec![symbol.name.clone()];
        let mut parent = symbol.parent;
        let mut guard = 0;
        while let Some(parent_index) = parent {
            if guard > 32 {
                break;
            }
            guard += 1;
            let parent_symbol = &index.symbols[parent_index];
            if parent_symbol.kind.is_type() {
                chain.push(parent_symbol.name.clone());
            }
            parent = parent_symbol.parent;
        }
        chain.reverse();
        paths.insert(symbol_index, chain.join("."));
    }
    paths
}

fn index_source(text: &str) -> Option<SourceFileIndex> {
    let index = crate::java::parse(text);
    let paths = type_paths(&index);
    let mut source = SourceFileIndex::default();
    for (symbol_index, symbol) in index.symbols.iter().enumerate() {
        match symbol.kind {
            crate::java::SymbolKind::Method => {
                let Some(path) = symbol.parent.and_then(|parent| paths.get(&parent)) else {
                    continue;
                };
                let Some(params) = detail_params(&symbol.detail) else {
                    continue;
                };
                source
                    .types
                    .entry(path.clone())
                    .or_default()
                    .methods
                    .entry(symbol.name.clone())
                    .or_default()
                    .push(params);
            }
            crate::java::SymbolKind::Constructor => {
                let Some(path) = symbol.parent.and_then(|parent| paths.get(&parent)) else {
                    continue;
                };
                let Some(params) = detail_params(&symbol.detail) else {
                    continue;
                };
                source
                    .types
                    .entry(path.clone())
                    .or_default()
                    .constructors
                    .push(params);
            }
            crate::java::SymbolKind::Record => {
                let Some(path) = paths.get(&symbol_index) else {
                    continue;
                };
                let Some(params) = detail_params(&symbol.detail) else {
                    continue;
                };
                if !params.is_empty() {
                    source
                        .types
                        .entry(path.clone())
                        .or_default()
                        .constructors
                        .push(params);
                }
            }
            _ => {}
        }
    }
    Some(source)
}

fn load_source_index(fqn: &str) -> Option<Arc<SourceFileIndex>> {
    let origin = cached_origin(fqn)?;
    let class_stem = origin.entry.strip_suffix(".class")?;
    let outer = class_stem.split('$').next()?;
    let source_relative = format!("{outer}.java");
    let (source_archive, module) = source_archive_for(&origin)?;
    let key = format!("{}::{}", source_archive.display(), source_relative);
    if let Ok(cache) = cache().lock() {
        if let Some(found) = cache.get(&key) {
            return found.clone();
        }
    }
    let text = open_archive(&source_archive).and_then(|archive| {
        let mut candidates = Vec::new();
        if let Some(module) = module.as_deref().filter(|module| !module.is_empty()) {
            candidates.push(format!("{module}/{source_relative}"));
        }
        candidates.push(source_relative.clone());
        candidates
            .iter()
            .find_map(|candidate| archive.read_entry(candidate))
    });
    let result = text
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|text| index_source(&text))
        .map(Arc::new);
    if let Ok(mut cache) = cache().lock() {
        if cache.len() > 256 {
            cache.clear();
        }
        cache.insert(key, result.clone());
    }
    result
}

fn choose_params(
    overloads: &[Vec<ParamDecl>],
    arity: usize,
    type_hints: &str,
) -> Option<Arc<Vec<String>>> {
    let matching: Vec<&Vec<ParamDecl>> = overloads
        .iter()
        .filter(|params| params.len() == arity)
        .collect();
    if matching.is_empty() {
        return None;
    }
    let hints: Vec<&str> = type_hints.split(',').collect();
    let best = matching
        .iter()
        .max_by_key(|params| {
            params
                .iter()
                .zip(hints.iter())
                .filter(|(decl, hint)| {
                    hint.is_empty()
                        || decl.type_hint.eq_ignore_ascii_case(hint)
                        || decl
                            .type_hint
                            .rsplit(['.', '$'])
                            .next()
                            .is_some_and(|simple| simple.eq_ignore_ascii_case(hint))
                })
                .count()
        })
        .copied()?;
    let names: Vec<String> = best
        .iter()
        .enumerate()
        .map(|(index, decl)| decl.name.clone().unwrap_or_else(|| format!("arg{index}")))
        .collect();
    if names.iter().all(|name| name.starts_with("arg")) {
        return None;
    }
    Some(Arc::new(names))
}

/// Looks up source parameter names for a member of an external class.
pub fn parameter_names(
    fqn: &str,
    member_name: &str,
    is_constructor: bool,
    arity: usize,
    type_hints: &str,
) -> Option<Arc<Vec<String>>> {
    if arity == 0 || !fqn.contains('.') {
        return None;
    }
    if let Ok(cache) = query_cache().lock() {
        if let Some(found) = cache
            .get(fqn)
            .and_then(|by_member| by_member.get(member_name))
            .and_then(|entries| {
                entries.iter().find(|entry| {
                    entry.is_constructor == is_constructor
                        && entry.arity == arity
                        && entry.hints == type_hints
                })
            })
        {
            return found.result.clone();
        }
    }
    let result = parameter_names_inner(fqn, member_name, is_constructor, arity, type_hints);
    if let Ok(mut cache) = query_cache().lock() {
        let total: usize = cache.values().map(|map| map.len()).sum();
        if total > 4096 {
            cache.clear();
        }
        cache
            .entry(fqn.to_owned())
            .or_default()
            .entry(member_name.to_owned())
            .or_default()
            .push(QueryEntry {
                is_constructor,
                arity,
                hints: type_hints.to_owned(),
                result: result.clone(),
            });
    }
    result
}

fn parameter_names_inner(
    fqn: &str,
    member_name: &str,
    is_constructor: bool,
    arity: usize,
    type_hints: &str,
) -> Option<Arc<Vec<String>>> {
    let origin = cached_origin(fqn)?;
    let class_stem = origin.entry.strip_suffix(".class")?;
    let outer = class_stem.rsplit('/').next()?.split('$').next()?;
    let path = relative_type_path(fqn, outer);
    let file_index = load_source_index(fqn)?;
    let key = path.join(".");
    let info = file_index.types.get(&key)?;
    if is_constructor {
        return choose_params(&info.constructors, arity, type_hints);
    }
    let overloads = info.methods.get(member_name)?;
    choose_params(overloads, arity, type_hints)
}

/// Returns a parameter-name replacement for a rendered signature detail.
pub fn param_names_from_detail(
    fqn: &str,
    member_name: &str,
    is_constructor: bool,
    detail: &str,
) -> Option<Arc<Vec<String>>> {
    let params = parse_detail_params(detail, member_name, is_constructor)?;
    if params.is_empty() {
        return None;
    }
    let mut hints = String::new();
    for (index, (_, hint)) in params.iter().enumerate() {
        if index > 0 {
            hints.push(',');
        }
        hints.push_str(hint);
    }
    parameter_names(fqn, member_name, is_constructor, params.len(), &hints)
}

fn parse_detail_params(
    detail: &str,
    member_name: &str,
    _is_constructor: bool,
) -> Option<Vec<(String, String)>> {
    let open = detail.find('(')?;
    let close = detail.rfind(')')?;
    if close < open {
        return None;
    }
    let _ = member_name;
    let inner = &detail[open + 1..close];
    if inner.trim().is_empty() {
        return Some(Vec::new());
    }
    let mut params = Vec::new();
    for raw in inner.split(',') {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let (type_part, name_part) = match raw.rfind(char::is_whitespace) {
            Some(index) => (&raw[..index], &raw[index + 1..]),
            None => (raw, ""),
        };
        let hint = type_part
            .split('<')
            .next()
            .unwrap_or(type_part)
            .trim_end_matches("...")
            .trim_end_matches("[]")
            .rsplit(['.', ' '])
            .next()
            .unwrap_or(type_part)
            .to_owned();
        params.push((name_part.to_owned(), hint));
    }
    Some(params)
}

/// Rewrites `argN` placeholder parameter names in a rendered detail string.
pub fn rewrite_detail(
    fqn: &str,
    member_name: &str,
    is_constructor: bool,
    detail: &str,
) -> Option<String> {
    let names = param_names_from_detail(fqn, member_name, is_constructor, detail)?;
    let open = detail.find('(')?;
    let close = detail.rfind(')')?;
    if close < open {
        return None;
    }
    let inner = &detail[open + 1..close];
    if inner.trim().is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut depth = 0i32;
    for (index, ch) in inner.char_indices() {
        match ch {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(&inner[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(&inner[start..]);
    if parts.len() != names.len() {
        return None;
    }
    let mut rendered = Vec::with_capacity(parts.len());
    for (part, name) in parts.into_iter().zip(names.iter()) {
        let trimmed = part.trim();
        let split = trimmed.rfind(char::is_whitespace);
        let rewritten = match split {
            Some(index) => format!("{} {}", trimmed[..index].trim_end(), name),
            None => format!("{trimmed} {name}"),
        };
        rendered.push(rewritten);
    }
    Some(format!(
        "{}({}){}",
        &detail[..open],
        rendered.join(", "),
        &detail[close + 1..]
    ))
}
