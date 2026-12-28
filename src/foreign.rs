//! Names declared by Kotlin, Groovy and Scala sources in the workspace.
//!
//! Only a compact declaration index is kept: packages, types, type aliases and
//! Kotlin file facades with their top-level functions and properties. Foreign
//! types are known but opaque; no member types or signatures are guessed.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

use crate::java::SymbolKind;
use crate::model::ImportInfo;
use crate::text::{LineIndex, Range};

const MAX_FOREIGN_FILE_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug)]
pub(crate) struct ForeignMember {
    pub(crate) name: String,
    pub(crate) kind: SymbolKind,
    pub(crate) detail: String,
    pub(crate) range: Range,
}

#[derive(Clone, Debug)]
pub(crate) struct ForeignType {
    pub(crate) fqn: String,
    pub(crate) name: String,
    pub(crate) package: String,
    pub(crate) kind: SymbolKind,
    pub(crate) detail: String,
    pub(crate) container: Option<String>,
    pub(crate) range: Range,
    /// Indexed static members of a Kotlin file facade (or empty).
    pub(crate) members: Vec<ForeignMember>,
}

#[derive(Clone, Debug)]
pub struct ForeignFile {
    key: String,
    pub path: PathBuf,
    types: Vec<ForeignType>,
}

#[derive(Clone, Debug)]
pub struct ForeignTypeInfo {
    pub fqn: String,
    pub name: String,
    pub package: String,
    pub kind: SymbolKind,
    pub detail: String,
    pub container: Option<String>,
    pub range: Range,
    pub path: PathBuf,
}

#[derive(Clone, Debug)]
pub struct ForeignMemberInfo {
    pub owner_name: String,
    pub package: String,
    pub name: String,
    pub kind: SymbolKind,
    pub detail: String,
    pub range: Range,
    pub path: PathBuf,
}

#[derive(Default, Clone)]
struct Registry {
    files: HashMap<String, Arc<ForeignFile>>,
    by_fqn: BTreeMap<String, (Arc<ForeignFile>, usize)>,
}

fn registry() -> &'static RwLock<Arc<Registry>> {
    static REGISTRY: OnceLock<RwLock<Arc<Registry>>> = OnceLock::new();
    REGISTRY.get_or_init(|| RwLock::new(Arc::new(Registry::default())))
}

fn update<R>(f: impl FnOnce(&mut Registry) -> R) -> R {
    let mut guard = registry()
        .write()
        .unwrap_or_else(|poison| poison.into_inner());
    let registry = Arc::make_mut(&mut guard);
    let result = f(registry);
    rebuild_indexes(registry);
    result
}

fn rebuild_indexes(registry: &mut Registry) {
    registry.by_fqn.clear();
    let mut keys: Vec<String> = registry.files.keys().cloned().collect();
    keys.sort();
    for key in keys {
        let Some(file) = registry.files.get(&key).cloned() else {
            continue;
        };
        for (index, ty) in file.types.iter().enumerate() {
            registry
                .by_fqn
                .entry(ty.fqn.clone())
                .or_insert((file.clone(), index));
        }
    }
}

/// Captures a consistent view of the foreign declaration index.
pub struct ForeignSnapshot {
    registry: Arc<Registry>,
}

pub fn snapshot() -> ForeignSnapshot {
    let guard = registry()
        .read()
        .unwrap_or_else(|poison| poison.into_inner());
    ForeignSnapshot {
        registry: Arc::clone(&guard),
    }
}

impl ForeignSnapshot {
    pub fn types(&self) -> impl Iterator<Item = (&ForeignType, &ForeignFile)> + '_ {
        self.registry
            .by_fqn
            .values()
            .map(|(file, index)| (&file.types[*index], file.as_ref()))
    }
}

/// Normalized key used to update and remove files in the registry.
pub fn file_key(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

pub fn clear() {
    update(|registry| {
        registry.files.clear();
    });
}

pub fn replace_all(files: Vec<ForeignFile>) {
    update(|registry| {
        registry.files.clear();
        for file in files {
            registry.files.insert(file.key.clone(), Arc::new(file));
        }
    });
}

pub fn upsert_file(file: ForeignFile) {
    update(|registry| {
        registry.files.insert(file.key.clone(), Arc::new(file));
    });
}

pub fn remove_file(path: &Path) {
    let key = file_key(path);
    update(|registry| {
        registry.files.remove(&key);
    });
}

pub fn has_type_fqn(fqn: &str) -> bool {
    let guard = registry()
        .read()
        .unwrap_or_else(|poison| poison.into_inner());
    guard.by_fqn.contains_key(fqn)
}

pub fn lookup_type(fqn: &str) -> Option<ForeignTypeInfo> {
    let guard = registry()
        .read()
        .unwrap_or_else(|poison| poison.into_inner());
    let (file, index) = guard.by_fqn.get(fqn)?;
    let ty = file.types.get(*index)?;
    Some(type_info(ty, file))
}

fn type_info(ty: &ForeignType, file: &ForeignFile) -> ForeignTypeInfo {
    ForeignTypeInfo {
        fqn: ty.fqn.clone(),
        name: ty.name.clone(),
        package: ty.package.clone(),
        kind: ty.kind,
        detail: ty.detail.clone(),
        container: ty.container.clone(),
        range: ty.range,
        path: file.path.clone(),
    }
}

pub fn lookup_member(owner_fqn: &str, member_name: &str) -> Option<ForeignMemberInfo> {
    let guard = registry()
        .read()
        .unwrap_or_else(|poison| poison.into_inner());
    let (file, index) = guard.by_fqn.get(owner_fqn)?;
    let ty = file.types.get(*index)?;
    let member = ty
        .members
        .iter()
        .find(|member| member.name == member_name)?;
    Some(member_info(ty, member, file))
}

fn member_info(ty: &ForeignType, member: &ForeignMember, file: &ForeignFile) -> ForeignMemberInfo {
    ForeignMemberInfo {
        owner_name: ty.name.clone(),
        package: ty.package.clone(),
        name: member.name.clone(),
        kind: member.kind,
        detail: member.detail.clone(),
        range: member.range,
        path: file.path.clone(),
    }
}

pub fn members_for_fqn(fqn: &str) -> Vec<ForeignMemberInfo> {
    let guard = registry()
        .read()
        .unwrap_or_else(|poison| poison.into_inner());
    let Some((file, index)) = guard.by_fqn.get(fqn) else {
        return Vec::new();
    };
    let Some(ty) = file.types.get(*index) else {
        return Vec::new();
    };
    ty.members
        .iter()
        .map(|member| member_info(ty, member, file))
        .collect()
}

/// Resolves a foreign type name in Java source scope (package, imports).
/// Returns the canonical FQN of the foreign type when it is found in the
/// foreign index.
pub fn resolve_type_in_scope(package: &str, imports: &[ImportInfo], name: &str) -> Option<String> {
    let guard = registry()
        .read()
        .unwrap_or_else(|poison| poison.into_inner());
    resolve_type_in_registry(&guard, package, imports, name)
}

fn resolve_type_in_registry(
    registry: &Registry,
    package: &str,
    imports: &[ImportInfo],
    name: &str,
) -> Option<String> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    if name.contains('.') {
        if registry.by_fqn.contains_key(name) {
            return Some(name.to_owned());
        }
        if let Some((first, rest)) = name.split_once('.')
            && let Some(outer) = resolve_simple_in_registry(registry, package, imports, first)
        {
            let candidate = format!("{outer}.{rest}");
            if registry.by_fqn.contains_key(&candidate) {
                return Some(candidate);
            }
        }
        return None;
    }
    resolve_simple_in_registry(registry, package, imports, name)
}

fn resolve_simple_in_registry(
    registry: &Registry,
    package: &str,
    imports: &[ImportInfo],
    simple: &str,
) -> Option<String> {
    let mut explicit_import = false;
    for import in imports {
        if import.is_wildcard || import.is_module || import.simple_name != simple {
            continue;
        }
        if !import.is_static {
            explicit_import = true;
            if registry.by_fqn.contains_key(&import.path) {
                return Some(import.path.clone());
            }
            break;
        }
        if registry.by_fqn.contains_key(&import.path) {
            return Some(import.path.clone());
        }
    }
    if explicit_import {
        return None;
    }
    let same_package = if package.is_empty() {
        simple.to_owned()
    } else {
        format!("{package}.{simple}")
    };
    if registry.by_fqn.contains_key(&same_package) {
        return Some(same_package);
    }
    let mut found: Option<String> = None;
    for import in imports {
        if !import.is_wildcard || import.is_module || import.is_static {
            continue;
        }
        let Some(prefix) = import.path.strip_suffix(".*") else {
            continue;
        };
        let candidate = if prefix.is_empty() {
            simple.to_owned()
        } else {
            format!("{prefix}.{simple}")
        };
        if registry.by_fqn.contains_key(&candidate) {
            if found
                .as_ref()
                .is_some_and(|existing| existing != &candidate)
            {
                return None;
            }
            found = Some(candidate);
        }
    }
    found
}

/// True for `.kt`, `.groovy` and `.scala` source files.
pub fn is_foreign_source(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("kt")
                || ext.eq_ignore_ascii_case("groovy")
                || ext.eq_ignore_ascii_case("scala")
        })
}

/// True when `path` is a foreign source inside a source root: `src/<set>/kotlin`,
/// `src/<set>/groovy`, `src/<set>/scala`, or such a file inside a Java root.
pub fn is_source_path(path: &Path) -> bool {
    if !is_foreign_source(path) {
        return false;
    }
    let normalized = path.to_string_lossy().replace('\\', "/");
    let parts: Vec<&str> = normalized.split('/').collect();
    if parts.len() < 4 {
        return false;
    }
    for index in 0..parts.len().saturating_sub(3) {
        if !parts[index].eq_ignore_ascii_case("src") {
            continue;
        }
        let source_set = parts[index + 1];
        if source_set.is_empty() || source_set.eq_ignore_ascii_case("src") {
            continue;
        }
        let lang = parts[index + 2];
        if ["java", "kotlin", "groovy", "scala"]
            .iter()
            .any(|candidate| lang.eq_ignore_ascii_case(candidate))
        {
            return true;
        }
    }
    false
}

pub fn scan_file(path: &Path) -> Option<ForeignFile> {
    if !is_foreign_source(path) {
        return None;
    }
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_FOREIGN_FILE_BYTES {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    parse_file(path, &text)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Lang {
    Kotlin,
    Groovy,
    Scala,
}

fn language(path: &Path) -> Option<Lang> {
    let ext = path.extension()?.to_str()?;
    if ext.eq_ignore_ascii_case("kt") {
        Some(Lang::Kotlin)
    } else if ext.eq_ignore_ascii_case("groovy") {
        Some(Lang::Groovy)
    } else if ext.eq_ignore_ascii_case("scala") {
        Some(Lang::Scala)
    } else {
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TokKind {
    Ident,
    Str,
    Num,
    Punct(char),
}

#[derive(Clone, Debug)]
struct Tok {
    kind: TokKind,
    text: String,
    start: usize,
    end: usize,
}

impl Tok {
    fn is_ident(&self, word: &str) -> bool {
        self.kind == TokKind::Ident && self.text == word
    }

    fn is_punct(&self, ch: char) -> bool {
        self.kind == TokKind::Punct(ch)
    }
}

struct Lexer<'a> {
    text: &'a str,
    lang: Lang,
    pos: usize,
    toks: Vec<Tok>,
}

impl<'a> Lexer<'a> {
    fn new(text: &'a str, lang: Lang) -> Self {
        Self {
            text,
            lang,
            pos: 0,
            toks: Vec::new(),
        }
    }

    fn char_at(&self, pos: usize) -> Option<char> {
        self.text.get(pos..)?.chars().next()
    }

    fn starts_with(&self, pos: usize, needle: &str) -> bool {
        self.text
            .get(pos..)
            .is_some_and(|rest| rest.starts_with(needle))
    }

    fn skip_line_comment(&mut self) {
        while let Some(ch) = self.char_at(self.pos) {
            self.pos += ch.len_utf8();
            if ch == '\n' {
                break;
            }
        }
    }

    fn skip_block_comment(&mut self) {
        self.pos += 2;
        let mut depth = 1;
        while self.pos < self.text.len() {
            if self.starts_with(self.pos, "/*") {
                depth += 1;
                self.pos += 2;
            } else if self.starts_with(self.pos, "*/") {
                depth -= 1;
                self.pos += 2;
                if depth == 0 {
                    break;
                }
            } else if let Some(ch) = self.char_at(self.pos) {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    fn skip_template_expr(&self, mut pos: usize) -> usize {
        // `pos` points at the `{` of `${`.
        let mut depth = 0usize;
        while pos < self.text.len() {
            if self.starts_with(pos, "//") {
                while pos < self.text.len() {
                    let Some(ch) = self.char_at(pos) else {
                        break;
                    };
                    pos += ch.len_utf8();
                    if ch == '\n' {
                        break;
                    }
                }
                continue;
            }
            if self.starts_with(pos, "/*") {
                let mut nested = 1;
                pos += 2;
                while pos < self.text.len() && nested > 0 {
                    if self.starts_with(pos, "/*") {
                        nested += 1;
                        pos += 2;
                    } else if self.starts_with(pos, "*/") {
                        nested -= 1;
                        pos += 2;
                    } else if let Some(ch) = self.char_at(pos) {
                        pos += ch.len_utf8();
                    } else {
                        break;
                    }
                }
                continue;
            }
            if let Some(ch) = self.char_at(pos) {
                if ch == '"' || (ch == '\'' && self.lang != Lang::Scala) {
                    pos = self.skip_string_at(pos);
                    continue;
                }
                if ch == '{' {
                    depth += 1;
                    pos += 1;
                    continue;
                }
                if ch == '}' {
                    depth = depth.saturating_sub(1);
                    pos += 1;
                    if depth == 0 {
                        return pos;
                    }
                    continue;
                }
                pos += ch.len_utf8();
            } else {
                break;
            }
        }
        pos
    }

    fn skip_string_at(&self, start: usize) -> usize {
        let Some(quote) = self.char_at(start) else {
            return start + 1;
        };
        let triple = self.starts_with(start, &format!("{quote}{quote}{quote}"));
        let mut pos = start + if triple { 3 } else { 1 };
        while pos < self.text.len() {
            let Some(ch) = self.char_at(pos) else {
                break;
            };
            if triple {
                if self.starts_with(pos, &format!("{quote}{quote}{quote}")) {
                    return pos + 3;
                }
                if ch == '$' && self.starts_with(pos + 1, "{") {
                    pos = self.skip_template_expr(pos + 1);
                    continue;
                }
                pos += ch.len_utf8();
            } else {
                if ch == '\\' {
                    pos += 1;
                    if let Some(next) = self.char_at(pos) {
                        pos += next.len_utf8();
                    }
                    continue;
                }
                if ch == quote {
                    return pos + 1;
                }
                if ch == '$' && self.starts_with(pos + 1, "{") {
                    pos = self.skip_template_expr(pos + 1);
                    continue;
                }
                pos += ch.len_utf8();
            }
        }
        pos
    }

    fn scan_string(&mut self) -> Tok {
        let start = self.pos;
        let quote = self.char_at(start).unwrap_or('"');
        let triple = self.starts_with(start, &format!("{quote}{quote}{quote}"));
        let mut pos = start + if triple { 3 } else { 1 };
        let mut value = String::new();
        while pos < self.text.len() {
            let Some(ch) = self.char_at(pos) else {
                break;
            };
            if triple {
                if self.starts_with(pos, &format!("{quote}{quote}{quote}")) {
                    pos += 3;
                    break;
                }
                if ch == '$' && self.starts_with(pos + 1, "{") {
                    pos = self.skip_template_expr(pos + 1);
                    continue;
                }
                value.push(ch);
                pos += ch.len_utf8();
            } else {
                if ch == '\\' {
                    pos += 1;
                    if let Some(next) = self.char_at(pos) {
                        value.push(next);
                        pos += next.len_utf8();
                    }
                    continue;
                }
                if ch == quote {
                    pos += 1;
                    break;
                }
                if ch == '$' && self.starts_with(pos + 1, "{") {
                    pos = self.skip_template_expr(pos + 1);
                    continue;
                }
                value.push(ch);
                pos += ch.len_utf8();
            }
        }
        self.pos = pos;
        Tok {
            kind: TokKind::Str,
            text: value,
            start,
            end: pos,
        }
    }

    fn scan_ident(&mut self) -> Tok {
        let start = self.pos;
        if self.text[self.pos..].starts_with('`') {
            self.pos += 1;
            let content_start = self.pos;
            while let Some(ch) = self.char_at(self.pos) {
                if ch == '`' {
                    let text = self.text[content_start..self.pos].to_owned();
                    self.pos += 1;
                    return Tok {
                        kind: TokKind::Ident,
                        text,
                        start,
                        end: self.pos,
                    };
                }
                self.pos += ch.len_utf8();
            }
            let text = self.text[content_start..self.pos].to_owned();
            return Tok {
                kind: TokKind::Ident,
                text,
                start,
                end: self.pos,
            };
        }
        while let Some(ch) = self.char_at(self.pos) {
            if ch.is_alphanumeric() || matches!(ch, '_' | '$') {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
        let text = self.text[start..self.pos].to_owned();
        Tok {
            kind: TokKind::Ident,
            text,
            start,
            end: self.pos,
        }
    }

    fn run(mut self) -> Vec<Tok> {
        while self.pos < self.text.len() {
            let Some(ch) = self.char_at(self.pos) else {
                break;
            };
            if ch.is_whitespace() {
                self.pos += ch.len_utf8();
                continue;
            }
            if self.starts_with(self.pos, "//") {
                self.skip_line_comment();
                continue;
            }
            if self.starts_with(self.pos, "/*") {
                self.skip_block_comment();
                continue;
            }
            if ch == '"' || ch == '\'' {
                if ch == '\'' && self.lang == Lang::Scala {
                    let next = self.char_at(self.pos + 1);
                    let symbol_like = next.is_some_and(|next| {
                        !next.is_whitespace() && {
                            let after = self.pos + 1 + next.len_utf8();
                            !self.starts_with(after, "'")
                        }
                    });
                    if symbol_like {
                        self.toks.push(Tok {
                            kind: TokKind::Punct('\''),
                            text: "'".to_owned(),
                            start: self.pos,
                            end: self.pos + 1,
                        });
                        self.pos += 1;
                        continue;
                    }
                }
                let tok = self.scan_string();
                self.toks.push(tok);
                continue;
            }
            if ch == '`' && self.lang == Lang::Kotlin {
                let tok = self.scan_ident();
                self.toks.push(tok);
                continue;
            }
            if ch.is_alphabetic() || matches!(ch, '_' | '$') {
                let tok = self.scan_ident();
                self.toks.push(tok);
                continue;
            }
            if ch.is_ascii_digit() {
                let start = self.pos;
                while let Some(next) = self.char_at(self.pos) {
                    if next.is_alphanumeric() || matches!(next, '_' | '.') {
                        // Do not eat the start of a range `1..2` as part of a number.
                        if next == '.' && self.starts_with(self.pos, "..") {
                            break;
                        }
                        self.pos += next.len_utf8();
                    } else {
                        break;
                    }
                }
                self.toks.push(Tok {
                    kind: TokKind::Num,
                    text: self.text[start..self.pos].to_owned(),
                    start,
                    end: self.pos,
                });
                continue;
            }
            let start = self.pos;
            self.pos += ch.len_utf8();
            self.toks.push(Tok {
                kind: TokKind::Punct(ch),
                text: ch.to_string(),
                start,
                end: self.pos,
            });
        }
        self.toks
    }
}

struct Parser<'a> {
    text: &'a str,
    lang: Lang,
    toks: Vec<Tok>,
    pairs: HashMap<usize, usize>,
    package: String,
    jvm_name: Option<String>,
    types: Vec<ForeignType>,
    top_level_members: Vec<ForeignMember>,
    last_modifier_companion: bool,
}

fn tokenize(text: &str, lang: Lang) -> Vec<Tok> {
    Lexer::new(text, lang).run()
}

fn compute_pairs(toks: &[Tok]) -> HashMap<usize, usize> {
    let mut pairs = HashMap::new();
    let mut stack: Vec<(usize, char)> = Vec::new();
    for (index, tok) in toks.iter().enumerate() {
        let TokKind::Punct(ch) = tok.kind else {
            continue;
        };
        match ch {
            '(' => stack.push((index, ')')),
            '[' => stack.push((index, ']')),
            '{' => stack.push((index, '}')),
            ')' | ']' | '}' => {
                if let Some((open_index, expected)) = stack.last().copied()
                    && expected == ch
                {
                    stack.pop();
                    pairs.insert(open_index, index);
                }
            }
            _ => {}
        }
    }
    pairs
}

fn is_modifier(lang: Lang, word: &str) -> bool {
    let common = matches!(
        word,
        "public"
            | "protected"
            | "private"
            | "abstract"
            | "final"
            | "static"
            | "sealed"
            | "non-sealed"
            | "open"
            | "override"
            | "synchronized"
            | "native"
            | "transient"
            | "volatile"
            | "strictfp"
            | "default"
    );
    if common {
        return true;
    }
    match lang {
        Lang::Kotlin => matches!(
            word,
            "internal"
                | "data"
                | "value"
                | "inner"
                | "companion"
                | "inline"
                | "expect"
                | "actual"
                | "external"
                | "suspend"
                | "tailrec"
                | "operator"
                | "infix"
                | "const"
                | "lateinit"
                | "crossinline"
                | "noinline"
                | "vararg"
                | "reified"
        ),
        Lang::Groovy => false,
        Lang::Scala => matches!(
            word,
            "case"
                | "implicit"
                | "lazy"
                | "inline"
                | "transparent"
                | "opaque"
                | "infix"
                | "erased"
                | "tracked"
                | "given"
                | "using"
        ),
    }
}

impl<'a> Parser<'a> {
    fn new(text: &'a str, lang: Lang, toks: Vec<Tok>) -> Self {
        let pairs = compute_pairs(&toks);
        Self {
            text,
            lang,
            toks,
            pairs,
            package: String::new(),
            jvm_name: None,
            types: Vec::new(),
            top_level_members: Vec::new(),
            last_modifier_companion: false,
        }
    }

    fn line_ended(&self, prev: usize, current: usize) -> bool {
        self.toks
            .get(prev)
            .zip(self.toks.get(current))
            .is_some_and(|(prev, current)| {
                self.text[prev.end.min(self.text.len())..current.start.min(self.text.len())]
                    .contains('\n')
            })
    }

    fn close_of(&self, index: usize) -> Option<usize> {
        self.pairs.get(&index).copied()
    }

    fn after_group(&self, index: usize) -> usize {
        self.close_of(index).map_or(index + 1, |close| close + 1)
    }

    fn skip_line(&self, index: usize) -> usize {
        let mut i = index;
        while i + 1 < self.toks.len() && !self.line_ended(i, i + 1) {
            i += 1;
        }
        i + 1
    }

    fn declaration_keyword(&self, index: usize) -> bool {
        let Some(tok) = self.toks.get(index) else {
            return false;
        };
        if tok.is_punct('@') {
            return true;
        }
        let TokKind::Ident = tok.kind else {
            return false;
        };
        if is_modifier(self.lang, &tok.text) {
            return true;
        }
        match self.lang {
            Lang::Kotlin => matches!(
                tok.text.as_str(),
                "class"
                    | "interface"
                    | "object"
                    | "enum"
                    | "annotation"
                    | "typealias"
                    | "fun"
                    | "val"
                    | "var"
                    | "constructor"
                    | "init"
                    | "companion"
            ),
            Lang::Groovy => matches!(
                tok.text.as_str(),
                "class" | "interface" | "trait" | "enum" | "record" | "def" | "package" | "import"
            ),
            Lang::Scala => matches!(
                tok.text.as_str(),
                "class"
                    | "trait"
                    | "object"
                    | "enum"
                    | "type"
                    | "def"
                    | "val"
                    | "var"
                    | "package"
                    | "import"
            ),
        }
    }

    fn is_continuation_token(&self, index: usize) -> bool {
        self.toks.get(index).is_some_and(|tok| match tok.kind {
            TokKind::Punct(ch) => matches!(
                ch,
                '.' | ','
                    | '='
                    | ':'
                    | '+'
                    | '-'
                    | '*'
                    | '/'
                    | '%'
                    | '&'
                    | '|'
                    | '?'
                    | '('
                    | '['
                    | '<'
                    | '>'
                    | '!'
                    | '^'
                    | '~'
            ),
            _ => false,
        })
    }

    fn pop_line_starts_declaration(&self, index: usize) -> bool {
        self.declaration_keyword(index)
    }

    /// Skips a declaration tail starting at `index` (the declaration keyword or
    /// an unknown token), stopping at a statement/declaration boundary.
    fn skip_tail(&self, index: usize, end: usize) -> usize {
        let mut i = index;
        let mut balance = 0i32;
        while i < end {
            let Some(tok) = self.toks.get(i) else {
                break;
            };
            if i > 0 && balance == 0 && self.line_ended(i - 1, i) {
                if self.pop_line_starts_declaration(i) {
                    return i;
                }
                if !self.is_continuation_token(i - 1) {
                    let next_continues = self.toks.get(i).is_some_and(|next| match next.kind {
                        TokKind::Punct(ch) => matches!(
                            ch,
                            '.' | ','
                                | '='
                                | ':'
                                | '?'
                                | '+'
                                | '-'
                                | '*'
                                | '/'
                                | '|'
                                | '&'
                                | ')'
                                | ']'
                        ),
                        _ => false,
                    });
                    if !next_continues {
                        return i;
                    }
                }
            }
            if tok.is_punct('{') || tok.is_punct('(') || tok.is_punct('[') {
                i = self.after_group(i);
                continue;
            }
            if tok.is_punct('}') || tok.is_punct(')') || tok.is_punct(']') {
                if balance <= 0 {
                    return i;
                }
                balance -= 1;
                i += 1;
                continue;
            }
            if tok.is_punct(';') {
                return i + 1;
            }
            i += 1;
        }
        i
    }

    fn skip_annotation(&mut self, index: usize, end: usize) -> usize {
        let mut i = index + 1;
        let mut file_target = false;
        let use_site = self
            .toks
            .get(i)
            .filter(|tok| {
                tok.kind == TokKind::Ident
                    && matches!(
                        tok.text.as_str(),
                        "file"
                            | "field"
                            | "get"
                            | "set"
                            | "param"
                            | "setparam"
                            | "property"
                            | "receiver"
                            | "delegate"
                    )
            })
            .map(|tok| tok.text.clone());
        if let Some(site) = use_site
            && self.toks.get(i + 1).is_some_and(|tok| tok.is_punct(':'))
        {
            file_target = site == "file";
            i += 2;
        }
        let mut annotation_name: Option<String> = None;
        while i < end {
            let Some(tok) = self.toks.get(i) else {
                break;
            };
            if tok.kind != TokKind::Ident {
                break;
            }
            annotation_name = Some(tok.text.clone());
            i += 1;
            if self.toks.get(i).is_some_and(|tok| tok.is_punct('.')) {
                i += 1;
                continue;
            }
            break;
        }
        if self.toks.get(i).is_some_and(|tok| tok.is_punct('(')) {
            let close = self.close_of(i).unwrap_or(i);
            if file_target
                && annotation_name.as_deref() == Some("JvmName")
                && self.jvm_name.is_none()
            {
                for tok in &self.toks[i + 1..close.min(self.toks.len())] {
                    if tok.kind == TokKind::Str && !tok.text.is_empty() {
                        self.jvm_name = Some(tok.text.clone());
                        break;
                    }
                }
            }
            i = close + 1;
        }
        i
    }

    fn parse_name(&self, start: usize, end: usize, kind: &str) -> Option<usize> {
        let mut i = start;
        while i < end {
            let tok = self.toks.get(i)?;
            if kind == "object" && tok.is_punct('{') {
                return None;
            }
            if tok.kind == TokKind::Ident {
                return Some(i);
            }
            if tok.is_punct('(') || tok.is_punct('[') || tok.is_punct('{') || tok.is_punct(':') {
                if kind == "object" && tok.is_punct('{') {
                    return None;
                }
                if kind == "object" && tok.is_punct(':') {
                    return None;
                }
                return None;
            }
            i += 1;
        }
        None
    }

    fn find_type_body(&self, after_name: usize, end: usize) -> (Option<usize>, usize) {
        let mut i = after_name;
        while i < end {
            let Some(tok) = self.toks.get(i) else {
                break;
            };
            if i > 0 && self.line_ended(i - 1, i) && self.pop_line_starts_declaration(i) {
                return (None, i);
            }
            if tok.is_punct('{') {
                return (Some(i), i);
            }
            if tok.is_punct('(') || tok.is_punct('[') {
                i = self.after_group(i);
                continue;
            }
            if tok.is_punct(';') {
                return (None, i + 1);
            }
            i += 1;
        }
        (None, i)
    }

    fn record_type(
        &mut self,
        name_index: usize,
        kind: SymbolKind,
        detail_prefix: &str,
        parent: Option<(String, String)>,
    ) -> Option<(String, String)> {
        let tok = self.toks.get(name_index)?;
        let name = tok.text.clone();
        if name.is_empty() {
            return None;
        }
        let (container, fqn) = if let Some((parent_fqn, parent_name)) = parent {
            let fqn = format!("{parent_fqn}.{name}");
            (Some(parent_name), fqn)
        } else {
            let fqn = if self.package.is_empty() {
                name.clone()
            } else {
                format!("{}.{}", self.package, name)
            };
            (None, fqn)
        };
        let lines = LineIndex::new(self.text);
        let range = lines.range(self.text, tok.start, tok.end);
        let detail = format!("{detail_prefix} {name}");
        self.types.push(ForeignType {
            fqn: fqn.clone(),
            name: name.clone(),
            package: self.package.clone(),
            kind,
            detail,
            container,
            range,
            members: Vec::new(),
        });
        Some((fqn, name))
    }

    fn record_member(&mut self, name_index: usize, kind: SymbolKind, detail_prefix: &str) {
        let Some(tok) = self.toks.get(name_index) else {
            return;
        };
        let name = tok.text.clone();
        if name.is_empty() {
            return;
        }
        let lines = LineIndex::new(self.text);
        let range = lines.range(self.text, tok.start, tok.end);
        let detail = format!("{detail_prefix} {name}");
        self.top_level_members.push(ForeignMember {
            name,
            kind,
            detail,
            range,
        });
    }

    fn parse_package(&mut self, index: usize, end: usize) -> usize {
        let mut i = index + 1;
        let mut parts: Vec<String> = Vec::new();
        while i < end {
            let Some(tok) = self.toks.get(i) else {
                break;
            };
            if tok.kind != TokKind::Ident {
                break;
            }
            parts.push(tok.text.clone());
            i += 1;
            if self.toks.get(i).is_some_and(|tok| tok.is_punct('.')) {
                i += 1;
                continue;
            }
            break;
        }
        if !parts.is_empty() {
            self.package = parts.join(".");
        }
        if self.toks.get(i).is_some_and(|tok| tok.is_punct('{')) {
            // Scala `package x { ... }`.
            let close = self.close_of(i).unwrap_or(end.saturating_sub(1));
            self.parse_scope(i + 1, close, None, true);
            return close + 1;
        }
        if self.toks.get(i).is_some_and(|tok| tok.is_punct(';')) {
            return i + 1;
        }
        i
    }

    fn parse_scope(
        &mut self,
        start: usize,
        end: usize,
        parent: Option<(String, String)>,
        top_level: bool,
    ) {
        let mut i = start;
        while i < end {
            let Some(tok) = self.toks.get(i).cloned() else {
                break;
            };
            if tok.is_punct(';') || tok.is_punct(',') {
                i += 1;
                continue;
            }
            if tok.is_punct('}') || tok.is_punct(')') || tok.is_punct(']') {
                i += 1;
                continue;
            }
            if tok.is_punct('@') {
                // Groovy `@interface Name` is an annotation type declaration.
                if self.lang == Lang::Groovy
                    && self
                        .toks
                        .get(i + 1)
                        .is_some_and(|next| next.is_ident("interface"))
                {
                    i = self.parse_type_declaration(
                        i + 2,
                        end,
                        SymbolKind::Interface,
                        "@interface",
                        parent.clone(),
                        false,
                    );
                    continue;
                }
                i = self.skip_annotation(i, end);
                continue;
            }
            if tok.is_ident("package") && top_level && self.lang != Lang::Kotlin {
                i = self.parse_package(i, end);
                continue;
            }
            if tok.is_ident("package") && top_level && self.lang == Lang::Kotlin {
                i = self.parse_package(i, end);
                continue;
            }
            if tok.is_ident("import") {
                i = self.skip_line(i);
                continue;
            }
            let word = tok.text.as_str();
            if tok.kind == TokKind::Ident && is_modifier(self.lang, word) {
                self.last_modifier_companion = self.lang == Lang::Kotlin && word == "companion";
                if word == "companion" && self.lang == Lang::Kotlin {
                    i += 1;
                    continue;
                }
                i += 1;
                continue;
            }
            if tok.kind == TokKind::Ident {
                match (self.lang, word) {
                    (Lang::Kotlin, "enum")
                        if self
                            .toks
                            .get(i + 1)
                            .is_some_and(|next| next.is_ident("class")) =>
                    {
                        i = self.parse_type_declaration(
                            i + 2,
                            end,
                            SymbolKind::Enum,
                            "enum class",
                            parent.clone(),
                            false,
                        );
                        continue;
                    }
                    (Lang::Kotlin, "annotation")
                        if self
                            .toks
                            .get(i + 1)
                            .is_some_and(|next| next.is_ident("class")) =>
                    {
                        i = self.parse_type_declaration(
                            i + 2,
                            end,
                            SymbolKind::Interface,
                            "annotation class",
                            parent.clone(),
                            false,
                        );
                        continue;
                    }
                    (Lang::Kotlin, "fun")
                        if self
                            .toks
                            .get(i + 1)
                            .is_some_and(|next| next.is_ident("interface")) =>
                    {
                        i = self.parse_type_declaration(
                            i + 2,
                            end,
                            SymbolKind::Interface,
                            "interface",
                            parent.clone(),
                            false,
                        );
                        continue;
                    }
                    (Lang::Kotlin, "class") | (Lang::Kotlin, "interface")
                        if parent.is_none() || !top_level =>
                    {
                        let kind = if word == "class" {
                            SymbolKind::Class
                        } else {
                            SymbolKind::Interface
                        };
                        i = self.parse_type_declaration(
                            i + 1,
                            end,
                            kind,
                            word,
                            parent.clone(),
                            false,
                        );
                        continue;
                    }
                    (Lang::Kotlin, "object") => {
                        let companion = self.last_modifier_companion
                            || self
                                .toks
                                .get(i.wrapping_sub(1))
                                .is_some_and(|prev| prev.is_ident("companion"));
                        self.last_modifier_companion = false;
                        let named = self.toks.get(i + 1).is_some_and(|next| {
                            next.kind == TokKind::Ident && !next.is_ident("by")
                        });
                        if named {
                            i = self.parse_type_declaration(
                                i + 1,
                                end,
                                SymbolKind::Class,
                                "object",
                                parent.clone(),
                                false,
                            );
                        } else if companion {
                            // Unnamed companion object compiles to `Companion`.
                            i = self.parse_unnamed_type_declaration(
                                i + 1,
                                end,
                                SymbolKind::Class,
                                "object",
                                "Companion",
                                parent.clone(),
                            );
                        } else {
                            i = self.skip_tail(i + 1, end);
                        }
                        continue;
                    }
                    (Lang::Kotlin, "typealias") => {
                        i = self.parse_type_alias(i + 1, end, "typealias", parent.clone(), true);
                        continue;
                    }
                    (Lang::Kotlin, "fun") => {
                        let (name, next) = self.parse_fun_declaration(i, end, top_level);
                        if top_level && let Some(name) = name {
                            self.record_member(name, SymbolKind::Method, "fun");
                        }
                        i = next.max(i + 1);
                        continue;
                    }
                    (Lang::Kotlin, "val") | (Lang::Kotlin, "var") => {
                        let (name, next) = self.parse_property_declaration(i, end);
                        if top_level && let Some(name) = name {
                            self.record_member(name, SymbolKind::Field, word);
                        }
                        i = next.max(i + 1);
                        continue;
                    }
                    (Lang::Kotlin, "constructor") | (Lang::Kotlin, "init") => {
                        let mut j = i + 1;
                        while j < end {
                            let Some(t) = self.toks.get(j) else {
                                break;
                            };
                            if t.is_punct('{') {
                                j = self.after_group(j);
                                break;
                            }
                            if t.is_punct('(') || t.is_punct('[') {
                                j = self.after_group(j);
                                continue;
                            }
                            if j > i + 1
                                && self.line_ended(j - 1, j)
                                && self.pop_line_starts_declaration(j)
                            {
                                break;
                            }
                            j += 1;
                        }
                        i = j.max(i + 1);
                        continue;
                    }
                    (Lang::Groovy, "class")
                    | (Lang::Groovy, "interface")
                    | (Lang::Groovy, "trait")
                    | (Lang::Groovy, "enum")
                    | (Lang::Groovy, "record") => {
                        let (kind, prefix) = match word {
                            "class" | "record" => (SymbolKind::Class, word),
                            "enum" => (SymbolKind::Enum, word),
                            _ => (SymbolKind::Interface, word),
                        };
                        i = self.parse_type_declaration(
                            i + 1,
                            end,
                            kind,
                            prefix,
                            parent.clone(),
                            false,
                        );
                        continue;
                    }
                    (Lang::Groovy, "def") => {
                        i = self.skip_tail(i + 1, end).max(i + 1);
                        continue;
                    }
                    (Lang::Scala, "class")
                    | (Lang::Scala, "trait")
                    | (Lang::Scala, "object")
                    | (Lang::Scala, "enum") => {
                        let (kind, prefix) = match word {
                            "class" => (SymbolKind::Class, "class"),
                            "enum" => (SymbolKind::Enum, "enum"),
                            "object" => (SymbolKind::Class, "object"),
                            _ => (SymbolKind::Interface, "trait"),
                        };
                        i = self.parse_type_declaration(
                            i + 1,
                            end,
                            kind,
                            prefix,
                            parent.clone(),
                            false,
                        );
                        continue;
                    }
                    (Lang::Scala, "type") => {
                        i = self
                            .parse_type_alias(i + 1, end, "type", parent.clone(), false)
                            .max(i + 1);
                        continue;
                    }
                    (Lang::Scala, "def") | (Lang::Scala, "val") | (Lang::Scala, "var") => {
                        i = self.skip_scala_declaration(i, end).max(i + 1);
                        continue;
                    }
                    _ => {}
                }
                // Kotlin `enum class` can be preceded by modifiers; handled
                // above. A bare `enum`/`trait` with modifiers is handled in
                // each language arm below.
                if !is_modifier(self.lang, word) {
                    self.last_modifier_companion = false;
                }
            }
            // Unknown token at this scope: skip one declaration/statement so
            // keywords inside bodies/expressions cannot be mistaken for types.
            let next = self.skip_unknown(i, end);
            i = next.max(i + 1);
        }
    }

    fn parse_unnamed_type_declaration(
        &mut self,
        after_keyword: usize,
        end: usize,
        kind: SymbolKind,
        prefix: &str,
        default_name: &str,
        parent: Option<(String, String)>,
    ) -> usize {
        // Find a synthetic name range at the `object` keyword if no explicit
        // name is present.
        let name_index = after_keyword;
        let tok = self.toks.get(name_index).cloned();
        let mut name = default_name.to_owned();
        let mut range_tok = tok;
        if let Some(existing) = self.toks.get(name_index) {
            if existing.kind == TokKind::Ident {
                name = existing.text.clone();
                range_tok = Some(existing.clone());
            } else {
                name = default_name.to_owned();
                range_tok = self.toks.get(name_index.saturating_sub(1)).cloned();
            }
        }
        let Some(token) = range_tok else {
            return self.skip_tail(after_keyword, end);
        };
        let (container, fqn) = if let Some((parent_fqn, parent_name)) = parent {
            let fqn = format!("{parent_fqn}.{name}");
            (Some(parent_name), fqn)
        } else {
            let fqn = if self.package.is_empty() {
                name.clone()
            } else {
                format!("{}.{}", self.package, name)
            };
            (None, fqn)
        };
        let lines = LineIndex::new(self.text);
        let range = lines.range(self.text, token.start, token.end);
        let detail = format!("{prefix} {name}");
        self.types.push(ForeignType {
            fqn: fqn.clone(),
            name: name.clone(),
            package: self.package.clone(),
            kind,
            detail,
            container,
            range,
            members: Vec::new(),
        });
        let (body, next) = self.find_type_body(after_keyword, end);
        if let Some(open) = body {
            let close = self.close_of(open).unwrap_or(next);
            self.parse_scope(open + 1, close, Some((fqn, name)), false);
            return close + 1;
        }
        next.max(after_keyword + 1)
    }

    fn parse_type_declaration(
        &mut self,
        search_from: usize,
        end: usize,
        kind: SymbolKind,
        prefix: &str,
        parent: Option<(String, String)>,
        _nested_only: bool,
    ) -> usize {
        let name_index = if prefix == "object" && self.lang == Lang::Kotlin {
            self.toks.get(search_from).and_then(|tok| {
                (tok.kind == TokKind::Ident && !tok.is_ident("by")).then_some(search_from)
            })
        } else {
            self.parse_name(search_from, end, prefix)
        };
        let Some(name_index) = name_index else {
            return self.skip_tail(search_from, end);
        };
        let Some(parent_key) = self.record_type(name_index, kind, prefix, parent) else {
            return self.skip_tail(search_from, end);
        };
        let (body, next) = self.find_type_body(name_index + 1, end);
        if let Some(open) = body {
            let close = self.close_of(open).unwrap_or(next);
            self.parse_scope(open + 1, close, Some(parent_key), false);
            return close + 1;
        }
        next.max(search_from + 1)
    }

    fn parse_type_alias(
        &mut self,
        search_from: usize,
        end: usize,
        prefix: &str,
        parent: Option<(String, String)>,
        kotlin: bool,
    ) -> usize {
        let Some(name_index) = self
            .toks
            .get(search_from)
            .and_then(|tok| (tok.kind == TokKind::Ident).then_some(search_from))
        else {
            return self.skip_tail(search_from, end);
        };
        let _ = self.record_type(name_index, SymbolKind::Class, prefix, parent);
        let _ = kotlin;
        let mut i = name_index + 1;
        while i < end {
            let Some(tok) = self.toks.get(i) else {
                break;
            };
            if tok.is_punct('(') || tok.is_punct('[') || tok.is_punct('<') {
                if tok.is_punct('<') {
                    // Generic type parameters / arguments.
                    let mut depth = 0i32;
                    while i < end {
                        let Some(t) = self.toks.get(i) else {
                            break;
                        };
                        if t.is_punct('<') {
                            depth += 1;
                        } else if t.is_punct('>') {
                            depth -= 1;
                            if depth <= 0 {
                                i += 1;
                                break;
                            }
                        }
                        i += 1;
                    }
                    continue;
                }
                i = self.after_group(i);
                continue;
            }
            if tok.is_punct('{') {
                i = self.after_group(i);
                continue;
            }
            if tok.is_punct(';') {
                return i + 1;
            }
            if i > 0 && self.line_ended(i - 1, i) {
                if self.pop_line_starts_declaration(i) {
                    return i;
                }
                let prev = &self.toks[i - 1];
                if !(prev.is_punct('=') || prev.is_punct('.') || prev.is_punct('+')) {
                    return i;
                }
            }
            i += 1;
        }
        i
    }

    fn parse_fun_declaration(
        &mut self,
        index: usize,
        end: usize,
        _top_level: bool,
    ) -> (Option<usize>, usize) {
        let mut i = index + 1;
        let mut name_index: Option<usize> = None;
        let mut angle_depth = 0i32;
        while i < end {
            let Some(tok) = self.toks.get(i) else {
                break;
            };
            if tok.is_punct('<') {
                angle_depth += 1;
                i += 1;
                continue;
            }
            if tok.is_punct('>') {
                angle_depth = (angle_depth - 1).max(0);
                i += 1;
                continue;
            }
            if angle_depth > 0 {
                i += 1;
                continue;
            }
            if tok.is_punct('(') {
                if let Some(prev) = i.checked_sub(1).and_then(|idx| self.toks.get(idx))
                    && prev.kind == TokKind::Ident
                    && !prev.is_ident("fun")
                    && !prev.is_ident("interface")
                {
                    name_index = Some(i - 1);
                    let after_params = self.after_group(i);
                    return (name_index, self.skip_fun_tail(after_params, end));
                }
                // Receiver function type parentheses: skip and keep looking.
                i = self.after_group(i);
                continue;
            }
            if tok.is_punct('{') || tok.is_punct('=') {
                return (name_index, self.skip_fun_tail(i, end));
            }
            if i > 0 && self.line_ended(i - 1, i) && self.pop_line_starts_declaration(i) {
                return (name_index, i);
            }
            i += 1;
        }
        (name_index, i.max(index + 1))
    }

    fn skip_fun_tail(&self, from: usize, end: usize) -> usize {
        let mut i = from;
        let mut angle_depth = 0i32;
        while i < end {
            let Some(tok) = self.toks.get(i) else {
                break;
            };
            if tok.is_punct('<') {
                angle_depth += 1;
                i += 1;
                continue;
            }
            if tok.is_punct('>') {
                angle_depth = (angle_depth - 1).max(0);
                i += 1;
                continue;
            }
            if angle_depth > 0 {
                i += 1;
                continue;
            }
            if tok.is_punct('{') {
                return self.after_group(i);
            }
            if tok.is_punct('(') || tok.is_punct('[') {
                i = self.after_group(i);
                continue;
            }
            if tok.is_punct('=') {
                return self.skip_tail(i + 1, end).max(i + 1);
            }
            if tok.is_punct(';') {
                return i + 1;
            }
            if i > 0 && self.line_ended(i - 1, i) {
                if self.pop_line_starts_declaration(i) {
                    return i;
                }
                let prev = self.toks.get(i - 1);
                if prev.is_none_or(|prev| {
                    !prev.is_punct(':') && !prev.is_punct(',') && !prev.is_punct('-')
                }) {
                    return i;
                }
            }
            i += 1;
        }
        i
    }

    fn parse_property_declaration(&mut self, index: usize, end: usize) -> (Option<usize>, usize) {
        let mut i = index + 1;
        let mut candidate: Option<usize> = None;
        let mut after_dot = false;
        while i < end {
            let Some(tok) = self.toks.get(i) else {
                break;
            };
            if i > index + 1 && self.line_ended(i - 1, i) && self.pop_line_starts_declaration(i) {
                break;
            }
            if tok.is_punct('<') {
                let mut depth = 0i32;
                while i < end {
                    let Some(t) = self.toks.get(i) else {
                        break;
                    };
                    if t.is_punct('<') {
                        depth += 1;
                    } else if t.is_punct('>') {
                        depth -= 1;
                        if depth <= 0 {
                            i += 1;
                            break;
                        }
                    }
                    i += 1;
                }
                continue;
            }
            if tok.is_punct('(') {
                // Destructuring or a parenthesized receiver type.
                if candidate.is_none() {
                    let after = self.after_group(i);
                    return (None, self.skip_tail(after, end).max(after));
                }
                i = self.after_group(i);
                continue;
            }
            if tok.kind == TokKind::Ident {
                if candidate.is_none() || after_dot {
                    candidate = Some(i);
                    after_dot = false;
                }
            } else if tok.is_punct('.') {
                after_dot = true;
            } else if tok.is_punct(':')
                || tok.is_punct('=')
                || tok.is_punct(';')
                || tok.is_punct('{')
                || (i > 0 && self.line_ended(i - 1, i))
            {
                break;
            }
            i += 1;
        }
        let name = candidate;
        let tail_start = i;
        let next = self.skip_tail(tail_start, end);
        (name, next.max(index + 1))
    }

    fn skip_scala_declaration(&self, index: usize, end: usize) -> usize {
        let mut i = index + 1;
        let mut angle_depth = 0i32;
        while i < end {
            let Some(tok) = self.toks.get(i) else {
                break;
            };
            if tok.is_punct('[') {
                i = self.after_group(i);
                continue;
            }
            if tok.is_punct('(') {
                i = self.after_group(i);
                continue;
            }
            if tok.is_punct('<') {
                angle_depth += 1;
                i += 1;
                continue;
            }
            if tok.is_punct('>') {
                angle_depth = (angle_depth - 1).max(0);
                i += 1;
                continue;
            }
            if angle_depth > 0 {
                i += 1;
                continue;
            }
            if tok.is_punct('{') {
                return self.after_group(i);
            }
            if tok.is_punct('=') {
                return self.skip_tail(i + 1, end).max(i + 1);
            }
            if tok.is_punct(';') {
                return i + 1;
            }
            if i > 0 && self.line_ended(i - 1, i) {
                if self.pop_line_starts_declaration(i) {
                    return i;
                }
                if i > 0 && self.toks[i - 1].is_punct('=') {
                    i += 1;
                    continue;
                }
                return i;
            }
            i += 1;
        }
        i
    }

    fn skip_unknown(&mut self, index: usize, end: usize) -> usize {
        let Some(tok) = self.toks.get(index) else {
            return index + 1;
        };
        if tok.is_punct('{') {
            return self.after_group(index);
        }
        if tok.is_punct('(') || tok.is_punct('[') {
            return self.after_group(index);
        }
        if tok.is_ident("get") || tok.is_ident("set") {
            let mut i = index + 1;
            if self.toks.get(i).is_some_and(|t| t.is_punct('(')) {
                i = self.after_group(i);
            }
            if self.toks.get(i).is_some_and(|t| t.is_punct('=')) {
                return self.skip_tail(i + 1, end).max(i + 1);
            }
            if self.toks.get(i).is_some_and(|t| t.is_punct('{')) {
                return self.after_group(i);
            }
            return i;
        }
        // For Groovy methods/fields with a leading type or `def`, skip the
        // whole declaration including its block/body.
        let mut i = index + 1;
        while i < end {
            let Some(t) = self.toks.get(i) else {
                break;
            };
            if t.is_punct('{') {
                return self.after_group(i);
            }
            if t.is_punct('(') || t.is_punct('[') {
                i = self.after_group(i);
                continue;
            }
            if t.is_punct(';') {
                return i + 1;
            }
            if i > 0 && self.line_ended(i - 1, i) {
                if self.pop_line_starts_declaration(i) {
                    return i;
                }
                let prev = &self.toks[i - 1];
                if !(prev.is_punct('=') || prev.is_punct('.') || prev.is_punct(',')) {
                    return i;
                }
            }
            i += 1;
        }
        i.max(index + 1)
    }

    fn finish(mut self, path: &Path, lang: Lang) -> ForeignFile {
        let key = file_key(path);
        if lang == Lang::Kotlin && !self.top_level_members.is_empty() {
            let stem = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("")
                .to_owned();
            let facade = self
                .jvm_name
                .clone()
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| format!("{stem}Kt"));
            if !facade.is_empty() {
                let fqn = if self.package.is_empty() {
                    facade.clone()
                } else {
                    format!("{}.{}", self.package, facade)
                };
                let range = self
                    .top_level_members
                    .first()
                    .map(|member| member.range)
                    .unwrap_or(Range {
                        start: crate::text::Position {
                            line: 0,
                            character: 0,
                        },
                        end: crate::text::Position {
                            line: 0,
                            character: 0,
                        },
                    });
                let members = std::mem::take(&mut self.top_level_members);
                self.types.push(ForeignType {
                    fqn,
                    name: facade.clone(),
                    package: self.package.clone(),
                    kind: SymbolKind::Class,
                    detail: format!("class {facade} (Kotlin file facade)"),
                    container: None,
                    range,
                    members,
                });
            }
        }
        ForeignFile {
            key,
            path: path.to_path_buf(),
            types: self.types,
        }
    }
}

/// Parses one foreign source file into its compact declaration index.
pub fn parse_file(path: &Path, text: &str) -> Option<ForeignFile> {
    let lang = language(path)?;
    let toks = tokenize(text, lang);
    let mut parser = Parser::new(text, lang, toks);
    let end = parser.toks.len();
    parser.parse_scope(0, end, None, true);
    Some(parser.finish(path, lang))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(path: &str, text: &str) -> Vec<(String, String, SymbolKind)> {
        let file = parse_file(Path::new(path), text).expect("parsed");
        let mut out = Vec::new();
        for ty in &file.types {
            out.push((ty.fqn.clone(), ty.detail.clone(), ty.kind));
            for member in &ty.members {
                out.push((
                    format!("{}.{}", ty.fqn, member.name),
                    member.detail.clone(),
                    member.kind,
                ));
            }
        }
        out
    }

    #[test]
    fn indexes_kotlin_types_nested_facade_and_skips_strings_and_comments() {
        let text = r#"
@file:JvmName("Helpers")
package com.example

// class Commented
/* interface AlsoCommented { class Hidden } */
class Widget(val x: Int) {
    fun member() { val s = "class NotAType"; val t = "${foo("object Nope")}" }
    class Nested
    object InnerObject
}
interface Service
fun interface Callback { fun call() }
object Registry { val field = 1 }
enum class Color { RED, GREEN }
annotation class Marker
typealias Alias = Widget
class Outer {
    class Deep
}
fun topLevel(value: Int): Int = value
val topProp: String = "class Fake"
"#;
        let entries = names("src/main/kotlin/com/example/Widgets.kt", text);
        let fqns: Vec<&str> = entries.iter().map(|(fqn, _, _)| fqn.as_str()).collect();
        assert!(fqns.contains(&"com.example.Widget"), "{fqns:?}");
        assert!(fqns.contains(&"com.example.Widget.Nested"), "{fqns:?}");
        assert!(fqns.contains(&"com.example.Widget.InnerObject"), "{fqns:?}");
        assert!(fqns.contains(&"com.example.Service"), "{fqns:?}");
        assert!(fqns.contains(&"com.example.Callback"), "{fqns:?}");
        assert!(fqns.contains(&"com.example.Registry"), "{fqns:?}");
        assert!(fqns.contains(&"com.example.Color"), "{fqns:?}");
        assert!(fqns.contains(&"com.example.Marker"), "{fqns:?}");
        assert!(fqns.contains(&"com.example.Alias"), "{fqns:?}");
        assert!(fqns.contains(&"com.example.Outer.Deep"), "{fqns:?}");
        assert!(fqns.contains(&"com.example.Helpers"), "{fqns:?}");
        assert!(fqns.contains(&"com.example.Helpers.topLevel"), "{fqns:?}");
        assert!(fqns.contains(&"com.example.Helpers.topProp"), "{fqns:?}");
        assert!(!fqns.iter().any(|fqn| fqn.contains("NotAType")), "{fqns:?}");
        assert!(
            !fqns.iter().any(|fqn| fqn.contains("Commented")),
            "{fqns:?}"
        );
        assert!(!fqns.iter().any(|fqn| fqn.contains("Hidden")), "{fqns:?}");
        assert!(!fqns.iter().any(|fqn| fqn.contains("Nope")), "{fqns:?}");
    }

    #[test]
    fn indexes_groovy_and_scala_declarations() {
        let groovy = r#"
package com.example
// class Commented
@interface GroovyAnno {}
trait GroovyTrait {}
class GroovyThing {
    class Inner {}
    void run() { def s = "class Hidden"; }
}
enum GroovyEnum { A, B }
"#;
        let entries = names("src/main/groovy/com/example/Things.groovy", groovy);
        let fqns: Vec<&str> = entries.iter().map(|(fqn, _, _)| fqn.as_str()).collect();
        assert!(fqns.contains(&"com.example.GroovyAnno"), "{fqns:?}");
        assert!(fqns.contains(&"com.example.GroovyTrait"), "{fqns:?}");
        assert!(fqns.contains(&"com.example.GroovyThing"), "{fqns:?}");
        assert!(fqns.contains(&"com.example.GroovyThing.Inner"), "{fqns:?}");
        assert!(fqns.contains(&"com.example.GroovyEnum"), "{fqns:?}");
        assert!(!fqns.iter().any(|fqn| fqn.contains("Hidden")), "{fqns:?}");

        let scala = r#"
package com.example
// class Commented
class ScalaThing(val x: Int) {
  class Inner
  def run(): Unit = { val s = "class Hidden" }
}
trait ScalaTrait
object ScalaObject { class Nested }
enum ScalaEnum { case A, B }
type ScalaAlias = ScalaThing
"#;
        let entries = names("src/main/scala/com/example/Things.scala", scala);
        let fqns: Vec<&str> = entries.iter().map(|(fqn, _, _)| fqn.as_str()).collect();
        assert!(fqns.contains(&"com.example.ScalaThing"), "{fqns:?}");
        assert!(fqns.contains(&"com.example.ScalaThing.Inner"), "{fqns:?}");
        assert!(fqns.contains(&"com.example.ScalaTrait"), "{fqns:?}");
        assert!(fqns.contains(&"com.example.ScalaObject"), "{fqns:?}");
        assert!(fqns.contains(&"com.example.ScalaObject.Nested"), "{fqns:?}");
        assert!(fqns.contains(&"com.example.ScalaEnum"), "{fqns:?}");
        assert!(fqns.contains(&"com.example.ScalaAlias"), "{fqns:?}");
        assert!(!fqns.iter().any(|fqn| fqn.contains("Hidden")), "{fqns:?}");
    }
}
