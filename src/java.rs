//! A small Java lexer, declaration index and syntax checker. It is deliberately
//! lightweight: only identifiers and structural tokens are kept, with no AST.

use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokKind {
    Ident,
    LBrace,
    RBrace,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Semicolon,
    Comma,
    Dot,
    At,
    Equals,
    Star,
    Lt,
    Gt,
    Colon,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token {
    pub kind: TokKind,
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Issue {
    pub start: usize,
    pub end: usize,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SymbolKind {
    Class,
    Interface,
    Enum,
    Record,
    Method,
    Constructor,
    Field,
    Local,
}

impl SymbolKind {
    pub fn lsp(self) -> u32 {
        match self {
            Self::Class | Self::Record => 5,
            Self::Method => 6,
            Self::Field | Self::Local => 8,
            Self::Constructor => 9,
            Self::Enum => 10,
            Self::Interface => 11,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Class => "class",
            Self::Interface => "interface",
            Self::Enum => "enum",
            Self::Record => "record",
            Self::Method => "method",
            Self::Constructor => "constructor",
            Self::Field => "field",
            Self::Local => "local variable",
        }
    }

    pub fn is_type(self) -> bool {
        matches!(
            self,
            Self::Class | Self::Interface | Self::Enum | Self::Record
        )
    }
}

#[derive(Clone, Debug)]
pub struct Symbol {
    pub name: String,
    pub kind: SymbolKind,
    pub detail: String,
    /// Full declaration range in bytes.
    pub start: usize,
    pub end: usize,
    /// Name token range in bytes.
    pub name_start: usize,
    pub name_end: usize,
    /// Index of the enclosing type symbol, when any.
    pub parent: Option<usize>,
    /// Simple names from extends/implements/permits clauses.
    pub supertypes: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct JavaIndex {
    pub package: String,
    pub imports: Vec<String>,
    pub symbols: Vec<Symbol>,
    pub tokens: Vec<Token>,
    pub issues: Vec<Issue>,
}

pub fn is_ident_start(ch: char) -> bool {
    ch == '_' || ch == '$' || ch.is_alphabetic() || is_currency_symbol(ch)
}

pub fn is_ident_continue(ch: char) -> bool {
    ch == '_'
        || ch == '$'
        || ch.is_alphanumeric()
        || is_combining_mark(ch)
        || is_currency_symbol(ch)
}

fn is_combining_mark(ch: char) -> bool {
    matches!(
        ch as u32,
        0x0300..=0x036F
            | 0x0483..=0x0489
            | 0x0591..=0x05BD
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0900..=0x0903
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0xFE20..=0xFE2F
            | 0xFE00..=0xFE0F
            | 0xE0100..=0xE01EF
    )
}

fn is_currency_symbol(ch: char) -> bool {
    matches!(
        ch as u32,
        0x0024 | 0x00A2..=0x00A5 | 0x058F | 0x060B | 0x09F2..=0x09F3 | 0x09FB
            | 0x0AF1 | 0x0BF9 | 0x0E3F | 0x17DB | 0x20A0..=0x20C0 | 0xA838
            | 0xFDFC | 0xFE69 | 0xFF04 | 0xFFE0..=0xFFE1 | 0xFFE5..=0xFFE6
    )
}

fn is_modifier_word(word: &str) -> bool {
    matches!(
        word,
        "public"
            | "protected"
            | "private"
            | "static"
            | "abstract"
            | "final"
            | "strictfp"
            | "sealed"
            | "non"
            | "default"
            | "native"
            | "synchronized"
            | "transient"
            | "volatile"
    )
}

fn is_type_declaration_word(word: &str) -> bool {
    matches!(word, "class" | "interface" | "enum" | "record")
}

/// Tokenizes Java source. Lexical problems are reported in the returned issue list.
pub fn tokenize_with_errors(text: &str) -> (Vec<Token>, Vec<Issue>) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut tokens = Vec::with_capacity(len / 8);
    let mut issues = Vec::new();
    let mut i = 0;
    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            let start = i;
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
                issues.push(Issue {
                    start,
                    end: len,
                    message: "unterminated block comment".to_owned(),
                });
                i = len;
            }
            continue;
        }
        if b == b'"' {
            let start = i;
            if i + 2 < len && bytes[i + 1] == b'"' && bytes[i + 2] == b'"' {
                // Text block: runs to the next unescaped triple quote.
                i += 3;
                let mut closed = false;
                while i < len {
                    if bytes[i] == b'\\' {
                        i = (i + 2).min(len);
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
                    i += 1;
                }
                if !closed {
                    issues.push(Issue {
                        start,
                        end: len,
                        message: "unterminated text block".to_owned(),
                    });
                }
            } else {
                i += 1;
                let mut closed = false;
                while i < len {
                    let c = bytes[i];
                    if c == b'\\' {
                        i = (i + 2).min(len);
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
                    i += 1;
                }
                if !closed {
                    issues.push(Issue {
                        start,
                        end: i,
                        message: "unterminated string literal".to_owned(),
                    });
                } else {
                    validate_escapes(text, start + 1, i - 1, &mut issues);
                }
            }
            continue;
        }
        if b == b'\'' {
            let start = i;
            i += 1;
            let mut closed = false;
            while i < len {
                let c = bytes[i];
                if c == b'\\' {
                    i = (i + 2).min(len);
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
                i += 1;
            }
            if !closed {
                issues.push(Issue {
                    start,
                    end: i,
                    message: "unterminated character literal".to_owned(),
                });
            } else {
                let content_start = start + 1;
                let content_end = i.saturating_sub(1);
                if content_start >= content_end {
                    issues.push(Issue {
                        start,
                        end: i,
                        message: "empty character literal".to_owned(),
                    });
                } else {
                    validate_escapes(text, content_start, content_end, &mut issues);
                    let content = &text[content_start..content_end];
                    let decoded_len = if content.starts_with('\\') {
                        if content.starts_with("\\u")
                            || (content.len() > 2 && content.as_bytes()[1].is_ascii_digit())
                        {
                            1
                        } else {
                            content.chars().count().saturating_sub(1)
                        }
                    } else {
                        content.chars().count()
                    };
                    if decoded_len > 1 {
                        issues.push(Issue {
                            start,
                            end: i,
                            message: "unclosed character literal".to_owned(),
                        });
                    }
                }
            }
            continue;
        }
        if b.is_ascii_digit() {
            let mut j = i;
            while j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            // Include a fractional part and exponent of a floating literal in
            // the same token so the digits after '.' are not lexed as a
            // separate oversized integer token.
            if j < len
                && bytes[j] == b'.'
                && j + 1 < len
                && (bytes[j + 1].is_ascii_digit()
                    || matches!(bytes[j + 1], b'e' | b'E' | b'f' | b'F' | b'd' | b'D'))
            {
                j += 1;
                while j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                    j += 1;
                }
                if j < len && matches!(bytes[j], b'+' | b'-') {
                    j += 1;
                    while j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                        j += 1;
                    }
                }
            }
            let token = &text[i..j];
            let lower = token.to_ascii_lowercase();
            let previous = if i > 0 { bytes[i - 1] } else { 0 };
            let previous2 = if i > 1 { bytes[i - 2] } else { 0 };
            let in_number_tail = previous == b'.'
                || matches!(previous, b'e' | b'E' | b'p' | b'P')
                || (matches!(previous, b'+' | b'-')
                    && matches!(previous2, b'e' | b'E' | b'p' | b'P'));
            let is_float = in_number_tail
                || lower.contains('.')
                || (lower.starts_with("0x") && lower.contains('p'))
                || (!lower.starts_with("0x")
                    && (lower.contains('e') || lower.ends_with('f') || lower.ends_with('d')));
            if !is_float {
                let digits = token.trim_end_matches(['l', 'L']).replace('_', "");
                let (radix, body) = if let Some(rest) = digits
                    .strip_prefix("0x")
                    .or_else(|| digits.strip_prefix("0X"))
                {
                    (16, rest)
                } else if let Some(rest) = digits
                    .strip_prefix("0b")
                    .or_else(|| digits.strip_prefix("0B"))
                {
                    (2, rest)
                } else if digits.len() > 1 && digits.starts_with('0') {
                    (8, &digits[1..])
                } else {
                    (10, digits.as_str())
                };
                if let Ok(value) = u128::from_str_radix(body, radix)
                    && value > u64::MAX as u128
                {
                    issues.push(Issue {
                        start: i,
                        end: j,
                        message: "integer number too large".to_owned(),
                    });
                }
            }
            i = j.max(i + 1);
            continue;
        }
        let ch = text[i..].chars().next().unwrap();
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        if is_ident_start(ch) {
            let start = i;
            i += ch.len_utf8();
            while i < len {
                let next = text[i..].chars().next().unwrap();
                if is_ident_continue(next) {
                    i += next.len_utf8();
                } else {
                    break;
                }
            }
            tokens.push(Token {
                kind: TokKind::Ident,
                start,
                end: i,
            });
            continue;
        }
        let kind = match b {
            b'{' => Some(TokKind::LBrace),
            b'}' => Some(TokKind::RBrace),
            b'(' => Some(TokKind::LParen),
            b')' => Some(TokKind::RParen),
            b'[' => Some(TokKind::LBracket),
            b']' => Some(TokKind::RBracket),
            b';' => Some(TokKind::Semicolon),
            b',' => Some(TokKind::Comma),
            b'.' => Some(TokKind::Dot),
            b'@' => Some(TokKind::At),
            b'=' => Some(TokKind::Equals),
            b'*' => Some(TokKind::Star),
            b'<' => Some(TokKind::Lt),
            b'>' => Some(TokKind::Gt),
            b':' => Some(TokKind::Colon),
            _ => None,
        };
        if let Some(kind) = kind {
            tokens.push(Token {
                kind,
                start: i,
                end: i + 1,
            });
        }
        i += ch.len_utf8();
    }
    (tokens, issues)
}

fn validate_escapes(text: &str, start: usize, end: usize, issues: &mut Vec<Issue>) {
    let bytes = text.as_bytes();
    let mut i = start;
    while i < end {
        if bytes[i] != b'\\' {
            i += 1;
            continue;
        }
        let escape_start = i;
        i += 1;
        if i >= end {
            return;
        }
        let next = bytes[i];
        match next {
            b'b' | b't' | b'n' | b'f' | b'r' | b's' | b'"' | b'\'' | b'\\' => i += 1,
            b'u' => {
                i += 1;
                let mut count = 0;
                while i < end && bytes[i] == b'u' {
                    i += 1;
                }
                while i < end && count < 4 && (bytes[i] as char).is_ascii_hexdigit() {
                    i += 1;
                    count += 1;
                }
                if count != 4 {
                    let issue_end = text
                        .get(i..end)
                        .and_then(|rest| rest.chars().next())
                        .map_or((i + 1).min(end), |ch| (i + ch.len_utf8()).min(end));
                    issues.push(Issue {
                        start: escape_start,
                        end: issue_end,
                        message: "illegal unicode escape".to_owned(),
                    });
                }
            }
            b'0'..=b'7' => {
                let mut count = 0;
                while i < end && count < 3 && (b'0'..=b'7').contains(&bytes[i]) {
                    // First digit of a three digit octal escape must be 0-3.
                    if count == 0 && bytes[i] > b'3' {
                        break;
                    }
                    i += 1;
                    count += 1;
                }
            }
            _ => {
                let escaped_len = text
                    .get(i..end)
                    .and_then(|rest| rest.chars().next())
                    .map_or(1, char::len_utf8);
                issues.push(Issue {
                    start: escape_start,
                    end: (i + escaped_len).min(end),
                    message: "illegal escape character".to_owned(),
                });
                i += escaped_len;
            }
        }
    }
}

pub fn tokenize(text: &str) -> Vec<Token> {
    tokenize_with_errors(text).0
}

pub fn token_text<'a>(text: &'a str, token: &Token) -> &'a str {
    &text[token.start..token.end]
}

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_keyword(name: &str) -> bool {
    matches!(
        name,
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
            | "record"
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
            | "var"
            | "yield"
            | "permits"
            | "sealed"
            | "non-sealed"
    )
}

fn matching(tokens: &[Token], open: usize, left: TokKind, right: TokKind) -> Option<usize> {
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate().skip(open) {
        if token.kind == left {
            depth += 1;
        } else if token.kind == right {
            if depth == 0 {
                return None;
            }
            depth -= 1;
            if depth == 0 {
                return Some(index);
            }
        }
    }
    None
}

fn delimiter_char(kind: TokKind) -> char {
    match kind {
        TokKind::LBrace => '{',
        TokKind::RBrace => '}',
        TokKind::LParen => '(',
        TokKind::RParen => ')',
        TokKind::LBracket => '[',
        TokKind::RBracket => ']',
        _ => '?',
    }
}

fn check_delimiters(tokens: &[Token], issues: &mut Vec<Issue>) {
    let mut stack: Vec<(TokKind, usize)> = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        let expected = match token.kind {
            TokKind::LBrace | TokKind::LParen | TokKind::LBracket => {
                stack.push((token.kind, index));
                continue;
            }
            TokKind::RBrace => TokKind::LBrace,
            TokKind::RParen => TokKind::LParen,
            TokKind::RBracket => TokKind::LBracket,
            _ => continue,
        };
        match stack.last().copied() {
            Some((open, _)) if open == expected => {
                stack.pop();
            }
            Some((open, _)) => {
                issues.push(Issue {
                    start: token.start,
                    end: token.end,
                    message: format!(
                        "mismatched '{}', expected closing for '{}'",
                        delimiter_char(token.kind),
                        delimiter_char(open)
                    ),
                });
                stack.pop();
            }
            None => issues.push(Issue {
                start: token.start,
                end: token.end,
                message: format!("unexpected '{}'", delimiter_char(token.kind)),
            }),
        }
    }
    for (kind, index) in stack {
        issues.push(Issue {
            start: tokens[index].start,
            end: tokens[index].end,
            message: format!("unclosed '{}'", delimiter_char(kind)),
        });
    }
}

/// Skips an annotation application at `at` (`@Name`, `@pkg.Name(...)`).
/// Returns `None` for `@interface` declarations and malformed annotations.
fn skip_annotation(tokens: &[Token], text: &str, at: usize) -> Option<usize> {
    if tokens.get(at)?.kind != TokKind::At {
        return None;
    }
    let mut j = at + 1;
    if tokens.get(j)?.kind != TokKind::Ident {
        return None;
    }
    if token_text(text, &tokens[j]) == "interface" {
        return None;
    }
    j += 1;
    while tokens.get(j).is_some_and(|t| t.kind == TokKind::Dot)
        && tokens.get(j + 1).is_some_and(|t| t.kind == TokKind::Ident)
    {
        j += 2;
    }
    if tokens.get(j).is_some_and(|t| t.kind == TokKind::LParen) {
        let close = matching(tokens, j, TokKind::LParen, TokKind::RParen)?;
        j = close + 1;
    }
    Some(j)
}

/// If tokens ending right before `end_excl` form an annotation application,
/// returns the token index of its `@`.
fn annotation_start_before(tokens: &[Token], end_excl: usize) -> Option<usize> {
    if end_excl == 0 || end_excl > tokens.len() {
        return None;
    }
    let mut name_end = end_excl;
    if tokens[name_end - 1].kind == TokKind::RParen {
        let mut depth = 0i32;
        let mut found = None;
        let mut k = name_end;
        while k > 0 {
            k -= 1;
            match tokens[k].kind {
                TokKind::RParen => depth += 1,
                TokKind::LParen => {
                    depth -= 1;
                    if depth == 0 {
                        found = Some(k);
                        break;
                    }
                }
                TokKind::Semicolon => return None,
                _ => {}
            }
        }
        name_end = found?;
        if name_end == 0 {
            return None;
        }
    }
    if tokens[name_end - 1].kind != TokKind::Ident {
        return None;
    }
    let mut k = name_end;
    loop {
        if k == 0 || tokens[k - 1].kind != TokKind::Ident {
            return None;
        }
        k -= 1;
        if k >= 2 && tokens[k - 1].kind == TokKind::Dot && tokens[k - 2].kind == TokKind::Ident {
            k -= 1;
            continue;
        }
        break;
    }
    if k > 0 && tokens[k - 1].kind == TokKind::At {
        Some(k - 1)
    } else {
        None
    }
}

fn decl_start(tokens: &[Token], text: &str, keyword: usize) -> usize {
    let mut idx = keyword;
    loop {
        if idx == 0 {
            break;
        }
        match tokens[idx - 1].kind {
            TokKind::Ident => {
                let word = token_text(text, &tokens[idx - 1]);
                if is_modifier_word(word) {
                    idx -= 1;
                    continue;
                }
                if let Some(at) = annotation_start_before(tokens, idx) {
                    idx = at;
                    continue;
                }
                break;
            }
            TokKind::RParen => {
                if let Some(at) = annotation_start_before(tokens, idx) {
                    idx = at;
                    continue;
                }
                break;
            }
            _ => break,
        }
    }
    idx
}

fn leading_annotations_end(tokens: &[Token], text: &str, start: usize, end: usize) -> usize {
    let mut i = start;
    while i < end && tokens[i].kind == TokKind::At {
        match skip_annotation(tokens, text, i) {
            Some(next) if next <= end => i = next,
            _ => break,
        }
    }
    i
}

struct TypeSpan {
    symbol: usize,
    name_idx: usize,
    open: usize,
    close: usize,
}

pub fn parse(text: &str) -> JavaIndex {
    let (tokens, mut issues) = tokenize_with_errors(text);
    check_delimiters(&tokens, &mut issues);
    let n = tokens.len();
    let mut index = JavaIndex {
        tokens,
        issues,
        ..JavaIndex::default()
    };

    // Package and import declarations, before the first type body.
    let mut i = 0;
    while i < n {
        let token = index.tokens[i];
        if token.kind == TokKind::LBrace {
            break;
        }
        if token.kind == TokKind::At {
            if let Some(next) = skip_annotation(&index.tokens, text, i) {
                i = next;
                continue;
            }
            if index
                .tokens
                .get(i + 1)
                .is_some_and(|t| t.kind == TokKind::Ident && token_text(text, t) == "interface")
            {
                break;
            }
            i += 1;
            continue;
        }
        if token.kind == TokKind::Ident {
            let word = token_text(text, &token);
            if word == "package" || word == "import" {
                let is_package = word == "package";
                let is_static = !is_package
                    && index.tokens.get(i + 1).is_some_and(|t| {
                        t.kind == TokKind::Ident && token_text(text, t) == "static"
                    });
                let is_module = !is_package
                    && !is_static
                    && index.tokens.get(i + 1).is_some_and(|t| {
                        t.kind == TokKind::Ident && token_text(text, t) == "module"
                    });
                let mut j = i + 1 + usize::from(is_static || is_module);
                let mut name = String::new();
                let mut expect_ident = true;
                let mut valid = true;
                while j < n && index.tokens[j].kind != TokKind::Semicolon {
                    let t = index.tokens[j];
                    match t.kind {
                        TokKind::Ident if expect_ident => {
                            name.push_str(token_text(text, &t));
                            expect_ident = false;
                            j += 1;
                        }
                        TokKind::Dot if !expect_ident => {
                            name.push('.');
                            expect_ident = true;
                            j += 1;
                        }
                        TokKind::Star if !is_package && name.ends_with('.') => {
                            name.push('*');
                            expect_ident = false;
                            j += 1;
                            if j < n && index.tokens[j].kind != TokKind::Semicolon {
                                valid = false;
                                break;
                            }
                        }
                        _ => {
                            valid = false;
                            break;
                        }
                    }
                }
                let semicolon = j < n && index.tokens[j].kind == TokKind::Semicolon;
                if valid && !name.is_empty() && !expect_ident && semicolon {
                    if is_package {
                        index.package = name;
                    } else {
                        index.imports.push(name);
                    }
                    i = j + 1;
                    continue;
                }
                let end = if j < n {
                    index.tokens[j].start.max(token.end)
                } else {
                    text.len()
                };
                index.issues.push(Issue {
                    start: token.start,
                    end,
                    message: if is_package {
                        "malformed or unterminated package declaration".to_owned()
                    } else {
                        "malformed or unterminated import declaration".to_owned()
                    },
                });
                i = if semicolon { j + 1 } else { j.max(i + 1) };
                continue;
            }
            if is_type_declaration_word(word) {
                break;
            }
        }
        i += 1;
    }

    // Type declarations at any nesting level.
    let mut types: Vec<TypeSpan> = Vec::new();
    let mut i = 0;
    while i < n {
        let token = index.tokens[i];
        let decl = if token.kind == TokKind::At
            && index
                .tokens
                .get(i + 1)
                .is_some_and(|t| t.kind == TokKind::Ident && token_text(text, t) == "interface")
        {
            Some((i, i + 2, SymbolKind::Interface, "@interface"))
        } else if token.kind == TokKind::Ident
            && !(i > 0 && index.tokens[i - 1].kind == TokKind::Dot)
        {
            let word = token_text(text, &token);
            match word {
                "class" => Some((i, i + 1, SymbolKind::Class, "class")),
                "interface" if !(i > 0 && index.tokens[i - 1].kind == TokKind::At) => {
                    Some((i, i + 1, SymbolKind::Interface, "interface"))
                }
                "enum" => Some((i, i + 1, SymbolKind::Enum, "enum")),
                "record" => {
                    let name_ok = index.tokens.get(i + 1).is_some_and(|t| {
                        t.kind == TokKind::Ident && !is_keyword(token_text(text, t))
                    });
                    let follows = index.tokens.get(i + 2).map(|t| t.kind);
                    if name_ok && matches!(follows, Some(TokKind::LParen) | Some(TokKind::Lt)) {
                        Some((i, i + 1, SymbolKind::Record, "record"))
                    } else {
                        None
                    }
                }
                _ => None,
            }
        } else {
            None
        };
        let Some((start_tok, name_idx, kind, keyword_label)) = decl else {
            i += 1;
            continue;
        };
        let name_tok = index.tokens.get(name_idx).copied();
        let valid_name = name_tok.is_some_and(|t| {
            t.kind == TokKind::Ident
                && !is_keyword(token_text(text, &t))
                && !is_modifier_word(token_text(text, &t))
        });
        if !valid_name {
            let end = name_tok
                .map(|t| t.end.max(index.tokens[start_tok].end))
                .unwrap_or(index.tokens[start_tok].end);
            index.issues.push(Issue {
                start: index.tokens[start_tok].start,
                end,
                message: format!("expected type name after '{keyword_label}'"),
            });
            i += 1;
            continue;
        }
        let name_tok = name_tok.unwrap();
        let name = token_text(text, &name_tok).to_owned();
        // Find the opening brace before the next declaration terminator.
        let mut j = name_idx + 1;
        let mut open = None;
        while j < n {
            match index.tokens[j].kind {
                TokKind::LBrace => {
                    open = Some(j);
                    break;
                }
                TokKind::Semicolon | TokKind::RBrace => break,
                _ => {}
            }
            j += 1;
        }
        let Some(open) = open else {
            let (end, next) = if j < n && index.tokens[j].kind == TokKind::Semicolon {
                (index.tokens[j].end, j + 1)
            } else if j < n {
                (index.tokens[j].start.max(name_tok.end), j)
            } else {
                (name_tok.end, n)
            };
            index.issues.push(Issue {
                start: index.tokens[start_tok].start,
                end,
                message: format!("expected '{{' to start {keyword_label} body"),
            });
            i = next.max(i + 1);
            continue;
        };
        let close = matching(&index.tokens, open, TokKind::LBrace, TokKind::RBrace).unwrap_or(n);
        let end = index.tokens.get(close).map_or(text.len(), |t| t.end);
        let decl_index = decl_start(&index.tokens, text, start_tok);
        let detail_from = leading_annotations_end(&index.tokens, text, decl_index, start_tok);
        let detail = collapse(&text[index.tokens[detail_from].start..index.tokens[open].start]);
        let supertypes = parse_supertypes(&index.tokens, text, name_idx + 1..open);
        let symbol_index = index.symbols.len();
        index.symbols.push(Symbol {
            name,
            kind,
            detail,
            start: index.tokens[decl_index].start,
            end,
            name_start: name_tok.start,
            name_end: name_tok.end,
            parent: None,
            supertypes,
        });
        types.push(TypeSpan {
            symbol: symbol_index,
            name_idx,
            open,
            close,
        });
        i = open + 1;
    }

    // Parent containment for nested types.
    for t in &types {
        let own = &index.symbols[t.symbol];
        let mut best: Option<(usize, usize)> = None;
        for other in &types {
            if other.symbol == t.symbol {
                continue;
            }
            let candidate = &index.symbols[other.symbol];
            if candidate.start <= own.start
                && candidate.end >= own.end
                && (candidate.start < own.start || candidate.end > own.end)
            {
                let width = candidate.end - candidate.start;
                if best.is_none_or(|(_, best_width)| width < best_width) {
                    best = Some((other.symbol, width));
                }
            }
        }
        if let Some((parent, _)) = best {
            index.symbols[t.symbol].parent = Some(parent);
        }
    }

    // Record components are exposed as fields.
    for t in &types {
        if index.symbols[t.symbol].kind != SymbolKind::Record {
            continue;
        }
        let mut k = t.name_idx + 1;
        if index
            .tokens
            .get(k)
            .is_some_and(|tok| tok.kind == TokKind::Lt)
        {
            if let Some(close_angle) = matching(&index.tokens, k, TokKind::Lt, TokKind::Gt) {
                k = close_angle + 1;
            } else {
                continue;
            }
        }
        if !index
            .tokens
            .get(k)
            .is_some_and(|tok| tok.kind == TokKind::LParen)
        {
            continue;
        }
        let Some(paren_close) = matching(&index.tokens, k, TokKind::LParen, TokKind::RParen) else {
            continue;
        };
        let mut j = k + 1;
        let mut comp_start = j;
        let mut depth = 0i32;
        while j <= paren_close {
            let boundary = j == paren_close
                || (depth == 0
                    && index
                        .tokens
                        .get(j)
                        .is_some_and(|tok| tok.kind == TokKind::Comma));
            if boundary {
                if j > comp_start
                    && let Some(name_tok) = index.tokens[comp_start..j]
                        .iter()
                        .rev()
                        .find(|tok| {
                            tok.kind == TokKind::Ident
                                && !is_keyword(token_text(text, tok))
                                && !is_modifier_word(token_text(text, tok))
                        })
                        .copied()
                {
                    let component_name = token_text(text, &name_tok).to_owned();
                    index.symbols.push(Symbol {
                        name: component_name,
                        kind: SymbolKind::Field,
                        detail: collapse(&text[index.tokens[comp_start].start..name_tok.end]),
                        start: index.tokens[comp_start].start,
                        end: index.tokens[j - 1].end,
                        name_start: name_tok.start,
                        name_end: name_tok.end,
                        parent: Some(t.symbol),
                        supertypes: Vec::new(),
                    });
                }
                j += 1;
                comp_start = j;
                continue;
            }
            match index.tokens[j].kind {
                TokKind::LParen | TokKind::LBrace | TokKind::LBracket | TokKind::Lt => depth += 1,
                TokKind::RParen | TokKind::RBrace | TokKind::RBracket | TokKind::Gt => {
                    depth = (depth - 1).max(0)
                }
                _ => {}
            }
            j += 1;
        }
    }

    // Members of each type body at the top level.
    for type_span in &types {
        let type_symbol = type_span.symbol;
        let type_name = index.symbols[type_symbol].name.clone();
        let type_kind = index.symbols[type_symbol].kind;
        let type_end = index.symbols[type_symbol].end;
        let close = type_span.close;
        let mut start_tok = type_span.open + 1;
        if type_kind == SymbolKind::Enum {
            start_tok =
                parse_enum_constants(&mut index, text, type_span.open + 1, close, type_symbol);
        }
        let mut i = start_tok;
        while i < close {
            let token = index.tokens[i];
            if token.kind == TokKind::At {
                if let Some(next) = skip_annotation(&index.tokens, text, i) {
                    i = next.min(close);
                    continue;
                }
                i += 1;
                continue;
            }
            if token.kind == TokKind::LBrace {
                let seg_from = leading_annotations_end(&index.tokens, text, start_tok, i);
                let in_initializer = segment_has_initializer(&index.tokens[seg_from..i]);
                let Some(block_close) =
                    matching(&index.tokens, i, TokKind::LBrace, TokKind::RBrace)
                else {
                    start_tok = close;
                    break;
                };
                let tail_method = tail_method_before_brace(
                    &index.tokens,
                    text,
                    seg_from..i,
                    &type_name,
                    start_tok,
                );
                if in_initializer && tail_method.is_none() {
                    i = block_close + 1;
                    continue;
                }
                let method = tail_method.or_else(|| {
                    method_name(&index.tokens, seg_from..i, text, &type_name).map(
                        |(name_idx, constructor)| (name_idx, constructor, start_tok.min(name_idx)),
                    )
                });
                if let Some((name_idx, constructor, decl_start)) = method {
                    let detail_from = leading_annotations_end(&index.tokens, text, decl_start, i);
                    let detail =
                        collapse(&text[index.tokens[detail_from].start..index.tokens[i].start]);
                    let name_tok = index.tokens[name_idx];
                    index.symbols.push(Symbol {
                        name: token_text(text, &name_tok).to_owned(),
                        kind: if constructor {
                            SymbolKind::Constructor
                        } else {
                            SymbolKind::Method
                        },
                        detail,
                        start: index.tokens[decl_start].start,
                        end: index.tokens[block_close].end,
                        name_start: name_tok.start,
                        name_end: name_tok.end,
                        parent: Some(type_symbol),
                        supertypes: Vec::new(),
                    });
                }
                i = block_close + 1;
                start_tok = i;
                continue;
            }
            if token.kind == TokKind::Semicolon {
                let seg_from = leading_annotations_end(&index.tokens, text, start_tok, i);
                if seg_from < i {
                    let detail =
                        collapse(&text[index.tokens[seg_from].start..index.tokens[i].start]);
                    if let Some((name_idx, constructor)) =
                        method_name(&index.tokens, seg_from..i, text, &type_name)
                    {
                        let name_tok = index.tokens[name_idx];
                        index.symbols.push(Symbol {
                            name: token_text(text, &name_tok).to_owned(),
                            kind: if constructor {
                                SymbolKind::Constructor
                            } else {
                                SymbolKind::Method
                            },
                            detail,
                            start: index.tokens[start_tok].start,
                            end: token.end,
                            name_start: name_tok.start,
                            name_end: name_tok.end,
                            parent: Some(type_symbol),
                            supertypes: Vec::new(),
                        });
                    } else {
                        parse_fields(
                            &index.tokens,
                            text,
                            seg_from..i,
                            &detail,
                            &mut index.symbols,
                            type_symbol,
                            (index.tokens[start_tok].start, token.end),
                        );
                    }
                }
                i += 1;
                start_tok = i;
                continue;
            }
            // Jump past nested type bodies; they are indexed separately.
            if token.kind == TokKind::Ident
                && !(i > 0 && index.tokens[i - 1].kind == TokKind::Dot)
                && is_type_declaration_word(token_text(text, &token))
                && let Some(nested) = types.iter().find(|t| {
                    t.symbol != type_symbol
                        && index.symbols[t.symbol].parent == Some(type_symbol)
                        && index.tokens[t.open].start >= token.start
                        && index.tokens.get(t.close).map_or(text.len(), |tok| tok.end) <= type_end
                })
            {
                i = nested.close + 1;
                start_tok = i;
                continue;
            }
            i += 1;
        }
        if start_tok < close {
            let end = index
                .tokens
                .get(close.wrapping_sub(1))
                .map_or(text.len(), |t| t.end.max(index.tokens[start_tok].start));
            index.issues.push(Issue {
                start: index.tokens[start_tok].start,
                end,
                message: "expected ';' or '{' to end declaration".to_owned(),
            });
        }
    }

    check_duplicate_declarations(&mut index);
    index.issues.sort_by_key(|issue| (issue.start, issue.end));
    index
}

fn check_duplicate_declarations(index: &mut JavaIndex) {
    let mut seen_types: HashSet<(Option<usize>, String)> = HashSet::new();
    let mut seen_fields: HashSet<(Option<usize>, String)> = HashSet::new();
    let mut issues = Vec::new();
    let inside_method = |symbol: &Symbol| {
        index.symbols.iter().any(|other| {
            matches!(other.kind, SymbolKind::Method | SymbolKind::Constructor)
                && other.start <= symbol.start
                && symbol.end <= other.end
        })
    };
    for symbol in &index.symbols {
        if inside_method(symbol) {
            continue;
        }
        if symbol.kind.is_type() {
            let key = (symbol.parent, symbol.name.clone());
            if !seen_types.insert(key) {
                issues.push(Issue {
                    start: symbol.name_start,
                    end: symbol.name_end,
                    message: format!("duplicate type '{}'", symbol.name),
                });
            }
        } else if symbol.kind == SymbolKind::Field {
            let key = (symbol.parent, symbol.name.clone());
            if !seen_fields.insert(key) {
                issues.push(Issue {
                    start: symbol.name_start,
                    end: symbol.name_end,
                    message: format!("duplicate field '{}'", symbol.name),
                });
            }
        }
    }
    index.issues.extend(issues);
}

fn parse_supertypes(tokens: &[Token], text: &str, range: std::ops::Range<usize>) -> Vec<String> {
    let mut result = Vec::new();
    let mut expecting = false;
    let mut angle = 0i32;
    let mut i = range.start;
    while i < range.end {
        let token = tokens[i];
        if token.kind == TokKind::Ident && angle == 0 {
            let word = token_text(text, &token);
            if matches!(word, "extends" | "implements" | "permits") {
                expecting = true;
                i += 1;
                continue;
            }
            if expecting {
                let mut last = word.to_owned();
                i += 1;
                while i + 1 < range.end
                    && tokens[i].kind == TokKind::Dot
                    && tokens[i + 1].kind == TokKind::Ident
                {
                    last = token_text(text, &tokens[i + 1]).to_owned();
                    i += 2;
                }
                result.push(last);
                expecting = false;
                continue;
            }
        }
        match token.kind {
            TokKind::Lt => angle += 1,
            TokKind::Gt => angle = (angle - 1).max(0),
            TokKind::Comma if angle == 0 => expecting = true,
            _ => {}
        }
        i += 1;
    }
    result
}

fn parse_enum_constants(
    index: &mut JavaIndex,
    text: &str,
    start: usize,
    close: usize,
    parent: usize,
) -> usize {
    let mut i = start;
    loop {
        while i < close && index.tokens[i].kind == TokKind::At {
            if let Some(next) = skip_annotation(&index.tokens, text, i) {
                i = next;
            } else {
                break;
            }
        }
        if i >= close {
            return close;
        }
        match index.tokens[i].kind {
            TokKind::Semicolon => return i + 1,
            TokKind::RBrace => return close,
            TokKind::Comma => {
                i += 1;
                continue;
            }
            TokKind::Ident
                if !is_keyword(token_text(text, &index.tokens[i]))
                    && !is_modifier_word(token_text(text, &index.tokens[i])) =>
            {
                let name_tok = index.tokens[i];
                i += 1;
                let mut detail_end = name_tok.end;
                if i < close
                    && index.tokens[i].kind == TokKind::LParen
                    && let Some(close_paren) =
                        matching(&index.tokens, i, TokKind::LParen, TokKind::RParen)
                {
                    detail_end = index.tokens[close_paren].end;
                    i = close_paren + 1;
                }
                let mut end_byte = detail_end;
                if i < close
                    && index.tokens[i].kind == TokKind::LBrace
                    && let Some(close_body) =
                        matching(&index.tokens, i, TokKind::LBrace, TokKind::RBrace)
                {
                    end_byte = index.tokens[close_body].end;
                    i = close_body + 1;
                }
                index.symbols.push(Symbol {
                    name: token_text(text, &name_tok).to_owned(),
                    kind: SymbolKind::Field,
                    detail: collapse(&text[name_tok.start..detail_end]),
                    start: name_tok.start,
                    end: end_byte,
                    name_start: name_tok.start,
                    name_end: name_tok.end,
                    parent: Some(parent),
                    supertypes: Vec::new(),
                });
                continue;
            }
            _ => return i,
        }
    }
}

/// A `=` outside parentheses and brackets starts a field initializer; the `=` of
/// an annotation argument (`@RequestParam(defaultValue = "1")`) does not.
fn segment_has_initializer(tokens: &[Token]) -> bool {
    let mut depth = 0i32;
    for token in tokens {
        match token.kind {
            TokKind::LParen | TokKind::LBracket => depth += 1,
            TokKind::RParen | TokKind::RBracket => depth = (depth - 1).max(0),
            TokKind::Equals if depth == 0 => return true,
            _ => {}
        }
    }
    false
}

fn method_name(
    tokens: &[Token],
    range: std::ops::Range<usize>,
    text: &str,
    type_name: &str,
) -> Option<(usize, bool)> {
    let segment = tokens.get(range.clone())?;
    if segment.is_empty() {
        return None;
    }
    // A field initializer or anonymous class is not a method declaration. Tokens
    // inside parameter annotations are part of the signature, not the member body.
    let mut depth = 0i32;
    for token in segment {
        match token.kind {
            TokKind::LParen | TokKind::LBracket => depth += 1,
            TokKind::RParen | TokKind::RBracket => depth = (depth - 1).max(0),
            TokKind::Equals if depth == 0 => return None,
            TokKind::Ident if depth == 0 && matches!(token_text(text, token), "new" | "return") => {
                return None;
            }
            _ => {}
        }
    }
    // The parameter list is the first parenthesis outside annotation arguments.
    let mut paren = None;
    let mut depth = 0i32;
    for (offset, token) in segment.iter().enumerate() {
        match token.kind {
            TokKind::LParen if depth == 0 => {
                paren = Some(range.start + offset);
                break;
            }
            TokKind::LParen | TokKind::LBracket => depth += 1,
            TokKind::RParen | TokKind::RBracket => depth = (depth - 1).max(0),
            _ => {}
        }
    }
    let paren = paren?;
    let before = paren.checked_sub(1)?;
    if before < range.start || tokens[before].kind != TokKind::Ident {
        return None;
    }
    let name_idx = before;
    let name = token_text(text, &tokens[name_idx]);
    if is_keyword(name) && !is_contextual_keyword(name) {
        return None;
    }
    let constructor = name == type_name;
    if name_idx == range.start && !constructor {
        return None;
    }
    if name_idx > range.start && tokens[name_idx - 1].kind == TokKind::Dot {
        return None;
    }
    Some((name_idx, constructor))
}

fn is_contextual_keyword(name: &str) -> bool {
    matches!(name, "record" | "sealed" | "permits" | "var" | "yield")
}

/// Finds a method/constructor declaration at the end of a member segment before
/// `{`, even when a preceding broken member is missing its semicolon and left
/// garbage at the start of the segment.
fn tail_method_before_brace(
    tokens: &[Token],
    text: &str,
    range: std::ops::Range<usize>,
    type_name: &str,
    start_tok: usize,
) -> Option<(usize, bool, usize)> {
    if range.is_empty() {
        return None;
    }
    // Find the last top-level `(...)` pair in the segment.
    let mut depth = 0i32;
    let mut open = None;
    let mut close = None;
    for index in range.clone() {
        match tokens[index].kind {
            TokKind::LParen | TokKind::LBracket => {
                if depth == 0 && tokens[index].kind == TokKind::LParen {
                    open = Some(index);
                }
                depth += 1;
            }
            TokKind::RParen | TokKind::RBracket => {
                depth = (depth - 1).max(0);
                if depth == 0 && tokens[index].kind == TokKind::RParen {
                    close = Some(index);
                }
            }
            _ => {}
        }
    }
    let (open, close) = (open?, close?);
    if open >= close {
        return None;
    }
    // Only a throws clause (or array dims) may follow the parameter list.
    for token in &tokens[close + 1..range.end] {
        match token.kind {
            TokKind::Ident | TokKind::Dot | TokKind::Comma | TokKind::Lt | TokKind::Gt => {}
            _ => return None,
        }
    }
    let name_idx = open.checked_sub(1)?;
    if name_idx < range.start || tokens[name_idx].kind != TokKind::Ident {
        return None;
    }
    let name = token_text(text, &tokens[name_idx]);
    if is_keyword(name) && !is_contextual_keyword(name) {
        return None;
    }
    let constructor = name == type_name;
    // Reject `new Foo(...) { ... }` anonymous class initializers and calls on
    // an arbitrary receiver/expression.
    if name_idx > 0 {
        let before = tokens[name_idx - 1];
        if before.kind == TokKind::Dot {
            return None;
        }
        if before.kind == TokKind::Ident && token_text(text, &before) == "new" {
            return None;
        }
    }
    if name_idx == range.start && !constructor {
        return None;
    }
    let mut decl_start = name_idx;
    while decl_start > range.start {
        let previous = decl_start - 1;
        let token = tokens[previous];
        if text[tokens[previous].end..tokens[decl_start].start].contains('\n') {
            break;
        }
        match token.kind {
            TokKind::At => {
                decl_start = previous;
            }
            TokKind::Dot => {
                if previous >= range.start + 2
                    && tokens[previous - 1].kind == TokKind::Ident
                    && tokens[previous - 2].kind == TokKind::Ident
                {
                    decl_start = previous - 2;
                } else {
                    break;
                }
            }
            TokKind::Gt => {
                let mut depth = 0i32;
                let mut k = previous;
                let mut matched = None;
                loop {
                    match tokens[k].kind {
                        TokKind::Gt => depth += 1,
                        TokKind::Lt => {
                            depth -= 1;
                            if depth == 0 {
                                matched = Some(k);
                                break;
                            }
                        }
                        TokKind::Semicolon
                        | TokKind::LBrace
                        | TokKind::RBrace
                        | TokKind::Equals => break,
                        _ => {}
                    }
                    if k == range.start {
                        break;
                    }
                    k -= 1;
                }
                if let Some(_lt) = matched {
                    decl_start = k;
                } else {
                    break;
                }
            }
            TokKind::RBracket => {
                let mut k = previous;
                let mut found = None;
                while k > range.start {
                    k -= 1;
                    if tokens[k].kind == TokKind::LBracket {
                        found = Some(k);
                        break;
                    }
                    if matches!(
                        tokens[k].kind,
                        TokKind::Semicolon | TokKind::LBrace | TokKind::RBrace
                    ) {
                        break;
                    }
                }
                if let Some(open_bracket) = found {
                    decl_start = open_bracket;
                } else {
                    break;
                }
            }
            TokKind::Ident => {
                let word = token_text(text, &token);
                let type_or_modifier = is_modifier_word(word)
                    || is_contextual_keyword(word)
                    || !is_keyword(word)
                    || matches!(
                        word,
                        "boolean"
                            | "byte"
                            | "char"
                            | "double"
                            | "float"
                            | "int"
                            | "long"
                            | "short"
                            | "void"
                    );
                if !type_or_modifier {
                    break;
                }
                decl_start = previous;
            }
            _ => break,
        }
    }
    // Include contiguous annotations immediately before the declaration.
    while decl_start > start_tok
        && let Some(at) = annotation_start_before(tokens, decl_start)
        && at >= start_tok
    {
        decl_start = at;
    }
    Some((name_idx, constructor, decl_start))
}

fn is_forbidden_field_word(word: &str) -> bool {
    matches!(
        word,
        "return"
            | "throw"
            | "yield"
            | "break"
            | "continue"
            | "if"
            | "else"
            | "for"
            | "while"
            | "do"
            | "switch"
            | "case"
            | "try"
            | "catch"
            | "finally"
            | "new"
            | "package"
            | "import"
            | "class"
            | "interface"
            | "enum"
            | "assert"
            | "this"
            | "super"
            | "instanceof"
            | "void"
    )
}

#[allow(clippy::too_many_arguments)]
/// After a comma in a field initializer, a new declarator has the shape
/// `name`, `name = ...`, `name, ...` or `name[]`; a generic argument such as
/// the `Integer` of `Map<String, Integer>` is followed by `>`.
fn looks_like_field_declarator(segment: &[Token], idx: usize) -> bool {
    let Some(token) = segment.get(idx) else {
        return false;
    };
    if token.kind != TokKind::Ident {
        return false;
    }
    match segment.get(idx + 1) {
        None => true,
        Some(next) => matches!(
            next.kind,
            TokKind::Equals | TokKind::Comma | TokKind::LBracket
        ),
    }
}

fn is_generic_angle_open(segment: &[Token], text: &str, idx: usize) -> bool {
    let Some(previous) = idx.checked_sub(1).and_then(|i| segment.get(i)) else {
        return false;
    };
    let Some(next) = segment.get(idx + 1) else {
        return false;
    };
    let previous_upper = previous.kind == TokKind::Ident
        && token_text(text, previous)
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_uppercase());
    let next_type = match next.kind {
        TokKind::Ident => token_text(text, next)
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_uppercase()),
        _ => false,
    };
    previous_upper && next_type
}

fn parse_fields(
    tokens: &[Token],
    text: &str,
    range: std::ops::Range<usize>,
    detail: &str,
    out: &mut Vec<Symbol>,
    parent: usize,
    span: (usize, usize),
) {
    let (decl_start_byte, decl_end_byte) = span;
    let segment = &tokens[range.clone()];
    if segment.is_empty() {
        return;
    }
    // Find the first top-level `=` or `,` after the type, ignoring commas in generics.
    let mut angle = 0i32;
    let mut first_sep = segment.len();
    for (offset, token) in segment.iter().enumerate() {
        match token.kind {
            TokKind::Lt => angle += 1,
            TokKind::Gt => angle = (angle - 1).max(0),
            TokKind::Comma | TokKind::Equals if angle == 0 => {
                first_sep = offset;
                break;
            }
            _ => {}
        }
    }
    let header = &segment[..first_sep];
    if header.iter().any(|t| {
        matches!(t.kind, TokKind::LParen | TokKind::RParen)
            || (t.kind == TokKind::Ident && is_forbidden_field_word(token_text(text, t)))
    }) {
        return;
    }
    let Some((name_pos, name_tok)) = header
        .iter()
        .enumerate()
        .rev()
        .find(|(_, t)| {
            t.kind == TokKind::Ident
                && (!is_keyword(token_text(text, t)) || is_contextual_keyword(token_text(text, t)))
                && !is_modifier_word(token_text(text, t))
        })
        .map(|(offset, t)| (offset, *t))
    else {
        return;
    };
    let has_type = header[..name_pos].iter().any(|t| {
        t.kind == TokKind::Ident
            && !is_modifier_word(token_text(text, t))
            && !matches!(token_text(text, t), "package" | "import")
    });
    if !has_type {
        return;
    }
    let mut names = vec![name_tok];
    let mut idx = first_sep;
    while idx < segment.len() {
        match segment[idx].kind {
            TokKind::Equals => {
                idx += 1;
                let mut depth = 0i32;
                let mut angle = 0i32;
                while idx < segment.len() {
                    match segment[idx].kind {
                        TokKind::LParen | TokKind::LBrace | TokKind::LBracket => depth += 1,
                        TokKind::RParen | TokKind::RBrace | TokKind::RBracket => {
                            depth = (depth - 1).max(0)
                        }
                        TokKind::Lt if is_generic_angle_open(segment, text, idx) => angle += 1,
                        TokKind::Gt if angle > 0 => angle -= 1,
                        TokKind::Comma
                            if depth == 0
                                && angle == 0
                                && looks_like_field_declarator(segment, idx + 1) =>
                        {
                            break;
                        }
                        _ => {}
                    }
                    idx += 1;
                }
            }
            TokKind::Comma => {
                idx += 1;
                if idx >= segment.len() {
                    break;
                }
                let token = segment[idx];
                if token.kind != TokKind::Ident
                    || (is_keyword(token_text(text, &token))
                        && !is_contextual_keyword(token_text(text, &token)))
                    || is_modifier_word(token_text(text, &token))
                {
                    break;
                }
                names.push(token);
                idx += 1;
                // Skip array brackets after a declarator name (int a, b[]).
                while idx < segment.len() && segment[idx].kind == TokKind::LBracket {
                    let mut depth = 0i32;
                    while idx < segment.len() {
                        match segment[idx].kind {
                            TokKind::LBracket => depth += 1,
                            TokKind::RBracket => {
                                depth -= 1;
                                if depth == 0 {
                                    idx += 1;
                                    break;
                                }
                            }
                            _ => {}
                        }
                        idx += 1;
                    }
                }
            }
            _ => break,
        }
    }
    for name_tok in names {
        out.push(Symbol {
            name: token_text(text, &name_tok).to_owned(),
            kind: SymbolKind::Field,
            detail: detail.to_owned(),
            start: decl_start_byte,
            end: decl_end_byte,
            name_start: name_tok.start,
            name_end: name_tok.end,
            parent: Some(parent),
            supertypes: Vec::new(),
        });
    }
}

pub fn token_at(tokens: &[Token], text: &str, offset: usize) -> Option<usize> {
    let idx = tokens.partition_point(|token| token.start <= offset);
    if idx == 0 {
        return None;
    }
    let last = idx - 1;
    if tokens[last].kind == TokKind::Ident
        && tokens[last].start <= offset
        && offset < tokens[last].end
    {
        return Some(last);
    }
    // Cursor just after an identifier (e.g. on punctuation following it).
    for k in (0..idx).rev().take(4) {
        let token = &tokens[k];
        if token.kind == TokKind::Ident && token.end == offset {
            return Some(k);
        }
        if token.start < offset && token.end < offset {
            break;
        }
    }
    let _ = text;
    None
}

/// Finds the type name preceding the identifier at `name_idx` in a declaration
/// pattern like `Type name`, `List<String> name`, or `String[] name`.
pub fn type_before_ident(tokens: &[Token], text: &str, name_idx: usize) -> Option<String> {
    let mut j = name_idx;
    // Skip array brackets directly before the variable name.
    loop {
        if j > 0 && tokens[j - 1].kind == TokKind::RBracket {
            let mut depth = 0i32;
            let mut k = j;
            let mut found = None;
            while k > 0 {
                k -= 1;
                match tokens[k].kind {
                    TokKind::RBracket => depth += 1,
                    TokKind::LBracket => {
                        depth -= 1;
                        if depth == 0 {
                            found = Some(k);
                            break;
                        }
                    }
                    TokKind::Semicolon | TokKind::LBrace | TokKind::RBrace => return None,
                    _ => {}
                }
            }
            j = found?;
            continue;
        }
        break;
    }
    // Skip a generic type argument list before the variable name.
    if j > 0 && tokens[j - 1].kind == TokKind::Gt {
        let mut depth = 0i32;
        let mut k = j;
        let mut found = None;
        while k > 0 {
            k -= 1;
            match tokens[k].kind {
                TokKind::Gt => depth += 1,
                TokKind::Lt => {
                    depth -= 1;
                    if depth == 0 {
                        found = Some(k);
                        break;
                    }
                }
                TokKind::Semicolon
                | TokKind::LBrace
                | TokKind::RBrace
                | TokKind::LParen
                | TokKind::RParen => return None,
                _ => {}
            }
        }
        j = found?;
    }
    if j == 0 {
        return None;
    }
    let prev = tokens[j - 1];
    if prev.kind != TokKind::Ident {
        return None;
    }
    let word = token_text(text, &prev);
    if is_modifier_word(word)
        || matches!(
            word,
            "return"
                | "new"
                | "if"
                | "else"
                | "for"
                | "while"
                | "do"
                | "switch"
                | "case"
                | "try"
                | "catch"
                | "finally"
                | "throw"
                | "yield"
                | "assert"
                | "this"
                | "super"
                | "instanceof"
                | "package"
                | "import"
                | "class"
                | "interface"
                | "enum"
                | "record"
                | "extends"
                | "implements"
                | "throws"
                | "break"
                | "continue"
                | "void"
        )
    {
        return None;
    }
    Some(word.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_types_methods_fields_and_nested_types() {
        let text = r#"
package com.example;

import java.util.List;

public class Main {
    private final String greeting = "hi";
    public static void main(String[] args) {
        System.out.println(greeting);
    }
    static class Inner {
        void work() {}
    }
}
"#;
        let index = parse(text);
        assert_eq!(index.package, "com.example");
        assert_eq!(index.imports, ["java.util.List"]);
        let names: Vec<(String, SymbolKind)> = index
            .symbols
            .iter()
            .map(|s| (s.name.clone(), s.kind))
            .collect();
        assert!(names.contains(&("Main".to_owned(), SymbolKind::Class)));
        assert!(names.contains(&("greeting".to_owned(), SymbolKind::Field)));
        assert!(names.contains(&("main".to_owned(), SymbolKind::Method)));
        assert!(names.contains(&("Inner".to_owned(), SymbolKind::Class)));
        assert!(names.contains(&("work".to_owned(), SymbolKind::Method)));
        let main = index.symbols.iter().find(|s| s.name == "main").unwrap();
        let main_type = &index.symbols[main.parent.unwrap()];
        assert_eq!(main_type.name, "Main");
    }

    #[test]
    fn tokenizes_unicode_identifiers_and_skips_comments_strings() {
        let text = "class A { String s = \"class Fake\"; // class Nope\n int λ = 1; }";
        let tokens = tokenize(text);
        let idents: Vec<&str> = tokens
            .iter()
            .filter(|t| t.kind == TokKind::Ident)
            .map(|t| token_text(text, t))
            .collect();
        assert!(idents.contains(&"A"));
        assert!(idents.contains(&"λ"));
        assert!(!idents.contains(&"Fake"));
        assert!(!idents.contains(&"Nope"));
        let index = parse(text);
        assert!(index.symbols.iter().any(|s| s.name == "λ"));
    }

    #[test]
    fn constructs_and_interfaces_are_recognized() {
        let text = r#"
interface Shape {
    double area();
    default String label() { return "shape"; }
}
enum Color { RED, GREEN }
record Point(int x, int y) {}
class Box {
    Box() { }
    Box(int size) { }
}
"#;
        let index = parse(text);
        let kinds: Vec<(&str, SymbolKind)> = index
            .symbols
            .iter()
            .map(|s| (s.name.as_str(), s.kind))
            .collect();
        assert!(kinds.contains(&("Shape", SymbolKind::Interface)));
        assert!(kinds.contains(&("area", SymbolKind::Method)));
        assert!(kinds.contains(&("label", SymbolKind::Method)));
        assert!(kinds.contains(&("Color", SymbolKind::Enum)));
        assert!(kinds.contains(&("Point", SymbolKind::Record)));
        assert!(kinds.contains(&("Box", SymbolKind::Constructor)));
        assert!(index.issues.is_empty(), "{:?}", index.issues);
    }

    #[test]
    fn parses_real_demo_fixture() {
        let text = include_str!("../fixtures/demo/src/main/java/demo/Main.java");
        let index = parse(text);
        assert_eq!(index.package, "demo");
        assert_eq!(index.imports, ["java.util.List"]);
        assert!(index.issues.is_empty(), "{:?}", index.issues);
        let symbol = |name: &str| {
            index
                .symbols
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("missing {name}"))
        };
        assert_eq!(symbol("Main").kind, SymbolKind::Class);
        assert_eq!(symbol("greeting").kind, SymbolKind::Field);
        assert_eq!(symbol("main").kind, SymbolKind::Method);
        assert_eq!(symbol("print").kind, SymbolKind::Method);
        assert_eq!(symbol("greeting").parent, Some(0));
        assert_eq!(symbol("print").parent, Some(0));
        let main = symbol("Main");
        assert!(main.detail.contains("public class Main"));
        assert!(text[main.start..main.end].starts_with("public class Main"));
        assert!(text[main.start..main.end].ends_with('}'));
        let print = symbol("print");
        assert!(print.detail.contains("void print(List<String> names)"));
        let greeting = symbol("greeting");
        assert!(greeting.detail.contains("private final String greeting"));
        assert!(text[greeting.start..greeting.end].starts_with("private final String greeting"));
        assert_eq!(&text[greeting.name_start..greeting.name_end], "greeting");
    }

    #[test]
    fn skips_annotations_with_arguments_and_records_details() {
        let text = r#"
@Deprecated
public class Sample {
    @SuppressWarnings({"unchecked", "rawtypes"})
    public void run(@Deprecated int x) {
        int[] values = {1, 2, 3};
        Runnable r = new Runnable() { public void run() {} };
    }
    @Override
    public String toString() { return "s"; }
    private int a, b = 2;
    @SuppressWarnings("x") String field;
}
"#;
        let index = parse(text);
        assert!(index.issues.is_empty(), "{:?}", index.issues);
        let names: Vec<(&str, SymbolKind)> = index
            .symbols
            .iter()
            .map(|s| (s.name.as_str(), s.kind))
            .collect();
        assert!(names.contains(&("Sample", SymbolKind::Class)));
        assert!(names.contains(&("run", SymbolKind::Method)));
        assert!(names.contains(&("toString", SymbolKind::Method)));
        assert!(names.contains(&("a", SymbolKind::Field)));
        assert!(names.contains(&("b", SymbolKind::Field)));
        assert!(names.contains(&("field", SymbolKind::Field)));
        // The annotation braces and anonymous class body must not become symbols.
        assert!(!names.contains(&("SuppressWarnings", SymbolKind::Method)));
        assert!(!names.contains(&("unchecked", SymbolKind::Field)));
        let run = index.symbols.iter().find(|s| s.name == "run").unwrap();
        assert!(!run.detail.contains("SuppressWarnings"), "{}", run.detail);
        let sample = index.symbols.iter().find(|s| s.name == "Sample").unwrap();
        assert!(
            sample.detail.starts_with("public class Sample"),
            "{}",
            sample.detail
        );
    }

    #[test]
    fn parses_enum_constants_and_records_components() {
        let text = r#"
enum Color {
    @Deprecated RED(1) { void x() {} },
    GREEN,
    BLUE;
    int code;
}
record Pair<K, V>(K first, V second) implements java.io.Serializable {
    Pair { }
}
"#;
        let index = parse(text);
        assert!(index.issues.is_empty(), "{:?}", index.issues);
        let names: Vec<(&str, SymbolKind)> = index
            .symbols
            .iter()
            .map(|s| (s.name.as_str(), s.kind))
            .collect();
        assert!(names.contains(&("RED", SymbolKind::Field)));
        assert!(names.contains(&("GREEN", SymbolKind::Field)));
        assert!(names.contains(&("BLUE", SymbolKind::Field)));
        assert!(names.contains(&("code", SymbolKind::Field)));
        assert!(names.contains(&("first", SymbolKind::Field)));
        assert!(names.contains(&("second", SymbolKind::Field)));
        let pair = index.symbols.iter().find(|s| s.name == "Pair").unwrap();
        let first = index.symbols.iter().find(|s| s.name == "first").unwrap();
        assert_eq!(
            first.parent,
            Some(index.symbols.iter().position(|s| s.name == "Pair").unwrap())
        );
        assert!(pair.detail.contains("record Pair<K, V>(K first, V second)"));
    }

    #[test]
    fn reports_syntax_issues_with_ranges() {
        let text = "class Broken {\n    void f( {\n        String s = \"oops;\n}\n";
        let index = parse(text);
        let messages: Vec<&str> = index.issues.iter().map(|i| i.message.as_str()).collect();
        assert!(
            messages
                .iter()
                .any(|m| m.contains("unterminated string literal")),
            "{messages:?}"
        );
        assert!(
            messages.iter().any(|m| m.contains("unclosed")),
            "{messages:?}"
        );
        for issue in &index.issues {
            assert!(issue.start <= issue.end);
            assert!(issue.end <= text.len());
            assert!(!issue.message.is_empty());
        }

        let bad_decl = parse("public class { }\ninterface 123 {}\nrecord NoHeader {}\n");
        let msgs: Vec<&str> = bad_decl.issues.iter().map(|i| i.message.as_str()).collect();
        assert!(
            msgs.iter().any(|m| m.contains("expected type name")),
            "{msgs:?}"
        );

        let unclosed = parse("class A { void f() { }");
        let msgs: Vec<&str> = unclosed.issues.iter().map(|i| i.message.as_str()).collect();
        assert!(msgs.iter().any(|m| m.contains("unclosed '{'")), "{msgs:?}");

        let missing_semi = parse("class A { int x = 1 }");
        let msgs: Vec<&str> = missing_semi
            .issues
            .iter()
            .map(|i| i.message.as_str())
            .collect();
        assert!(
            msgs.iter().any(|m| m.contains("expected ';' or '{'")),
            "{msgs:?}"
        );
    }

    #[test]
    fn contextual_record_identifier_is_not_a_declaration() {
        let text = "class A { int record = 1; record foo; void record() {} }";
        let index = parse(text);
        assert!(index.issues.is_empty(), "{:?}", index.issues);
        assert_eq!(
            index
                .symbols
                .iter()
                .filter(|s| s.kind == SymbolKind::Field)
                .count(),
            2
        );
        assert!(index.symbols.iter().all(|s| s.kind != SymbolKind::Record));
    }

    #[test]
    fn parses_annotated_parameters_with_named_arguments() {
        let text = r#"
public class Owners {
    @ModelAttribute("owner")
    public Owner findOwner(@PathVariable(name = "ownerId", required = false) Integer ownerId) {
        return ownerId == null ? new Owner() : new Owner(ownerId);
    }

    @GetMapping("/owners")
    public String processFind(@RequestParam(defaultValue = "1") int page) {
        return "owners";
    }
}
"#;
        let index = parse(text);
        assert!(index.issues.is_empty(), "{:?}", index.issues);
        let names: Vec<(&str, SymbolKind)> = index
            .symbols
            .iter()
            .map(|s| (s.name.as_str(), s.kind))
            .collect();
        assert!(names.contains(&("Owners", SymbolKind::Class)));
        assert!(names.contains(&("findOwner", SymbolKind::Method)));
        assert!(names.contains(&("processFind", SymbolKind::Method)));
    }

    #[test]
    fn extracts_type_heritage_clauses() {
        let text = "interface I {}\nclass A<T> extends java.util.ArrayList<T> implements I, Comparable<A> {}\n";
        let index = parse(text);
        let a = index.symbols.iter().find(|s| s.name == "A").unwrap();
        assert_eq!(a.supertypes, ["ArrayList", "I", "Comparable"]);
        let i = index.symbols.iter().find(|s| s.name == "I").unwrap();
        assert!(i.supertypes.is_empty());
    }

    #[test]
    fn generic_anonymous_initializer_does_not_create_fields() {
        let text = r#"
class A {
    EntryTransformer<String, String, String> transformer =
        new EntryTransformer<String, String, String>() {
            public String transformEntry(String key, String value) { return value; }
        };
    int low = 1, high = 2;
}
"#;
        let index = parse(text);
        assert!(
            !index
                .issues
                .iter()
                .any(|issue| issue.message.contains("duplicate field")),
            "{:?}",
            index.issues
        );
        let fields: Vec<&str> = index
            .symbols
            .iter()
            .filter(|symbol| symbol.kind == SymbolKind::Field)
            .map(|symbol| symbol.name.as_str())
            .collect();
        assert!(fields.contains(&"transformer"));
        assert!(fields.contains(&"low"));
        assert!(fields.contains(&"high"));
        assert!(!fields.contains(&"String"));
    }

    #[test]
    fn reports_duplicate_types_and_fields() {
        let text = r#"
class A {
    int value;
    String value;
    void value() {}
    void value(int x) {}
    static class Inner {}
    static class Inner {}
}
"#;
        let index = parse(text);
        let messages: Vec<&str> = index.issues.iter().map(|i| i.message.as_str()).collect();
        assert!(
            messages.contains(&"duplicate field 'value'"),
            "{messages:?}"
        );
        assert!(messages.contains(&"duplicate type 'Inner'"), "{messages:?}");
        // Method overloads are legal and must not be reported.
        assert!(
            !messages.iter().any(|m| m.contains("duplicate method")),
            "{messages:?}"
        );
        let duplicate = index
            .issues
            .iter()
            .find(|i| i.message == "duplicate field 'value'")
            .unwrap();
        assert_eq!(&text[duplicate.start..duplicate.end], "value");
    }

    #[test]
    fn token_lookup_uses_identifier_boundaries() {
        let text = "class A { void foo() {} }";
        let tokens = tokenize(text);
        let foo = text.find("foo").unwrap();
        assert_eq!(token_at(&tokens, text, foo), Some(4));
        assert_eq!(token_at(&tokens, text, foo + 2), Some(4));
        assert_eq!(token_at(&tokens, text, foo + 3), Some(4));
        assert_eq!(token_at(&tokens, text, text.find('{').unwrap()), None);
    }
}
