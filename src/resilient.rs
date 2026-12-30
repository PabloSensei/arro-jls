//! Error-tolerant source repair around syntax errors.
//!
//! The Java parser in `java-lang` aborts on the first syntax error. To keep
//! the rest of an open document useful while the user is typing, we repair the
//! token stream locally around each reported error and parse again. Every
//! edit is recorded in a monotonic offset map from the repaired text back to
//! the original source, so AST spans, diagnostics and edits always refer to
//! the real document and never to synthetic text.

use java_lang::ast::CompilationUnit;

use crate::java::Issue;

/// Maximum number of targeted repairs before falling back to isolating the
/// broken line. Keeps pathological input bounded.
const MAX_REPAIRS: usize = 40;
/// Maximum number of isolation edits on top of targeted repairs.
const MAX_ISOLATIONS: usize = 24;

#[derive(Clone, Debug)]
enum AtomKind {
    Copied { orig_start: usize },
    Inserted { orig_start: usize, orig_end: usize },
}

#[derive(Clone, Debug)]
struct Atom {
    len: usize,
    kind: AtomKind,
}

/// Maps byte offsets in repaired text back to byte offsets in the original.
#[derive(Clone, Debug)]
pub struct OffsetMap {
    atoms: Vec<Atom>,
    original_len: usize,
}

impl OffsetMap {
    fn new(len: usize) -> Self {
        let atoms = if len == 0 {
            Vec::new()
        } else {
            vec![Atom {
                len,
                kind: AtomKind::Copied { orig_start: 0 },
            }]
        };
        Self {
            atoms,
            original_len: len,
        }
    }

    pub fn to_original(&self, offset: usize) -> usize {
        if self.atoms.is_empty() {
            return 0;
        }
        let mut cursor = 0usize;
        for atom in &self.atoms {
            let end = cursor + atom.len;
            if offset <= end {
                let local = offset.saturating_sub(cursor).min(atom.len);
                let mapped = match atom.kind {
                    AtomKind::Copied { orig_start } => orig_start + local,
                    AtomKind::Inserted {
                        orig_start,
                        orig_end,
                    } => {
                        if local == 0 {
                            orig_start
                        } else if local >= atom.len {
                            orig_end
                        } else {
                            orig_start
                        }
                    }
                };
                return mapped.min(self.original_len);
            }
            cursor = end;
        }
        match self.atoms.last().map(|atom| &atom.kind) {
            Some(AtomKind::Copied { orig_start }) => {
                (orig_start + self.atoms.last().unwrap().len).min(self.original_len)
            }
            Some(AtomKind::Inserted { orig_end, .. }) => (*orig_end).min(self.original_len),
            None => 0,
        }
    }

    /// Whether the repaired byte range overlaps synthetic text.
    pub fn is_synthetic(&self, start: usize, end: usize) -> bool {
        let mut cursor = 0usize;
        for atom in &self.atoms {
            let atom_end = cursor + atom.len;
            if matches!(atom.kind, AtomKind::Inserted { .. }) {
                if start == end {
                    if start > cursor && start < atom_end {
                        return true;
                    }
                } else if start < atom_end && end > cursor {
                    return true;
                }
            }
            cursor = atom_end;
        }
        false
    }

    pub fn map_span(&self, start: usize, end: usize) -> (usize, usize) {
        let mapped_start = self.to_original(start);
        let mapped_end = self.to_original(end);
        if mapped_end < mapped_start {
            (mapped_start, mapped_start)
        } else {
            (mapped_start, mapped_end)
        }
    }
}

struct Sourced {
    text: String,
    map: OffsetMap,
    affected: Vec<(usize, usize)>,
    first_edit: Option<usize>,
    /// Earliest syntax issue located by a prepass repair.
    prepass_issue: Option<Issue>,
}

impl Sourced {
    fn new(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            map: OffsetMap::new(text.len()),
            affected: Vec::new(),
            first_edit: None,
            prepass_issue: None,
        }
    }

    fn record_affected(&mut self, start: usize, end: usize) {
        let (left, right) = statement_bounds(&self.text, start, end);
        let (start, end) = self.map.map_span(left, right);
        if end >= start {
            self.affected.push((start, end));
        }
    }

    fn apply_edit(&mut self, start: usize, end: usize, replacement: &str) {
        let len = self.text.len();
        let mut start = start.min(len);
        let mut end = end.min(len).max(start);
        while start > 0 && !self.text.is_char_boundary(start) {
            start -= 1;
        }
        while end < len && !self.text.is_char_boundary(end) {
            end += 1;
        }
        if start > end {
            end = start;
        }
        if start == end && replacement.is_empty() {
            return;
        }
        let orig_start = self.map.to_original(start);
        let orig_end = self.map.to_original(end);
        self.record_affected(start, end);
        if self.first_edit.is_none() {
            self.first_edit = Some(orig_start);
        }

        let mut before: Vec<Atom> = Vec::new();
        let mut after: Vec<Atom> = Vec::new();
        let mut cursor = 0usize;
        for atom in self.map.atoms.drain(..) {
            let atom_start = cursor;
            let atom_end = cursor + atom.len;
            cursor = atom_end;
            if atom_end <= start {
                before.push(atom);
            } else if atom_start >= end {
                after.push(atom);
            } else {
                if start > atom_start {
                    before.push(split_atom(&atom, start - atom_start));
                }
                if atom_end > end {
                    let skip = end.saturating_sub(atom_start);
                    after.push(split_atom_offset(&atom, skip));
                }
            }
        }
        if !replacement.is_empty() {
            before.push(Atom {
                len: replacement.len(),
                kind: AtomKind::Inserted {
                    orig_start,
                    orig_end,
                },
            });
        }
        before.extend(after);
        self.map.atoms = before;
        self.text.replace_range(start..end, replacement);
    }

    /// Replaces text in a range with spaces while keeping offsets and the
    /// offset map unchanged. Newlines are preserved.
    fn blank_range(&mut self, start: usize, end: usize) {
        let len = self.text.len();
        let mut start = start.min(len);
        let mut end = end.min(len).max(start);
        while start > 0 && !self.text.is_char_boundary(start) {
            start -= 1;
        }
        while end < len && !self.text.is_char_boundary(end) {
            end += 1;
        }
        if start > end {
            end = start;
        }
        if start == end {
            return;
        }
        let orig_start = self.map.to_original(start);
        self.record_affected(start, end);
        if self.first_edit.is_none() {
            self.first_edit = Some(orig_start);
        }
        let original = &self.text[start..end];
        let mut replacement = String::with_capacity(original.len());
        for ch in original.chars() {
            if ch == '\n' || ch == '\r' {
                replacement.push(ch);
            } else {
                for _ in 0..ch.len_utf8() {
                    replacement.push(' ');
                }
            }
        }
        self.text.replace_range(start..end, &replacement);
    }
}

fn split_atom(atom: &Atom, at: usize) -> Atom {
    let at = at.min(atom.len);
    let (orig_start, orig_end) = match atom.kind {
        AtomKind::Copied { orig_start } => (orig_start, orig_start + at),
        AtomKind::Inserted {
            orig_start,
            orig_end,
        } => {
            let split = if at == 0 {
                orig_start
            } else if at >= atom.len {
                orig_end
            } else {
                orig_start
            };
            (orig_start, split)
        }
    };
    let kind = match atom.kind {
        AtomKind::Copied { orig_start } => AtomKind::Copied { orig_start },
        AtomKind::Inserted { .. } => AtomKind::Inserted {
            orig_start,
            orig_end,
        },
    };
    Atom { len: at, kind }
}

fn split_atom_offset(atom: &Atom, skip: usize) -> Atom {
    let skip = skip.min(atom.len);
    let len = atom.len - skip;
    let kind = match atom.kind {
        AtomKind::Copied { orig_start } => AtomKind::Copied {
            orig_start: orig_start + skip,
        },
        AtomKind::Inserted {
            orig_start,
            orig_end,
        } => {
            let split = if skip == 0 {
                orig_start
            } else if skip >= atom.len {
                orig_end
            } else {
                orig_start
            };
            AtomKind::Inserted {
                orig_start: split,
                orig_end,
            }
        }
    };
    Atom { len, kind }
}

fn line_bounds(text: &str, pos: usize) -> (usize, usize) {
    let mut pos = pos.min(text.len());
    while pos > 0 && !text.is_char_boundary(pos) {
        pos -= 1;
    }
    let start = text[..pos].rfind('\n').map_or(0, |index| index + 1);
    let end = text[pos..]
        .find('\n')
        .map_or(text.len(), |offset| pos + offset);
    (start, end)
}

/// Byte range of the statement containing `start..end`, used to keep repair
/// suppression local instead of dropping diagnostics for the whole line.
fn statement_bounds(text: &str, start: usize, end: usize) -> (usize, usize) {
    let len = text.len();
    let start = start.min(len);
    let end = end.min(len).max(start);
    let mut left = 0usize;
    let mut cursor = start;
    let mut depth = 0i32;
    while cursor > 0 {
        let ch = text[..cursor].chars().next_back().unwrap();
        let previous = cursor - ch.len_utf8();
        match ch {
            ')' | ']' => depth += 1,
            '(' | '[' => depth -= 1,
            ';' | '{' | '}' | '\n' if depth <= 0 => {
                left = cursor;
                break;
            }
            _ => {}
        }
        cursor = previous;
    }
    let mut right = len;
    let mut cursor = end;
    let mut depth = 0i32;
    while cursor < len {
        let ch = text[cursor..].chars().next().unwrap();
        let next = cursor + ch.len_utf8();
        match ch {
            '(' | '[' => depth += 1,
            ')' | ']' => depth -= 1,
            ';' if depth <= 0 => {
                right = next;
                break;
            }
            '{' | '}' | '\n' if depth <= 0 => {
                right = cursor;
                break;
            }
            _ => {}
        }
        cursor = next;
    }
    if right < left {
        right = left;
    }
    (left, right)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RKind {
    Word,
    Literal,
    Punct(char),
    Ellipsis,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct RTok {
    pub(crate) kind: RKind,
    pub(crate) start: usize,
    pub(crate) end: usize,
}

fn text_of<'a>(text: &'a str, token: &RTok) -> &'a str {
    &text[token.start..token.end]
}

fn is_reserved_keyword(word: &str) -> bool {
    matches!(
        word,
        "abstract"
            | "assert"
            | "boolean"
            | "break"
            | "byte"
            | "case"
            | "catch"
            | "char"
            | "class"
            | "const"
            | "continue"
            | "default"
            | "do"
            | "double"
            | "else"
            | "enum"
            | "extends"
            | "final"
            | "finally"
            | "float"
            | "for"
            | "goto"
            | "if"
            | "implements"
            | "import"
            | "instanceof"
            | "int"
            | "interface"
            | "long"
            | "native"
            | "new"
            | "package"
            | "private"
            | "protected"
            | "public"
            | "return"
            | "short"
            | "static"
            | "strictfp"
            | "super"
            | "switch"
            | "synchronized"
            | "this"
            | "throw"
            | "throws"
            | "transient"
            | "try"
            | "void"
            | "volatile"
            | "while"
            | "true"
            | "false"
            | "null"
    )
}

fn is_declaration_keyword(word: &str) -> bool {
    matches!(
        word,
        "abstract"
            | "boolean"
            | "byte"
            | "char"
            | "class"
            | "default"
            | "double"
            | "enum"
            | "final"
            | "float"
            | "int"
            | "interface"
            | "long"
            | "native"
            | "private"
            | "protected"
            | "public"
            | "record"
            | "short"
            | "static"
            | "strictfp"
            | "synchronized"
            | "transient"
            | "void"
            | "volatile"
    )
}

fn is_modifier_or_type_keyword(word: &str) -> bool {
    matches!(
        word,
        "abstract"
            | "boolean"
            | "byte"
            | "char"
            | "double"
            | "final"
            | "float"
            | "int"
            | "long"
            | "native"
            | "private"
            | "protected"
            | "public"
            | "short"
            | "static"
            | "strictfp"
            | "synchronized"
            | "transient"
            | "void"
            | "volatile"
    )
}

fn is_valid_after_dot(token: &RTok, text: &str) -> bool {
    match token.kind {
        RKind::Word => {
            let word = text_of(text, token);
            !is_reserved_keyword(word) || matches!(word, "class" | "this" | "super" | "new")
        }
        RKind::Punct('<') | RKind::Punct('*') | RKind::Punct('@') => true,
        _ => false,
    }
}

fn is_member_ref_name(token: &RTok, text: &str) -> bool {
    match token.kind {
        RKind::Word => {
            let word = text_of(text, token);
            !is_reserved_keyword(word) || word == "new"
        }
        RKind::Punct('<') => true,
        _ => false,
    }
}

pub(crate) struct LexResult {
    pub(crate) tokens: Vec<RTok>,
    pub(crate) fixes: Vec<(usize, &'static str)>,
}

fn skip_escape(text: &str, index: usize) -> usize {
    let len = text.len();
    if index + 1 >= len {
        return len;
    }
    let next = text[index + 1..].chars().next().unwrap();
    index + 1 + next.len_utf8()
}

pub(crate) fn lex(text: &str) -> LexResult {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut tokens = Vec::with_capacity(len / 6 + 1);
    let mut fixes = Vec::new();
    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Unicode whitespace.
        if b >= 0x80 {
            let ch = text[i..].chars().next().unwrap();
            if ch.is_whitespace() {
                i += ch.len_utf8();
                continue;
            }
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            let mut closed = false;
            while i + 1 < len {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                fixes.push((len, "*/"));
                i = len;
            }
            continue;
        }
        if b == b'"' {
            let start = i;
            if i + 2 < len && bytes[i + 1] == b'"' && bytes[i + 2] == b'"' {
                i += 3;
                let mut closed = false;
                while i < len {
                    if bytes[i] == b'\\' {
                        i = skip_escape(text, i);
                        continue;
                    }
                    if i + 2 < len
                        && bytes[i] == b'"'
                        && bytes[i + 1] == b'"'
                        && bytes[i + 2] == b'"'
                    {
                        i += 3;
                        closed = true;
                        break;
                    }
                    let ch = text[i..].chars().next().unwrap();
                    i += ch.len_utf8();
                }
                if !closed {
                    fixes.push((len, "\"\"\""));
                    i = len;
                }
                tokens.push(RTok {
                    kind: RKind::Literal,
                    start,
                    end: i,
                });
                continue;
            }
            i += 1;
            let mut closed = false;
            while i < len {
                let c = bytes[i];
                if c == b'\\' {
                    i = skip_escape(text, i);
                    continue;
                }
                if c == b'"' {
                    i += 1;
                    closed = true;
                    break;
                }
                if c == b'\n' || c == b'\r' {
                    break;
                }
                let ch = text[i..].chars().next().unwrap();
                i += ch.len_utf8();
            }
            if !closed {
                fixes.push((i, "\""));
            }
            tokens.push(RTok {
                kind: RKind::Literal,
                start,
                end: i,
            });
            continue;
        }
        if b == b'\'' {
            let start = i;
            i += 1;
            let mut closed = false;
            while i < len {
                let c = bytes[i];
                if c == b'\\' {
                    i = skip_escape(text, i);
                    continue;
                }
                if c == b'\'' {
                    i += 1;
                    closed = true;
                    break;
                }
                if c == b'\n' || c == b'\r' {
                    break;
                }
                let ch = text[i..].chars().next().unwrap();
                i += ch.len_utf8();
            }
            if !closed {
                fixes.push((i, "'"));
            }
            tokens.push(RTok {
                kind: RKind::Literal,
                start,
                end: i,
            });
            continue;
        }
        let ch = text[i..].chars().next().unwrap();
        if crate::java::is_ident_start(ch) {
            let start = i;
            i += ch.len_utf8();
            while i < len {
                let next = text[i..].chars().next().unwrap();
                if crate::java::is_ident_continue(next) {
                    i += next.len_utf8();
                } else {
                    break;
                }
            }
            tokens.push(RTok {
                kind: RKind::Word,
                start,
                end: i,
            });
            continue;
        }
        if ch.is_ascii_digit() || (ch == '.' && i + 1 < len && bytes[i + 1].is_ascii_digit()) {
            let start = i;
            i += ch.len_utf8();
            while i < len {
                let next = text[i..].chars().next().unwrap();
                if next.is_ascii_alphanumeric() || next == '_' {
                    i += next.len_utf8();
                } else if next == '.' {
                    // A dot belongs to the number only when followed by a digit.
                    let after = i + 1;
                    if after < len && bytes[after].is_ascii_digit() {
                        i += 1;
                    } else {
                        break;
                    }
                } else if (next == '+' || next == '-')
                    && i > start
                    && matches!(bytes[i - 1], b'e' | b'E' | b'p' | b'P')
                {
                    i += 1;
                } else {
                    break;
                }
            }
            tokens.push(RTok {
                kind: RKind::Literal,
                start,
                end: i,
            });
            continue;
        }
        if b == b'.' && i + 2 < len && bytes[i + 1] == b'.' && bytes[i + 2] == b'.' {
            tokens.push(RTok {
                kind: RKind::Ellipsis,
                start: i,
                end: i + 3,
            });
            i += 3;
            continue;
        }
        if b == b'=' && i + 1 < len && bytes[i + 1] == b'>' {
            // Treat `=>` (invalid Java) as one punctuation span.
            tokens.push(RTok {
                kind: RKind::Punct('>'),
                start: i,
                end: i + 2,
            });
            i += 2;
            continue;
        }
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'>' {
            tokens.push(RTok {
                kind: RKind::Punct('>'),
                start: i,
                end: i + 2,
            });
            i += 2;
            continue;
        }
        let start = i;
        i += ch.len_utf8();
        let kind = match ch {
            '{' | '}' | '(' | ')' | '[' | ']' | ';' | ',' | '.' | '@' | ':' | '=' | '<' | '>'
            | '*' | '+' | '-' | '/' | '&' | '|' | '?' | '!' | '~' | '^' | '%' => RKind::Punct(ch),
            _ => RKind::Punct(ch),
        };
        tokens.push(RTok {
            kind,
            start,
            end: i,
        });
    }
    LexResult { tokens, fixes }
}

fn missing_semicolon_starters(word: &str) -> bool {
    matches!(
        word,
        "return"
            | "throw"
            | "if"
            | "for"
            | "while"
            | "do"
            | "switch"
            | "try"
            | "break"
            | "continue"
            | "assert"
            | "synchronized"
            | "class"
            | "interface"
            | "enum"
            | "record"
            | "import"
            | "package"
            | "public"
            | "private"
            | "protected"
            | "static"
            | "final"
            | "abstract"
            | "native"
            | "transient"
            | "volatile"
            | "int"
            | "long"
            | "short"
            | "byte"
            | "char"
            | "boolean"
            | "float"
            | "double"
            | "void"
            | "var"
    )
}

/// Inserts a missing semicolon at a line break where the previous token ends
/// an expression/statement and the next line starts a token that cannot
/// continue that expression.
fn paren_starts_annotation(tokens: &[RTok], open_index: usize) -> bool {
    let mut cursor = match open_index.checked_sub(1) {
        Some(cursor) => cursor,
        None => return false,
    };
    while matches!(tokens[cursor].kind, RKind::Word | RKind::Punct('.')) {
        if cursor == 0 {
            return false;
        }
        cursor -= 1;
    }
    tokens[cursor].kind == RKind::Punct('@')
}

fn last_char_range(text: &str, end: usize) -> (usize, usize) {
    let end = end.min(text.len());
    let start = text[..end]
        .char_indices()
        .next_back()
        .map_or(end, |(index, _)| index);
    (start, end)
}

fn rtok_issue(original: &str, token: &RTok, missing: char) -> Issue {
    let (start, end) = last_char_range(original, token.end);
    Issue {
        start,
        end,
        message: format!("'{missing}' expected"),
    }
}

/// Preferred syntax diagnostic for a missing token: the range covers the last
/// character of the previous token, as javac reports it.
pub(crate) fn missing_token_issue(original: &str, before: usize, missing: char) -> Option<Issue> {
    let tokens = lex(original).tokens;
    let error_index = tokens
        .iter()
        .position(|candidate| candidate.start <= before && before < candidate.end)
        .or_else(|| {
            tokens
                .iter()
                .position(|candidate| candidate.start >= before)
        });
    let Some(error_index) = error_index else {
        let previous = tokens
            .iter()
            .rev()
            .find(|candidate| candidate.end <= before.min(original.len()))?;
        return Some(rtok_issue(original, previous, missing));
    };
    let error_token = tokens[error_index];
    let Some(previous) = error_index
        .checked_sub(1)
        .and_then(|index| tokens.get(index))
    else {
        return Some(rtok_issue(original, &error_token, missing));
    };
    let same_line = !original[previous.end..error_token.start].contains('\n');
    if missing == ';'
        && same_line
        && matches!(
            (previous.kind, error_token.kind),
            (RKind::Word, RKind::Word)
        )
        && {
            let word = text_of(original, previous);
            !word.chars().next().is_some_and(char::is_lowercase) || is_reserved_keyword(word)
        }
    {
        // The parser reports a missing semicolon at the declared name of a
        // local declaration (`int x = 1 }`); the token that misses `;` is at
        // the end of that declaration instead.
        let mut depth = 0i32;
        let mut last = *previous;
        let mut cursor = error_index;
        while let Some(token) = tokens.get(cursor).copied() {
            if cursor > error_index {
                let prior = tokens[cursor - 1];
                if original[prior.end..token.start].contains('\n') {
                    if depth == 0 {
                        break;
                    }
                    if token.kind == RKind::Word && is_reserved_keyword(text_of(original, &token)) {
                        return Some(rtok_issue(original, &last, ')'));
                    }
                }
            }
            if depth == 0 && token.kind == RKind::Punct('}') {
                break;
            }
            if token.kind == RKind::Punct(';') {
                break;
            }
            match token.kind {
                RKind::Punct('(') | RKind::Punct('[') | RKind::Punct('{') => depth += 1,
                RKind::Punct(')') | RKind::Punct(']') | RKind::Punct('}') => depth -= 1,
                _ => {}
            }
            last = token;
            cursor += 1;
        }
        return Some(rtok_issue(original, &last, missing));
    }
    Some(rtok_issue(original, previous, missing))
}

fn previous_token_issue(
    source: &Sourced,
    tokens: &[RTok],
    before: usize,
    missing: char,
) -> Option<Issue> {
    let previous = tokens
        .iter()
        .rev()
        .find(|candidate| candidate.end <= before && candidate.end > candidate.start)?;
    let (start, end) = last_char_range(&source.text, previous.end);
    let (start, end) = source.map.map_span(start, end);
    Some(Issue {
        start,
        end,
        message: format!("'{missing}' expected"),
    })
}

fn generic_prepass_issue(source: &Sourced, original: &str, pos: usize) -> Issue {
    let at = source.map.to_original(pos).min(original.len());
    let end = if at < original.len() {
        let ch = original[at..].chars().next().unwrap();
        at + ch.len_utf8()
    } else {
        at
    };
    Issue {
        start: at,
        end,
        message: "syntax error: unexpected token".to_owned(),
    }
}

fn record_prepass_issue(source: &mut Sourced, issue: Option<Issue>) {
    let Some(issue) = issue else { return };
    if source
        .prepass_issue
        .as_ref()
        .is_none_or(|existing| issue.start < existing.start)
    {
        source.prepass_issue = Some(issue);
    }
}

/// Inserts a missing semicolon at a line break where the previous token ends
/// an expression/statement and the next line starts a token that cannot
/// continue that expression.
fn repair_missing_semicolons(source: &mut Sourced, tokens: &[RTok]) -> bool {
    let mut edits: Vec<usize> = Vec::new();
    let mut parens: Vec<(bool, bool)> = Vec::new();
    let mut previous_was_control_close = false;
    let mut previous_was_annotation_close = false;
    for (index, token) in tokens.iter().enumerate() {
        if index > 0 && parens.is_empty() {
            let previous = tokens[index - 1];
            if source.text[previous.end..token.start].contains('\n') {
                let line_start = source.text[..previous.start]
                    .rfind('\n')
                    .map_or(0, |index| index + 1);
                let annotation_line = source.text[line_start..previous.end]
                    .trim_start()
                    .starts_with('@');
                let previous_ends = !previous_was_control_close
                    && !previous_was_annotation_close
                    && !annotation_line
                    && match previous.kind {
                        RKind::Word => {
                            let word = text_of(&source.text, &previous);
                            !is_reserved_keyword(word) || matches!(word, "true" | "false" | "null")
                        }
                        RKind::Literal => true,
                        RKind::Punct(')') | RKind::Punct(']') => true,
                        _ => false,
                    };
                let next_starts = match token.kind {
                    RKind::Punct('@') => true,
                    RKind::Word => missing_semicolon_starters(text_of(&source.text, token)),
                    _ => false,
                };
                if previous_ends && next_starts {
                    let issue = previous_token_issue(source, tokens, previous.end, ';');
                    record_prepass_issue(source, issue);
                    edits.push(token.start);
                }
            }
        }
        match token.kind {
            RKind::Punct('(') => {
                let control = index > 0
                    && tokens[index - 1].kind == RKind::Word
                    && matches!(
                        text_of(&source.text, &tokens[index - 1]),
                        "if" | "for" | "while" | "switch" | "catch" | "synchronized" | "try"
                    );
                let annotation = paren_starts_annotation(tokens, index);
                parens.push((control, annotation));
                previous_was_control_close = false;
                previous_was_annotation_close = false;
            }
            RKind::Punct(')') => {
                let (control, annotation) = parens.pop().unwrap_or((false, false));
                previous_was_control_close = control;
                previous_was_annotation_close = annotation;
            }
            _ => {
                previous_was_control_close = false;
                previous_was_annotation_close = false;
            }
        }
    }
    if edits.is_empty() {
        return false;
    }
    edits.sort_by_key(|&pos| std::cmp::Reverse(pos));
    edits.dedup();
    for pos in edits {
        source.apply_edit(pos, pos, ";");
    }
    true
}

fn apply_prepasses(source: &mut Sourced, original: &str) {
    // Close unterminated literals/comments so the rest of the file can parse.
    let LexResult { mut tokens, fixes } = lex(&source.text);
    if !fixes.is_empty() {
        let mut positions: Vec<(usize, &'static str)> = fixes;
        positions.sort_by_key(|(pos, _)| std::cmp::Reverse(*pos));
        positions.dedup_by_key(|(pos, _)| *pos);
        for (pos, _) in &positions {
            let issue = generic_prepass_issue(source, original, *pos);
            record_prepass_issue(source, Some(issue));
        }
        for (pos, delimiter) in positions {
            let mut pos = pos.min(source.text.len());
            // Stay on a character boundary.
            while pos > 0 && !source.text.is_char_boundary(pos) {
                pos -= 1;
            }
            source.apply_edit(pos, pos, delimiter);
        }
        tokens = lex(&source.text).tokens;
    }

    // Close argument lists that were left open before a statement or block
    // terminator, and close an unclosed lambda/block brace before a comma of
    // the enclosing argument list or enum body. Control-flow parentheses
    // (`for (;;)`, `try (...)`) may legitimately contain semicolons.
    #[derive(Clone, Copy)]
    enum Delim {
        Paren { call: bool, switch: bool },
        Bracket,
        Brace { comma: bool },
    }
    let accepts_comma = |entry: &Delim| match entry {
        Delim::Paren { .. } | Delim::Bracket => true,
        Delim::Brace { comma } => *comma,
    };
    let mut paren_edits: Vec<(usize, String)> = Vec::new();
    let mut stack: Vec<Delim> = Vec::new();
    let mut last_paren_was_switch = false;
    let mut angle_depth = 0i32;
    for (index, token) in tokens.iter().enumerate() {
        match token.kind {
            RKind::Punct('<') => angle_depth += 1,
            RKind::Punct('>') => {
                if text_of(&source.text, token) == ">" && angle_depth > 0 {
                    angle_depth -= 1;
                }
            }
            RKind::Punct('(') => {
                let previous_word = index > 0 && tokens[index - 1].kind == RKind::Word;
                let previous = if previous_word {
                    text_of(&source.text, &tokens[index - 1])
                } else {
                    ""
                };
                let control = matches!(
                    previous,
                    "if" | "for" | "while" | "switch" | "catch" | "synchronized" | "try"
                );
                stack.push(Delim::Paren {
                    call: !control,
                    switch: previous == "switch",
                });
                last_paren_was_switch = false;
            }
            RKind::Punct('[') => stack.push(Delim::Bracket),
            RKind::Punct('{') => {
                angle_depth = 0;
                let previous = index.checked_sub(1).and_then(|i| tokens.get(i));
                let prev_word = previous
                    .filter(|token| token.kind == RKind::Word)
                    .map(|token| text_of(&source.text, token));
                let prev_kind = previous.map(|token| token.kind);
                let enum_header = prev_word.is_some_and(|_| {
                    tokens[..index]
                        .iter()
                        .rev()
                        .take_while(|token| {
                            !matches!(
                                token.kind,
                                RKind::Punct(';') | RKind::Punct('{') | RKind::Punct('}')
                            )
                        })
                        .any(|token| {
                            token.kind == RKind::Word && text_of(&source.text, token) == "enum"
                        })
                });
                let array_initializer = matches!(
                    prev_kind,
                    Some(RKind::Punct('='))
                        | Some(RKind::Punct('('))
                        | Some(RKind::Punct('['))
                        | Some(RKind::Punct(','))
                        | Some(RKind::Punct(']'))
                ) || prev_word == Some("return")
                    || prev_word == Some("default")
                    || (matches!(prev_kind, Some(RKind::Punct('{')))
                        && matches!(stack.last(), Some(Delim::Brace { comma: true })));
                let comma = enum_header || last_paren_was_switch || array_initializer;
                stack.push(Delim::Brace { comma });
                last_paren_was_switch = false;
            }
            RKind::Punct(')') => {
                last_paren_was_switch = false;
                if let Some(Delim::Paren { switch, .. }) = stack.last().copied() {
                    last_paren_was_switch = switch;
                    stack.pop();
                }
            }
            RKind::Punct(']') => {
                if matches!(stack.last(), Some(Delim::Bracket)) {
                    stack.pop();
                }
            }
            RKind::Punct(',') if angle_depth == 0 => {
                let mut closers = String::new();
                while matches!(stack.last(), Some(Delim::Brace { comma: false }))
                    && stack[..stack.len() - 1].iter().any(accepts_comma)
                {
                    stack.pop();
                    closers.push('}');
                }
                if !closers.is_empty() {
                    paren_edits.push((token.start, closers));
                }
            }
            RKind::Punct('}') => {
                angle_depth = 0;
                let mut closers = String::new();
                while matches!(stack.last(), Some(Delim::Paren { call: true, .. })) {
                    stack.pop();
                    closers.push(')');
                }
                if !closers.is_empty() {
                    paren_edits.push((token.start, closers));
                }
                if matches!(stack.last(), Some(Delim::Brace { .. })) {
                    stack.pop();
                }
            }
            RKind::Punct(';') => {
                angle_depth = 0;
                let mut closers = String::new();
                while matches!(stack.last(), Some(Delim::Paren { call: true, .. })) {
                    stack.pop();
                    closers.push(')');
                }
                if !closers.is_empty() {
                    paren_edits.push((token.start, closers));
                }
            }
            _ => {}
        }
    }
    if !paren_edits.is_empty() {
        for (pos, closers) in &paren_edits {
            if closers.contains(')') {
                let issue = previous_token_issue(source, &tokens, *pos, ')');
                record_prepass_issue(source, issue);
            }
        }
        paren_edits.sort_by_key(|(pos, _)| std::cmp::Reverse(*pos));
        for (pos, closers) in paren_edits {
            source.apply_edit(pos, pos, &closers);
        }
        tokens = lex(&source.text).tokens;
    }
    if repair_missing_semicolons(source, &tokens) {
        tokens = lex(&source.text).tokens;
    }

    // Repair orphan dots (missing member name) and orphan `::`.
    for _ in 0..3 {
        let mut edits: Vec<(usize, &'static str)> = Vec::new();
        for (index, token) in tokens.iter().enumerate() {
            if token.kind == RKind::Punct('.') {
                let next = tokens.get(index + 1);
                let newline_before_next =
                    next.is_some_and(|next| source.text[token.end..next.start].contains('\n'));
                let next_starts_statement = newline_before_next
                    && next.is_some_and(|next| {
                        matches!(
                            next.kind,
                            RKind::Word | RKind::Literal | RKind::Punct('@') | RKind::Punct('{')
                        )
                    });
                let needs_name = match next {
                    Some(next) => !is_valid_after_dot(next, &source.text) || next_starts_statement,
                    None => true,
                };
                if needs_name {
                    let closes_statement = next.is_none()
                        || next.is_some_and(|next| next.kind == RKind::Punct('}'))
                        || next_starts_statement;
                    edits.push((token.end, if closes_statement { "x;" } else { "x" }));
                }
            } else if token.kind == RKind::Punct(':')
                && tokens
                    .get(index + 1)
                    .is_some_and(|next| next.kind == RKind::Punct(':'))
            {
                let next = tokens.get(index + 2);
                let needs_name = match next {
                    Some(next) => !is_member_ref_name(next, &source.text),
                    None => true,
                };
                if needs_name {
                    let second = tokens[index + 1];
                    edits.push((second.end, "x"));
                }
            }
        }
        if edits.is_empty() {
            break;
        }
        edits.sort_by_key(|(pos, _)| std::cmp::Reverse(*pos));
        edits.dedup_by_key(|(pos, _)| *pos);
        for (pos, _) in &edits {
            let issue = generic_prepass_issue(source, original, *pos);
            record_prepass_issue(source, Some(issue));
        }
        for (pos, replacement) in edits {
            let pos = pos.min(source.text.len());
            source.apply_edit(pos, pos, replacement);
        }
        tokens = lex(&source.text).tokens;
    }
}

fn mapped_error_issue(error: &java_lang::Error, source: &Sourced, original: &str) -> Issue {
    let span = error.span();
    let start = span.start().min(source.text.len());
    let end = span.end().min(source.text.len()).max(start);
    let (start, end) = source.map.map_span(start, end);
    let start = start.min(original.len());
    let end = end.min(original.len()).max(start);
    let missing = match error.message() {
        "expected ;" => Some(';'),
        "expected )" => Some(')'),
        _ => None,
    };
    if let Some(missing) = missing
        && let Some(issue) = missing_token_issue(original, start, missing)
    {
        return issue;
    }
    let end = if start == end && start < original.len() {
        let ch = original[start..].chars().next().unwrap();
        start + ch.len_utf8()
    } else {
        end
    };
    Issue {
        start,
        end,
        message: format!("syntax error: {}", error.message()),
    }
}

fn insert_text(source: &mut Sourced, pos: usize, text: &str) {
    let pos = pos.min(source.text.len());
    source.apply_edit(pos, pos, text);
}

fn prev_token(tokens: &[RTok], index: usize) -> Option<RTok> {
    index
        .checked_sub(1)
        .and_then(|position| tokens.get(position).copied())
}

fn token_at_or_after(tokens: &[RTok], offset: usize) -> usize {
    tokens.partition_point(|token| token.end <= offset)
}

fn repair_annotation(source: &mut Sourced, tokens: &[RTok], at_index: usize) -> bool {
    let Some(at_token) = tokens.get(at_index).copied() else {
        return false;
    };
    if at_token.kind != RKind::Punct('@') {
        return false;
    }
    let mut cursor = at_index + 1;
    let Some(first_name) = tokens.get(cursor).copied() else {
        insert_text(source, at_token.end, "x");
        return true;
    };
    if first_name.kind != RKind::Word
        || is_reserved_keyword(text_of(&source.text, &first_name))
            && text_of(&source.text, &first_name) != "interface"
    {
        insert_text(source, at_token.end, "x");
        return true;
    }
    cursor += 1;
    while tokens
        .get(cursor)
        .is_some_and(|token| token.kind == RKind::Punct('.'))
        && tokens
            .get(cursor + 1)
            .is_some_and(|token| token.kind == RKind::Word)
    {
        cursor += 2;
    }
    let Some(open) = tokens.get(cursor).copied() else {
        return false;
    };
    if open.kind != RKind::Punct('(') {
        return false;
    }
    let mut depth = 0i32;
    let mut close_index = None;
    let mut decl_index = None;
    for (index, token) in tokens.iter().enumerate().skip(cursor) {
        if token.kind == RKind::Punct('(') {
            depth += 1;
        } else if token.kind == RKind::Punct(')') {
            depth -= 1;
            if depth == 0 {
                close_index = Some(index);
                break;
            }
        } else if depth == 1 && token.kind == RKind::Word {
            let word = text_of(&source.text, token);
            let preceded_by_dot = index > 0
                && tokens
                    .get(index - 1)
                    .is_some_and(|previous| previous.kind == RKind::Punct('.'));
            if is_declaration_keyword(word) && !preceded_by_dot && word != "class" {
                decl_index = Some(index);
                break;
            }
            if word == "class"
                && !preceded_by_dot
                && tokens
                    .get(index + 1)
                    .is_some_and(|next| next.kind == RKind::Word || next.kind == RKind::Punct('{'))
            {
                decl_index = Some(index);
                break;
            }
        }
    }
    if let Some(decl) = decl_index {
        let previous = prev_token(tokens, decl);
        match previous {
            None => {
                insert_text(source, open.end, ")");
                return true;
            }
            Some(previous) if previous.kind == RKind::Punct('(') => {
                insert_text(source, previous.end, ")");
                return true;
            }
            Some(previous) if previous.kind == RKind::Punct(',') => {
                // Drop the trailing comma and close the argument list.
                source.apply_edit(previous.start, previous.end, "");
                return true;
            }
            Some(previous) if previous.kind == RKind::Punct('=') => {
                insert_text(source, previous.end, "null)");
                return true;
            }
            Some(previous) => {
                insert_text(source, previous.end, ")");
                return true;
            }
        }
    }
    if let Some(close_idx) = close_index {
        let previous = prev_token(tokens, close_idx);
        match previous.map(|token| token.kind) {
            Some(RKind::Punct('=')) => {
                let previous = previous.unwrap();
                insert_text(source, previous.end, "null");
                return true;
            }
            Some(RKind::Punct(',')) => {
                let previous = previous.unwrap();
                source.apply_edit(previous.start, previous.end, "");
                return true;
            }
            Some(RKind::Punct('(')) => {
                // Empty argument list: still valid; let the caller try later.
                return false;
            }
            _ => {
                // The annotation arguments look syntactically plausible; the
                // error is probably in the declaration after the annotation.
                return false;
            }
        }
    }
    // Unclosed annotation without an obvious declaration boundary: close at
    // the end of the current line if possible.
    let (_, line_end) = line_bounds(&source.text, open.end);
    match tokens
        .iter()
        .rev()
        .find(|token| token.start >= open.end && token.end <= line_end)
    {
        Some(previous) => {
            if previous.kind == RKind::Punct('=') {
                insert_text(source, previous.end, "null)");
            } else if previous.kind == RKind::Punct(',') {
                source.apply_edit(previous.start, previous.end, "");
            } else {
                insert_text(source, previous.end, ")");
            }
        }
        None => insert_text(source, open.end, ")"),
    }
    true
}

/// A local or nested class whose body failed to parse makes the parser report
/// an error at the declaration keyword. Repair the first incomplete statement
/// before a closing brace inside that body instead of treating the keyword as
/// a broken expression.
fn repair_inner_class_error(source: &mut Sourced, tokens: &[RTok], keyword_index: usize) -> bool {
    let mut open = None;
    let mut cursor = keyword_index + 1;
    while cursor < tokens.len() {
        match tokens[cursor].kind {
            RKind::Punct('{') => {
                open = Some(cursor);
                break;
            }
            RKind::Punct(';') | RKind::Punct('}') => return false,
            _ => cursor += 1,
        }
    }
    let Some(open) = open else {
        return false;
    };
    let mut depth = 0i32;
    for index in open..tokens.len() {
        let token = tokens[index];
        match token.kind {
            RKind::Punct('{') => depth += 1,
            RKind::Punct('}') => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
                if depth > 0 && index > open + 1 {
                    let previous = tokens[index - 1];
                    let previous_ends_statement = matches!(
                        previous.kind,
                        RKind::Punct(';')
                            | RKind::Punct('{')
                            | RKind::Punct('}')
                            | RKind::Punct(':')
                    );
                    if !previous_ends_statement {
                        insert_text(source, previous.end, ";");
                        return true;
                    }
                }
            }
            _ => {}
        }
    }
    false
}

fn last_token_on_line(text: &str, tokens: &[RTok], pos: usize) -> Option<RTok> {
    let (line_start, line_end) = line_bounds(text, pos);
    tokens
        .iter()
        .rev()
        .find(|token| token.start >= line_start && token.end <= line_end)
        .copied()
}

fn unmatched_angle_before(tokens: &[RTok], end_index: usize) -> bool {
    let mut depth = 0i32;
    let mut index = end_index;
    while index > 0 {
        index -= 1;
        match tokens[index].kind {
            RKind::Punct('>') => depth += 1,
            RKind::Punct('<') => {
                if depth == 0 {
                    return true;
                }
                depth -= 1;
            }
            RKind::Punct(';') | RKind::Punct('{') | RKind::Punct('}') => break,
            _ => {}
        }
    }
    false
}

fn repair_new(source: &mut Sourced, tokens: &[RTok], new_index: usize) -> bool {
    let Some(new_token) = tokens.get(new_index).copied() else {
        return false;
    };
    let mut cursor = new_index + 1;
    let Some(first) = tokens.get(cursor).copied() else {
        insert_text(source, new_token.end, " Object()");
        return true;
    };
    let can_start_type = match first.kind {
        RKind::Word => {
            let word = text_of(&source.text, &first);
            !is_reserved_keyword(word)
                || matches!(
                    word,
                    "boolean" | "byte" | "char" | "double" | "float" | "int" | "long" | "short"
                )
        }
        RKind::Punct('@') => true,
        _ => false,
    };
    if !can_start_type {
        insert_text(source, new_token.end, " Object()");
        return true;
    }
    cursor += 1;
    // Optional qualified path and generic arguments.
    let mut angle_depth = 0i32;
    let mut last_type_token = first;
    while cursor < tokens.len() {
        let token = tokens[cursor];
        match token.kind {
            RKind::Punct('.') => {
                if let Some(next) = tokens.get(cursor + 1).copied()
                    && next.kind == RKind::Word
                {
                    last_type_token = next;
                    cursor += 2;
                    continue;
                }
                break;
            }
            RKind::Punct('<') => {
                // Empty diamond: insert a placeholder type argument.
                if tokens
                    .get(cursor + 1)
                    .is_some_and(|next| next.kind == RKind::Punct('>'))
                {
                    insert_text(source, token.end, "Object");
                    return true;
                }
                angle_depth += 1;
                last_type_token = token;
                cursor += 1;
            }
            RKind::Punct('>') if angle_depth > 0 => {
                angle_depth -= 1;
                last_type_token = token;
                cursor += 1;
            }
            RKind::Word if angle_depth > 0 => {
                last_type_token = token;
                cursor += 1;
            }
            _ if angle_depth > 0 => {
                last_type_token = token;
                cursor += 1;
            }
            _ => break,
        }
    }
    if angle_depth > 0 {
        insert_text(source, last_type_token.end, ">");
        return true;
    }
    if let Some(next) = tokens.get(cursor).copied()
        && (next.kind == RKind::Punct('(')
            || next.kind == RKind::Punct('{')
            || next.kind == RKind::Punct('['))
    {
        return false;
    }
    insert_text(source, last_type_token.end, "()");
    true
}

fn brace_depth_before(tokens: &[RTok], index: usize) -> i32 {
    let mut depth = 0i32;
    for token in tokens.iter().take(index) {
        match token.kind {
            RKind::Punct('{') => depth += 1,
            RKind::Punct('}') => depth -= 1,
            _ => {}
        }
    }
    depth
}

fn is_member_only_modifier(word: &str) -> bool {
    matches!(
        word,
        "private"
            | "public"
            | "protected"
            | "static"
            | "abstract"
            | "native"
            | "transient"
            | "volatile"
            | "strictfp"
    )
}

/// Whether the tokens at `index` start a class member declaration (possibly
/// preceded by annotations) and the preceding token ends a statement or block.
/// Used when an unclosed method body makes the parser treat the next member as
/// an expression.
fn looks_like_member_start(source: &Sourced, tokens: &[RTok], index: usize) -> bool {
    let mut cursor = index;
    loop {
        let Some(token) = tokens.get(cursor).copied() else {
            return false;
        };
        if token.kind != RKind::Punct('@') {
            break;
        }
        cursor += 1;
        let Some(name) = tokens.get(cursor).copied() else {
            return false;
        };
        if name.kind != RKind::Word {
            return false;
        }
        cursor += 1;
        while tokens
            .get(cursor)
            .is_some_and(|token| token.kind == RKind::Punct('.'))
            && tokens
                .get(cursor + 1)
                .is_some_and(|token| token.kind == RKind::Word)
        {
            cursor += 2;
        }
        if tokens
            .get(cursor)
            .is_some_and(|token| token.kind == RKind::Punct('('))
        {
            let mut depth = 0i32;
            while cursor < tokens.len() {
                match tokens[cursor].kind {
                    RKind::Punct('(') => depth += 1,
                    RKind::Punct(')') => {
                        depth -= 1;
                        if depth == 0 {
                            cursor += 1;
                            break;
                        }
                    }
                    _ => {}
                }
                cursor += 1;
            }
            if depth != 0 {
                return false;
            }
        }
    }
    let mut member_modifier = false;
    while let Some(token) = tokens.get(cursor).copied() {
        if token.kind != RKind::Word {
            break;
        }
        let word = text_of(&source.text, &token);
        if !matches!(
            word,
            "private"
                | "public"
                | "protected"
                | "static"
                | "abstract"
                | "final"
                | "native"
                | "synchronized"
                | "transient"
                | "volatile"
                | "strictfp"
                | "default"
                | "sealed"
        ) {
            break;
        }
        if is_member_only_modifier(word) {
            member_modifier = true;
        }
        cursor += 1;
    }
    if member_modifier {
        return true;
    }
    // Detect a method declaration: type tokens, name, then `(`.
    let mut probe = cursor;
    let Some(first) = tokens.get(probe) else {
        return false;
    };
    if first.kind != RKind::Word {
        return false;
    }
    probe += 1;
    while probe < tokens.len() {
        match tokens[probe].kind {
            RKind::Punct('.')
            | RKind::Punct('<')
            | RKind::Punct('>')
            | RKind::Punct('?')
            | RKind::Punct(',')
            | RKind::Punct('[')
            | RKind::Punct(']') => probe += 1,
            RKind::Word => probe += 1,
            _ => break,
        }
    }
    if let (Some(name), Some(open)) = (tokens.get(probe), tokens.get(probe + 1)) {
        return name.kind == RKind::Word && open.kind == RKind::Punct('(');
    }
    false
}

fn repair_error(source: &mut Sourced, tokens: &[RTok], error: &java_lang::Error) -> bool {
    let message = error.message();
    let err_start = error.span().start().min(source.text.len());
    let idx = token_at_or_after(tokens, err_start);
    let err_token = tokens.get(idx).copied();
    let previous = prev_token(tokens, idx);

    if matches!(
        message,
        "expected expression" | "expected type" | "expected ;" | "expected identifier"
    ) && brace_depth_before(tokens, idx) >= 2
        && previous.is_some_and(|token| {
            matches!(
                token.kind,
                RKind::Punct(';') | RKind::Punct('}') | RKind::Punct('{')
            )
        })
        && looks_like_member_start(source, tokens, idx)
    {
        insert_text(source, err_start, "}");
        return true;
    }

    if (message == "expected type" || message == "expected expression")
        && err_token.is_some_and(|token| token.kind == RKind::Punct('@'))
        && repair_annotation(source, tokens, idx)
    {
        return true;
    }

    if message == "expected type after new" {
        let new_index = tokens
            .get(idx)
            .filter(|token| text_of(&source.text, token) == "new")
            .map(|_| idx)
            .or_else(|| {
                previous
                    .filter(|token| text_of(&source.text, token) == "new")
                    .map(|_| idx - 1)
            });
        if let Some(new_index) = new_index
            && repair_new(source, tokens, new_index)
        {
            return true;
        }
    }

    if message == "expected ;" {
        // A missing semicolon after a declaration with generic type arguments
        // can make the parser report the error early, at a comma inside `<...>`.
        // Repair at the end of the line instead of corrupting the type.
        let comma_in_type = err_token.is_some_and(|token| token.kind == RKind::Punct(','))
            && unmatched_angle_before(tokens, idx);
        if comma_in_type && let Some(last) = last_token_on_line(&source.text, tokens, err_start) {
            insert_text(source, last.end, ";");
            return true;
        }
        if let Some(err_token) = err_token
            && matches!(err_token.kind, RKind::Punct(')') | RKind::Punct(']'))
        {
            source.apply_edit(err_token.start, err_token.end, "");
            return true;
        }
        let Some(previous) = previous else {
            return false;
        };
        // A member declaration following an unclosed method body: close the
        // previous member before the declaration's return type.
        if let Some(err_token) = err_token
            && err_token.kind == RKind::Word
            && tokens
                .get(idx + 1)
                .is_some_and(|next| next.kind == RKind::Punct('('))
            && previous.kind == RKind::Word
            && is_modifier_or_type_keyword(text_of(&source.text, &previous))
        {
            let before_previous = idx.checked_sub(2).and_then(|i| tokens.get(i));
            if before_previous.is_none_or(|token| {
                matches!(
                    token.kind,
                    RKind::Punct(';') | RKind::Punct('{') | RKind::Punct('}')
                )
            }) {
                insert_text(source, previous.start, "}");
                return true;
            }
        }
        if previous.kind == RKind::Punct(';') {
            return false;
        }
        insert_text(source, previous.end, ";");
        return true;
    }

    if message == "expected )"
        && let Some(previous) = previous
        && previous.kind == RKind::Word
        && let Some(err_token) = err_token
        && (err_token.kind == RKind::Literal
            || (idx > 1
                && tokens
                    .get(idx - 2)
                    .is_some_and(|token| token.kind == RKind::Punct('.'))))
    {
        insert_text(source, previous.end, "(");
        return true;
    }

    if message == "expected )" || message == "expected ]" || message == "expected }" {
        let closer = match message {
            "expected )" => ")",
            "expected ]" => "]",
            _ => "}",
        };
        if let Some(previous) = previous {
            insert_text(source, previous.end, closer);
        } else {
            insert_text(source, err_start, closer);
        }
        return true;
    }

    if message == "invalid assignment target" {
        let (line_start, line_end) = line_bounds(&source.text, err_start);
        if source.text[line_start..line_end].contains('=')
            && let Some(last) = last_token_on_line(&source.text, tokens, err_start)
        {
            insert_text(source, last.end, ";");
            return true;
        }
    }

    if message == "expected (" || message == "expected {" {
        insert_text(
            source,
            err_start,
            if message == "expected (" { "()" } else { "{" },
        );
        return true;
    }

    if message == "expected expression" {
        if let Some(err_token) = err_token
            && matches!(
                err_token.kind,
                RKind::Punct(')') | RKind::Punct(']') | RKind::Punct('}')
            )
            && previous.is_none_or(|token| {
                matches!(
                    token.kind,
                    RKind::Punct(';') | RKind::Punct('{') | RKind::Punct('}')
                )
            })
        {
            source.apply_edit(err_token.start, err_token.end, "");
            return true;
        }
        if let Some(err_token) = err_token
            && err_token.kind == RKind::Word
            && matches!(
                text_of(&source.text, &err_token),
                "class" | "interface" | "enum" | "record"
            )
            && repair_inner_class_error(source, tokens, idx)
        {
            return true;
        }
        // An incomplete binary/assignment expression or argument list: a
        // synthetic placeholder keeps the rest of the statement parseable.
        insert_text(source, err_start, "null");
        return true;
    }

    if message == "expected type"
        && let Some(err_token) = err_token
        && err_token.kind == RKind::Word
        && matches!(
            text_of(&source.text, &err_token),
            "class" | "interface" | "enum" | "record"
        )
        && repair_inner_class_error(source, tokens, idx)
    {
        return true;
    }

    if message == "expected type"
        && brace_depth_before(tokens, idx) == 1
        && previous.is_some_and(|token| token.kind == RKind::Punct('}'))
        && let Some(close_index) = tokens[..idx]
            .iter()
            .rposition(|token| token.kind == RKind::Punct('}'))
    {
        let close = tokens[close_index];
        source.apply_edit(close.start, close.end, "");
        return true;
    }

    if message == "expected identifier" {
        if let Some(previous) = previous {
            if previous.kind == RKind::Punct('.') {
                insert_text(source, previous.end, "x");
                return true;
            }
            if previous.kind == RKind::Punct(':')
                && idx >= 2
                && tokens
                    .get(idx - 2)
                    .is_some_and(|token| token.kind == RKind::Punct(':'))
            {
                insert_text(source, previous.end, "x");
                return true;
            }
            if tokens
                .get(idx)
                .is_some_and(|token| token.kind != RKind::Punct(';'))
            {
                insert_text(source, err_start, "x");
                return true;
            }
        } else {
            insert_text(source, err_start, "x");
            return true;
        }
        return false;
    }

    if message == "expected ," {
        if let Some(previous) = previous
            && unmatched_angle_before(tokens, idx)
        {
            insert_text(source, previous.end, ">");
            return true;
        }
        if let Some(previous) = previous {
            insert_text(source, previous.end, ",");
            return true;
        }
        return false;
    }

    false
}

fn apply_error_repair(source: &mut Sourced, tokens: &[RTok], error: &java_lang::Error) -> bool {
    repair_error(source, tokens, error)
}

/// Drops an incomplete trailing member or statement at the end of the file and
/// closes any delimiters that are still open. This keeps all complete methods
/// before the truncation point in the model.
fn repair_eof_tail(source: &mut Sourced, tokens: &[RTok], errored_at: usize) -> bool {
    let len = source.text.len();
    let at = errored_at.min(len);
    if !source.text[at..].chars().all(char::is_whitespace) {
        return false;
    }
    let mut cut = 0usize;
    for token in tokens.iter().rev() {
        if matches!(
            token.kind,
            RKind::Punct(';') | RKind::Punct('{') | RKind::Punct('}')
        ) {
            cut = token.end;
            break;
        }
    }
    let mut changed = false;
    if cut < len && source.text[cut..].chars().any(|ch| !ch.is_whitespace()) {
        source.blank_range(cut, len);
        changed = true;
    }
    let mut stack: Vec<char> = Vec::new();
    for token in tokens.iter().filter(|token| token.end <= cut) {
        match token.kind {
            RKind::Punct('{') => stack.push('}'),
            RKind::Punct('(') => stack.push(')'),
            RKind::Punct('[') => stack.push(']'),
            RKind::Punct('}') | RKind::Punct(')') | RKind::Punct(']') => {
                if let Some(closer) = stack.last()
                    && ((*closer == '}' && token.kind == RKind::Punct('}'))
                        || (*closer == ')' && token.kind == RKind::Punct(')'))
                        || (*closer == ']' && token.kind == RKind::Punct(']')))
                {
                    stack.pop();
                }
            }
            _ => {}
        }
    }
    if !stack.is_empty() {
        let closers: String = stack.iter().rev().collect();
        insert_text(source, source.text.len(), &closers);
        changed = true;
    }
    changed
}

fn isolate_error(source: &mut Sourced, tokens: &[RTok], offset: usize) -> bool {
    let len = source.text.len();
    if tokens.is_empty() {
        return false;
    }
    let idx = token_at_or_after(tokens, offset).min(tokens.len() - 1);
    let line = line_bounds(&source.text, offset);
    let line_text = &source.text[line.0..line.1];
    if line_text.chars().any(|ch| !ch.is_whitespace()) {
        source.blank_range(line.0, line.1);
        return true;
    }
    let target = tokens[idx];
    if target.start < target.end && target.end <= len {
        source.blank_range(target.start, target.end);
        return true;
    }
    false
}

/// Parsed unit together with the map back to the original source.
pub struct RepairedParse {
    pub unit: CompilationUnit,
    pub map: OffsetMap,
    pub affected: Vec<(usize, usize)>,
}

/// Parses `text`, repairing broken syntax when possible.
#[allow(dead_code)]
pub fn parse_repaired(text: &str) -> Option<RepairedParse> {
    parse_repaired_checked(text).0
}

/// Parses `text` tolerantly and also reports the first syntax error in the
/// original coordinates when the original source was invalid.
pub fn parse_repaired_checked(text: &str) -> (Option<RepairedParse>, Option<Issue>) {
    parse_repaired_checked_mode(text, false)
}

pub fn parse_repaired_checked_broken(text: &str) -> (Option<RepairedParse>, Option<Issue>) {
    parse_repaired_checked_mode(text, true)
}

fn parse_repaired_checked_mode(
    text: &str,
    assume_broken: bool,
) -> (Option<RepairedParse>, Option<Issue>) {
    if !assume_broken && let Some(unit) = crate::compat::parse_compat(text) {
        return (
            Some(RepairedParse {
                unit,
                map: OffsetMap::new(text.len()),
                affected: Vec::new(),
            }),
            None,
        );
    }
    if !assume_broken && let Ok(unit) = java_lang::parse_str::<CompilationUnit>(text) {
        return (
            Some(RepairedParse {
                unit,
                map: OffsetMap::new(text.len()),
                affected: Vec::new(),
            }),
            None,
        );
    }
    let mut source = Sourced::new(text);
    apply_prepasses(&mut source, text);
    let prepass_edited = source.first_edit.is_some();
    let mut first_issue: Option<Issue> = None;

    let mut isolations = 0usize;
    let mut last_line_start: Option<usize> = None;
    let mut same_line_attempts = 0usize;
    for iteration in 0..MAX_REPAIRS {
        match java_lang::parse_str::<CompilationUnit>(&source.text) {
            Ok(unit) => {
                if first_issue.is_none() && prepass_edited {
                    first_issue = Some(source.prepass_issue.take().unwrap_or_else(|| {
                        let at = source.first_edit.unwrap_or(0).min(text.len());
                        let end = if at < text.len() {
                            let ch = text[at..].chars().next().unwrap();
                            at + ch.len_utf8()
                        } else {
                            at
                        };
                        Issue {
                            start: at,
                            end,
                            message: "syntax error: unexpected token".to_owned(),
                        }
                    }));
                }
                return (
                    Some(RepairedParse {
                        unit,
                        map: source.map,
                        affected: source.affected,
                    }),
                    first_issue,
                );
            }
            Err(error) => {
                if first_issue.is_none() {
                    first_issue = Some(mapped_error_issue(&error, &source, text));
                }
                if iteration + 1 >= MAX_REPAIRS {
                    break;
                }
                let errored_at = error.span().start().min(source.text.len());
                let tokens = lex(&source.text).tokens;
                let (line_start, _) = line_bounds(&source.text, errored_at);
                if last_line_start == Some(line_start) {
                    same_line_attempts += 1;
                } else {
                    last_line_start = Some(line_start);
                    same_line_attempts = 0;
                }
                let applied = if same_line_attempts >= 6 {
                    isolations += 1;
                    same_line_attempts = 0;
                    last_line_start = None;
                    isolate_error(&mut source, &tokens, errored_at)
                } else {
                    apply_error_repair(&mut source, &tokens, &error)
                };
                if !applied {
                    if repair_eof_tail(&mut source, &tokens, errored_at) {
                        continue;
                    }
                    if isolations >= MAX_ISOLATIONS {
                        break;
                    }
                    isolations += 1;
                    if !isolate_error(&mut source, &tokens, errored_at) {
                        break;
                    }
                }
            }
        }
    }
    (None, first_issue)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_repaired(name: &str, text: &str) -> (CompilationUnit, OffsetMap) {
        let RepairedParse {
            unit,
            map,
            affected,
            ..
        } = parse_repaired(text).unwrap_or_else(|| panic!("{name}: repair failed for {text:?}"));
        for &(start, end) in &affected {
            assert!(
                start <= end && end <= text.len(),
                "{name}: bad affected range"
            );
            assert!(
                text.is_char_boundary(start) && text.is_char_boundary(end),
                "{name}: not char boundary"
            );
        }
        for probe in 0..=text.len() {
            if !text.is_char_boundary(probe) {
                continue;
            }
            let mapped = map.to_original(probe);
            assert!(mapped <= text.len(), "{name}: mapped past end");
            assert!(
                text.is_char_boundary(mapped),
                "{name}: mapped not char boundary"
            );
        }
        (unit, map)
    }

    #[test]
    fn missing_method_brace_keeps_type_declaration() {
        let text = "package demo;
public class Broken {
    void first() { }
    foo();
}
";
        let (model, _) = crate::model::SemanticModel::parse_with_error(text);
        let model = model.expect("repaired");
        assert_eq!(model.package, "demo");
        assert!(
            model.types.iter().any(|ty| ty.name == "Broken"),
            "class declaration lost: {:?}",
            model.types.iter().map(|t| &t.name).collect::<Vec<_>>()
        );
    }

    #[test]
    fn valid_source_skips_repairs_and_reports_no_issue() {
        let text = "class A { void f(int from, int to) { int low = from + 1, high = to; double d = 1.; } }";
        let (parsed, issue) = parse_repaired_checked(text);
        assert!(issue.is_none());
        let parsed = parsed.unwrap();
        assert!(parsed.affected.is_empty());
        assert_eq!(parsed.map.to_original(text.len()), text.len());
    }

    #[test]
    fn repairs_incomplete_expressions_and_declarations() {
        let cases = [
            (
                "dot",
                "class A { void f(Owner owner) { owner.getLastName().\n } }",
            ),
            (
                "chain",
                "class A { void f(Owner owner) { owner.getPets().stream().\n } }",
            ),
            (
                "trim",
                "class A { void f(String lastName) { lastName.trim().to\n } }",
            ),
            (
                "var",
                "class A { void f(Owner owner) { var ps = owner.getPets();\n ps.\n } }",
            ),
            (
                "arg",
                "class A { void f(Owner owner) { foo(owner.getPets().\n } }",
            ),
            (
                "lambda",
                "class A { void f(java.util.List<String> list) { list.stream().map(x -> x.\n } }",
            ),
            (
                "lambda_body",
                "class A { void f(java.util.List<String> list) { list.stream().map(x -> \n } }",
            ),
            (
                "cond",
                "class A { void f(Owner owner) { if (owner.getPets().\n } }",
            ),
            (
                "return",
                "class A { String f(Owner owner) { return owner.getLastName().\n } }",
            ),
            (
                "concat",
                "class A { String f(Owner owner) { return \"x\" + owner.getLastName().\n } }",
            ),
            ("field", "class A { String x = owner.getLastName().\n }"),
            (
                "anon",
                "class A { void f(Owner owner) { Runnable r = new Runnable() { public void run() { owner.getLastName().\n } }; } }",
            ),
            (
                "nested",
                "class A { class B { void f(Owner owner) { owner.getLastName().\n } } }",
            ),
            (
                "unicode",
                "class A { void f(Owner ιδιοκτήτης) { ιδιοκτήτης.getLastName().\n } }",
            ),
            (
                "missing_semi",
                "class A { void f() { int x = 1\n int y = 2; } }",
            ),
            ("unclosed_paren", "class A { void f() { if (true {\n } }"),
            ("unclosed_brace", "class A { void f() { int x = 1; \n"),
            ("incomplete_new", "class A { void f() { new Foo(\n } }"),
            ("incomplete_new2", "class A { void f() { new \n } }"),
            ("diamond_new", "class A { void f() { new Foo<>()\n } }"),
            ("signature", "class A { void f() { foo(a, \n } }"),
            ("annotation", "class A { @Anno(\n void f() {} }"),
            ("annotation_param", "class A { void f(@Anno( String s) {} }"),
            (
                "method_ref",
                "class A { void f(List<String> l) { l.stream().map(String::\n } }",
            ),
            (
                "missing_brace_member",
                "class A { void f() { int x=1;\n void g() {} }",
            ),
            ("generic_call", "class A { void f() { foo.<String\n } }"),
            ("lexical", "class A { String s = \"abc\n }"),
            ("truncated_field", "class A { @Marker(\"x\")\n private"),
            (
                "truncated_generic_field",
                "import java.util.*;\nclass A { private Map<String, List<T",
            ),
            (
                "missing_type_brace",
                "class Point implements Comparable<Point> \n int compareTo(Point o) { return 0; }",
            ),
            (
                "unclosed_method_before_member",
                "final class SneakyThrows<T extends Throwable> {\n static Error sneakyThrow(Throwable t) {\n throw new SneakyThrows<Error>().throwIt(t);\n @SuppressWarnings(\"unchecked\")\n private Error throwIt(Throwable t) throws T {\n throw (T) t;\n }\n private SneakyThrows() {}\n}\n",
            ),
            (
                "multiple_dots_and_paren",
                "class A { void f(Owner owner) { owner.getLastName(). owner.getPets(). } }",
            ),
            (
                "multiple_missing_semi",
                "class A { int a = 1\n int b = 2\n int c() { int x = a\n return x + b\n } }",
            ),
            (
                "unclosed_lambda_arg",
                "class A { void f() { foo(x -> { int y = 1;\n , x); } }",
            ),
        ];
        for (name, text) in cases {
            assert_repaired(name, text);
            let (model, issue) = crate::model::SemanticModel::parse_with_error(text);
            assert!(issue.is_some(), "{name}: expected original syntax error");
            assert!(model.is_some(), "{name}: expected semantic model");
        }
    }

    fn assert_valid_range(
        text: &str,
        lines: &crate::text::LineIndex,
        name: &str,
        start: usize,
        end: usize,
    ) {
        assert!(start <= end, "{name}: inverted range {start}..{end}");
        assert!(
            end <= text.len(),
            "{name}: range past end {start}..{end} > {}",
            text.len()
        );
        assert!(
            text.is_char_boundary(start),
            "{name}: start not a char boundary {start}"
        );
        assert!(
            text.is_char_boundary(end),
            "{name}: end not a char boundary {end}"
        );
        let range = lines.range(text, start, end);
        assert!(
            (range.start.line, range.start.character) <= (range.end.line, range.end.character),
            "{name}: inverted UTF-16 range {range:?}"
        );
    }

    fn assert_model_ranges(text: &str, model: &crate::model::SemanticModel) {
        let lines = crate::text::LineIndex::new(text);
        for (index, issue) in model.issues.iter().enumerate() {
            assert_valid_range(
                text,
                &lines,
                &format!("issue{index}"),
                issue.start,
                issue.end,
            );
        }
        if let Some((start, end)) = model.package_span {
            assert_valid_range(text, &lines, "package", start, end);
        }
        for import in &model.import_decls {
            assert_valid_range(text, &lines, "import", import.span_start, import.span_end);
        }
        for local in &model.locals {
            assert_valid_range(text, &lines, "local", local.name_start, local.name_end);
            assert_valid_range(
                text,
                &lines,
                "local scope",
                local.scope_start,
                local.scope_end,
            );
        }
        for ty in &model.types {
            assert_valid_range(text, &lines, "type", ty.name_start, ty.name_end);
            assert_valid_range(text, &lines, "type span", ty.span_start, ty.span_end);
            for member in &ty.members {
                assert_valid_range(text, &lines, "member", member.name_start, member.name_end);
            }
        }
        for call in &model.calls {
            assert_valid_range(text, &lines, "call", call.name_start, call.name_end);
            assert_valid_range(
                text,
                &lines,
                "call parens",
                call.paren_start,
                call.paren_end,
            );
            for (start, end) in &call.args {
                assert_valid_range(text, &lines, "call arg", *start, *end);
            }
        }
        for site in &model.field_sites {
            assert_valid_range(text, &lines, "field", site.name_start, site.name_end);
        }
        for site in &model.type_refs {
            assert_valid_range(text, &lines, "type ref", site.start, site.end);
        }
        for site in &model.ident_sites {
            assert_valid_range(text, &lines, "ident", site.start, site.end);
        }
        for decl in &model.var_decls {
            assert_valid_range(text, &lines, "var", decl.name_start, decl.name_end);
            assert_valid_range(text, &lines, "var type", decl.type_start, decl.type_end);
            if let Some((start, end)) = decl.init_span {
                assert_valid_range(text, &lines, "var init", start, end);
            }
        }
        for signature in &model.signatures {
            assert_valid_range(
                text,
                &lines,
                "signature",
                signature.name_start,
                signature.name_end,
            );
            assert_valid_range(
                text,
                &lines,
                "signature params",
                signature.params_span.0,
                signature.params_span.1,
            );
            if let Some((start, end)) = signature.return_type_span {
                assert_valid_range(text, &lines, "signature return", start, end);
            }
            if let Some((start, end)) = signature.body_span {
                assert_valid_range(text, &lines, "signature body", start, end);
            }
        }
        for site in &model.throw_sites {
            assert_valid_range(text, &lines, "throw", site.start, site.end);
        }
        for issue in &model.flow_issues {
            assert_valid_range(text, &lines, "flow", issue.start, issue.end);
        }
    }

    #[test]
    fn repairs_keep_members_across_truncation_and_unclosed_blocks() {
        let truncated =
            "import java.util.*;\nclass A { @Marker(\"x\")\n private Map<String, List<T";
        let (model, issue) = crate::model::SemanticModel::parse_with_error(truncated);
        assert!(issue.is_some());
        assert!(model.is_some(), "truncated member must keep semantic model");

        let missing_brace =
            "class Point implements Comparable<Point> \n int compareTo(Point o) { return 0; }";
        let (model, issue) = crate::model::SemanticModel::parse_with_error(missing_brace);
        assert!(issue.is_some());
        let model = model.expect("missing type brace must keep semantic model");
        let point = model.find_type("Point").expect("Point type");
        assert!(
            point
                .members
                .iter()
                .any(|member| member.name == "compareTo"),
            "missing method after header: {:?}",
            point.members
        );

        let unclosed = "final class Sneaky<T extends Throwable> {\n static Error throwIt(Throwable t) {\n throw new Sneaky<Error>().run(t);\n @SuppressWarnings(\"unchecked\")\n private Error run(Throwable t) throws T {\n throw (T) t;\n }\n}\n";
        let (model, issue) = crate::model::SemanticModel::parse_with_error(unclosed);
        assert!(issue.is_some());
        let model = model.expect("unclosed method block must keep semantic model");
        let outer = model.find_type("Sneaky").expect("Sneaky type");
        assert!(
            outer.members.iter().any(|member| member.name == "run"),
            "member after unclosed method was lost: {:?}",
            outer.members
        );
    }

    #[test]
    fn repair_suppression_is_statement_scoped() {
        let text = "class A { void f(Owner owner) { String bad = 1; owner.getLastName(). } }";
        let (model, issue) = crate::model::SemanticModel::parse_with_error(text);
        assert!(issue.is_some());
        let model = model.expect("repaired model");
        assert!(!model.repaired_spans.is_empty());
        let bad = text.find("bad").unwrap();
        let broken = text.find("getLastName().").unwrap();
        assert!(
            !model.is_repaired_span(bad, bad + 3),
            "correct statement marked repaired: {:?}",
            model.repaired_spans
        );
        assert!(
            model.issues.iter().any(|issue| {
                issue.message.contains("incompatible types") && issue.start < broken
            }),
            "semantic diagnostic on the same line was suppressed: {:?}",
            model.issues
        );
        assert!(
            model.is_repaired_span(broken, broken + 1),
            "broken statement not marked repaired: {:?}",
            model.repaired_spans
        );
    }

    #[test]
    fn fuzz_token_deletion_and_truncation_is_bounded_and_safe() {
        let fixture = include_str!("../fixtures/demo/src/main/java/demo/Main.java");
        let files = [
            fixture,
            "package demo;\nimport java.util.*;\n@interface Marker { String value() default \"\"; }\npublic class Generics<T extends Comparable<T>> {\n    @Marker(\"x\")\n    private Map<String, List<T>> items = new HashMap<>();\n    String text = \"\"\"\n        line one\n        line two\n        \"\"\";\n    String run(List<String> names) {\n        return names.stream().map(x -> x.trim()).filter(s -> !s.isEmpty()).reduce(\"\", String::concat);\n    }\n}\n",
            "package demo;\nrecord Point(int x, int y) implements Comparable<Point> {\n    public int compareTo(Point other) { return Integer.compare(x, other.x); }\n}\nenum Mode { A { void run() { int x = 1; } }, B; void run() {} }\ninterface Api { default void call() { try { throw new RuntimeException(); } catch (RuntimeException e) { } } }\n",
            "class Unicode {\n    String μήνυμα = \"γειά\";\n    char σύμβολο = 'ψ';\n    void run(int[] αριθμοί) {\n        for (int i = 0; i < αριθμοί.length; i++) {\n            if (i % 2 == 0) { μήνυμα += αριθμοί[i]; } else { μήνυμα = \"\"; }\n        }\n    }\n}\n",
        ];
        let mut mutations = 0usize;
        let overall = std::time::Instant::now();
        let _ = crate::builtins::builtins();
        for (file_index, source) in files.iter().enumerate() {
            let tokens = lex(source).tokens;
            let mut variants: Vec<(String, String)> = Vec::new();
            for (token_index, token) in tokens.iter().enumerate() {
                let mut deleted = String::with_capacity(source.len());
                deleted.push_str(&source[..token.start]);
                deleted.push_str(&source[token.end..]);
                variants.push((format!("f{file_index} delete token {token_index}"), deleted));
                let mut truncated = source[..token.end].to_owned();
                variants.push((
                    format!("f{file_index} truncate at token {token_index}"),
                    std::mem::take(&mut truncated),
                ));
            }
            for (name, mutated) in variants {
                let started = std::time::Instant::now();
                let (model, issue) = crate::model::with_builtin_fallback(|| {
                    crate::model::SemanticModel::parse_with_error(&mutated)
                });
                let elapsed = started.elapsed();
                assert!(
                    elapsed < std::time::Duration::from_secs(2),
                    "{name}: repair took {elapsed:?}"
                );
                let lines = crate::text::LineIndex::new(&mutated);
                if let Some(ref issue) = issue {
                    assert_valid_range(&mutated, &lines, &name, issue.start, issue.end);
                }
                let model =
                    model.unwrap_or_else(|| panic!("{name}: no semantic model for {:?}", mutated));
                assert_model_ranges(&mutated, &model);
                // The lightweight workspace index must also survive and keep
                // valid ranges for document symbols.
                let index = crate::java::parse(&mutated);
                for issue in &index.issues {
                    assert_valid_range(&mutated, &lines, &name, issue.start, issue.end);
                }
                for symbol in &index.symbols {
                    assert_valid_range(&mutated, &lines, &name, symbol.start, symbol.end);
                    assert_valid_range(&mutated, &lines, &name, symbol.name_start, symbol.name_end);
                }
                mutations += 1;
            }
        }
        assert!(
            mutations > 200,
            "expected many deterministic mutations, got {mutations}"
        );
        assert!(
            overall.elapsed() < std::time::Duration::from_secs(60),
            "fuzz suite took {:?} for {mutations} mutations",
            overall.elapsed()
        );
    }
}
