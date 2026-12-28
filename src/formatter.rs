#![allow(
    clippy::collapsible_if,
    clippy::if_same_then_else,
    clippy::bool_comparison
)]
//! Java formatter built on the token stream and light syntactic context.
//!
//! The formatter only ever changes whitespace: the token stream of the result is
//! compared with the token stream of the source and the original text is returned
//! when they differ. Layout is deterministic, so formatting an already formatted
//! file changes nothing.

use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormatOptions {
    pub indent_size: usize,
    pub continuation_indent: usize,
    pub tab_size: usize,
    pub use_tabs: bool,
    pub right_margin: usize,
}

impl Default for FormatOptions {
    fn default() -> Self {
        Self {
            indent_size: 4,
            continuation_indent: 8,
            tab_size: 4,
            use_tabs: false,
            right_margin: 120,
        }
    }
}

impl FormatOptions {
    pub fn apply_json(&mut self, value: &serde_json::Value) {
        let Some(map) = value.as_object() else {
            return;
        };
        let number = |names: &[&str]| -> Option<usize> {
            names.iter().find_map(|name| match map.get(*name) {
                Some(serde_json::Value::Number(number)) => {
                    number.as_u64().map(|value| value as usize)
                }
                Some(serde_json::Value::String(text)) => text.trim().parse().ok(),
                _ => None,
            })
        };
        let flag = |names: &[&str]| -> Option<bool> {
            names.iter().find_map(|name| match map.get(*name) {
                Some(serde_json::Value::Bool(value)) => Some(*value),
                Some(serde_json::Value::Object(inner)) => inner.get("enabled")?.as_bool(),
                _ => None,
            })
        };
        if let Some(value) = number(&["indentSize", "indent_size", "indentationSize"])
            && value > 0
            && value <= 16
        {
            self.indent_size = value;
        }
        if let Some(value) = number(&[
            "continuationIndent",
            "continuation_indent",
            "continuationIndentSize",
        ]) && value > 0
            && value <= 32
        {
            self.continuation_indent = value;
        }
        if let Some(value) = number(&["tabSize", "tab_size"])
            && value > 0
            && value <= 16
        {
            self.tab_size = value;
        }
        if let Some(value) = flag(&["insertSpaces", "insert_spaces"]) {
            self.use_tabs = !value;
        }
        if let Some(value) = flag(&["useTabs", "use_tabs", "useTabCharacter"]) {
            self.use_tabs = value;
        }
        if let Some(value) = number(&[
            "rightMargin",
            "right_margin",
            "maxLineLength",
            "max_line_length",
            "lineSplit",
        ]) && (40..=400).contains(&value)
        {
            self.right_margin = value;
        }
    }
}

/// Reads the formatting part of a project's `.idea/codeStyles/Project.xml` and
/// `.editorconfig` (editorconfig wins), when either exists.
pub fn read_project_options(root: &Path) -> FormatOptions {
    let mut options = FormatOptions::default();
    let folder = root.join(".idea").join("codeStyles");
    let project = folder.join("Project.xml");
    if !root.join(".arro").join("no-project-code-style").is_file()
        && folder.is_dir()
        && std::fs::read_to_string(folder.join("codeStyleConfig.xml"))
            .map(|text| {
                !text
                    .to_ascii_lowercase()
                    .contains("use_per_project_settings\" value=\"false\"")
            })
            .unwrap_or(true)
        && let Ok(text) = std::fs::read_to_string(&project)
    {
        apply_idea_project(&mut options, &text);
    }
    if let Ok(text) = std::fs::read_to_string(root.join(".editorconfig")) {
        apply_editorconfig(&mut options, &text);
    }
    options
}

fn apply_idea_project(options: &mut FormatOptions, text: &str) {
    let Some(section_start) = text.find("language=\"JAVA\"") else {
        if let Some(value) = xml_option_number(text, "RIGHT_MARGIN")
            && (40..=400).contains(&value)
        {
            options.right_margin = value;
        }
        return;
    };
    let section_end = text[section_start..]
        .find("</codeStyleSettings>")
        .map(|at| section_start + at)
        .unwrap_or(text.len());
    let section = &text[section_start..section_end];
    if let Some(value) = xml_option_number(section, "INDENT_SIZE")
        && (1..=16).contains(&value)
    {
        options.indent_size = value;
    }
    if let Some(value) = xml_option_number(section, "TAB_SIZE")
        && (1..=16).contains(&value)
    {
        options.tab_size = value;
    }
    if let Some(value) = xml_option_number(section, "CONTINUATION_INDENT_SIZE")
        && (1..=32).contains(&value)
    {
        options.continuation_indent = value;
    }
    if let Some(value) = xml_option_value(section, "USE_TAB_CHARACTER") {
        options.use_tabs = value.eq_ignore_ascii_case("true");
    }
    let margin = xml_option_number(section, "RIGHT_MARGIN")
        .or_else(|| xml_option_number(text, "RIGHT_MARGIN"));
    if let Some(value) = margin
        && (40..=400).contains(&value)
    {
        options.right_margin = value;
    }
}

fn xml_option_value(text: &str, name: &str) -> Option<String> {
    let needle = format!("name=\"{name}\"");
    let at = text.find(&needle)?;
    let rest = &text[at + needle.len()..];
    let value_at = rest.find("value=\"")?;
    if rest[..value_at].contains('>') {
        return None;
    }
    let rest = &rest[value_at + "value=\"".len()..];
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

fn xml_option_number(text: &str, name: &str) -> Option<usize> {
    xml_option_value(text, name)?.trim().parse().ok()
}

pub(crate) fn apply_editorconfig(options: &mut FormatOptions, text: &str) {
    let mut active = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let pattern = &line[1..line.len() - 1];
            active = pattern.contains("*.java")
                || pattern.contains("*.[jJ][aA][vV][aA]")
                || pattern == "*"
                || pattern.contains("{java");
            continue;
        }
        if !active {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        match key.as_str() {
            "indent_style" => {
                if value.eq_ignore_ascii_case("tab") {
                    options.use_tabs = true;
                } else if value.eq_ignore_ascii_case("space") {
                    options.use_tabs = false;
                }
            }
            "indent_size" => {
                if let Ok(size) = value.parse::<usize>()
                    && (1..=16).contains(&size)
                {
                    options.indent_size = size;
                }
            }
            "tab_width" => {
                if let Ok(size) = value.parse::<usize>()
                    && (1..=16).contains(&size)
                {
                    options.tab_size = size;
                }
            }
            "max_line_length" => {
                if let Ok(size) = value.parse::<usize>()
                    && (40..=400).contains(&size)
                {
                    options.right_margin = size;
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Lexer

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Word,
    Number,
    String,
    Char,
    TextBlock,
    LineComment,
    BlockComment,
    Op,
}

impl Kind {
    fn is_word(self) -> bool {
        matches!(
            self,
            Kind::Word | Kind::Number | Kind::String | Kind::Char | Kind::TextBlock
        )
    }
    fn is_comment(self) -> bool {
        matches!(self, Kind::LineComment | Kind::BlockComment)
    }
}

#[derive(Clone, Debug)]
struct Token {
    kind: Kind,
    text: String,
    start: usize,
    end: usize,
}

const OPERATORS: &[&str] = &[
    ">>>=", "<<=", ">>=", "...", ">>>", ">>", "<<", "<=", ">=", "==", "!=", "&&", "||", "++", "--",
    "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "->", "::",
];

fn lex(source: &str) -> Vec<Token> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    let len = bytes.len();
    while i < len {
        let ch = source[i..].chars().next().unwrap();
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        let start = i;
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
            tokens.push(Token {
                kind: Kind::LineComment,
                text: source[start..i].to_owned(),
                start,
                end: i,
            });
            continue;
        }
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            tokens.push(Token {
                kind: Kind::BlockComment,
                text: source[start..i].to_owned(),
                start,
                end: i,
            });
            continue;
        }
        if bytes[i] == b'"' {
            if i + 2 < len && bytes[i + 1] == b'"' && bytes[i + 2] == b'"' {
                i += 3;
                while i < len {
                    if bytes[i] == b'\\' {
                        i = (i + 2).min(len);
                    } else if i + 2 < len
                        && bytes[i] == b'"'
                        && bytes[i + 1] == b'"'
                        && bytes[i + 2] == b'"'
                    {
                        i += 3;
                        break;
                    } else {
                        i += 1;
                    }
                }
                tokens.push(Token {
                    kind: Kind::TextBlock,
                    text: source[start..i].to_owned(),
                    start,
                    end: i,
                });
                continue;
            }
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else if bytes[i] == b'\n' || bytes[i] == b'\r' {
                    break;
                } else {
                    i += 1;
                }
            }
            tokens.push(Token {
                kind: Kind::String,
                text: source[start..i].to_owned(),
                start,
                end: i,
            });
            continue;
        }
        if bytes[i] == b'\'' {
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                } else if bytes[i] == b'\'' {
                    i += 1;
                    break;
                } else if bytes[i] == b'\n' || bytes[i] == b'\r' {
                    break;
                } else {
                    i += 1;
                }
            }
            tokens.push(Token {
                kind: Kind::Char,
                text: source[start..i].to_owned(),
                start,
                end: i,
            });
            continue;
        }
        if ch.is_ascii_digit() || (ch == '.' && i + 1 < len && bytes[i + 1].is_ascii_digit()) {
            i += 1;
            while i < len {
                let c = bytes[i];
                if c.is_ascii_alphanumeric() || c == b'_' || c == b'.' {
                    if c == b'.' && i + 1 < len && bytes[i + 1] == b'.' {
                        break;
                    }
                    i += 1;
                } else if (c == b'+' || c == b'-')
                    && matches!(bytes[i - 1], b'e' | b'E' | b'p' | b'P')
                {
                    i += 1;
                } else {
                    break;
                }
            }
            tokens.push(Token {
                kind: Kind::Number,
                text: source[start..i].to_owned(),
                start,
                end: i,
            });
            continue;
        }
        if ch.is_alphabetic() || ch == '_' || ch == '$' {
            i += ch.len_utf8();
            while i < len {
                let c = source[i..].chars().next().unwrap();
                if c.is_alphanumeric() || c == '_' || c == '$' {
                    i += c.len_utf8();
                } else {
                    break;
                }
            }
            tokens.push(Token {
                kind: Kind::Word,
                text: source[start..i].to_owned(),
                start,
                end: i,
            });
            continue;
        }
        let rest = &source[i..];
        if let Some(op) = OPERATORS.iter().find(|op| rest.starts_with(**op)) {
            i += op.len();
            tokens.push(Token {
                kind: Kind::Op,
                text: (*op).to_owned(),
                start,
                end: i,
            });
            continue;
        }
        i += ch.len_utf8();
        tokens.push(Token {
            kind: Kind::Op,
            text: source[start..i].to_owned(),
            start,
            end: i,
        });
    }
    tokens
}

fn signature(tokens: &[Token]) -> Vec<(Kind, &str)> {
    tokens
        .iter()
        .map(|token| (token.kind, token.text.as_str()))
        .collect()
}

// ---------------------------------------------------------------------------
// Formatting

#[derive(Clone, Copy, PartialEq, Eq)]
enum BraceKind {
    Block,
    Switch,
    Array,
    Enum,
}

struct Brace {
    kind: BraceKind,
    inline: bool,
    do_body: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ParenKind {
    Switch,
    For,
    Other,
}

struct Fragment {
    text: String,
    kind: Kind,
    space: bool,
    breakable: bool,
}

struct BuildLine {
    depth: usize,
    continuation: usize,
    blank: bool,
    fragments: Vec<Fragment>,
}

struct State<'a> {
    source: &'a str,
    tokens: &'a [Token],
    options: &'a FormatOptions,
    lines: Vec<BuildLine>,
    depth: usize,
    parens: Vec<ParenKind>,
    bracket_depth: usize,
    generics: Vec<bool>,
    ternary: Vec<usize>,
    braces: Vec<Brace>,
    extra_switch: usize,
    switch_open: usize,
    pending_break: bool,
    pending_blank: bool,
    prev_ended_operator: bool,
    prev_closed_explicit_angle: bool,
    generic_opens: Vec<bool>,
}

fn gap_between(source: &str, tokens: &[Token], index: usize) -> (usize, bool) {
    if index == 0 {
        return (0, false);
    }
    let prev = tokens[index - 1].end;
    let cur = tokens[index].start;
    let gap = source.get(prev..cur).unwrap_or("");
    (
        gap.bytes().filter(|byte| *byte == b'\n').count(),
        !gap.is_empty(),
    )
}

fn generic_open_at(tokens: &[Token], index: usize) -> bool {
    let Some(token) = tokens.get(index) else {
        return false;
    };
    if token.text != "<" || token.kind != Kind::Op {
        return false;
    }
    let Some(prev) = index.checked_sub(1).and_then(|i| tokens.get(i)) else {
        return false;
    };
    if index >= 2 && tokens[index - 2].text == "." {
        return true;
    }
    if !(prev.kind == Kind::Word || matches!(prev.text.as_str(), ">" | ">>" | ">>>" | "]" | "?")) {
        return false;
    }
    let mut depth = 1usize;
    let mut i = index + 1;
    let mut saw_type = false;
    while i < tokens.len() && i < index + 128 {
        let t = &tokens[i];
        let text = t.text.as_str();
        match text {
            "<" => depth += 1,
            ">" => {
                depth -= 1;
                if depth == 0 {
                    // An empty diamond `<>` is a type argument list too.
                    let diamond = i == index + 1 && prev.kind == Kind::Word;
                    if !saw_type && !diamond {
                        return false;
                    }
                    return angle_close_followed_by_ok(tokens, i);
                }
            }
            ">>" | ">>>" => {
                let n = text.len();
                if depth <= n {
                    return saw_type && angle_close_followed_by_ok(tokens, i);
                }
                depth -= n;
            }
            "?" => {
                saw_type = true;
            }
            "," | "." | "&" | "[" | "]" | "@" | "*" | "..." | "::" => {}
            _ if t.kind == Kind::Word => {
                saw_type = true;
                if !matches!(
                    text,
                    "extends"
                        | "super"
                        | "final"
                        | "public"
                        | "private"
                        | "protected"
                        | "static"
                        | "abstract"
                        | "sealed"
                        | "non"
                        | "record"
                ) {
                    // ordinary type name
                }
            }
            _ if t.kind.is_comment() || t.kind == Kind::Number => {}
            _ => return false,
        }
        i += 1;
    }
    false
}

fn angle_close_followed_by_ok(tokens: &[Token], close_index: usize) -> bool {
    match tokens.get(close_index + 1) {
        None => false,
        Some(after) => {
            after.kind == Kind::Word
                || matches!(
                    after.text.as_str(),
                    "(" | ")"
                        | "{"
                        | "}"
                        | "["
                        | "]"
                        | ","
                        | ">"
                        | ">>"
                        | ">>>"
                        | "."
                        | ";"
                        | "="
                        | "::"
                        | "..."
                        | "@"
                        | "&"
                        | "?"
                        | ":"
                        | ">="
                        | "=="
                        | "!="
                        | "->"
                        | "extends"
                        | "implements"
                        | "throws"
                )
        }
    }
}

fn is_control_keyword(word: &str) -> bool {
    matches!(
        word,
        "if" | "for" | "while" | "switch" | "catch" | "synchronized" | "try"
    )
}

fn is_binary_operator(op: &str) -> bool {
    matches!(
        op,
        "=" | "+="
            | "-="
            | "*="
            | "/="
            | "%="
            | "&="
            | "|="
            | "^="
            | "<<="
            | ">>="
            | ">>>="
            | "+"
            | "-"
            | "*"
            | "/"
            | "%"
            | "&"
            | "|"
            | "^"
            | "<<"
            | ">>"
            | ">>>"
            | "<="
            | ">="
            | "=="
            | "!="
            | "&&"
            | "||"
            | "->"
    )
}

fn unary_at(tokens: &[Token], index: usize) -> bool {
    let Some(token) = tokens.get(index) else {
        return false;
    };
    let text = token.text.as_str();
    if !matches!(text, "+" | "-" | "++" | "--" | "!" | "~") {
        return false;
    }
    if matches!(text, "!" | "~") {
        return true;
    }
    let prev = index.checked_sub(1).and_then(|i| tokens.get(i));
    if matches!(text, "++" | "--") {
        return match prev {
            None => true,
            Some(prev) => {
                !(prev.kind.is_word() || matches!(prev.text.as_str(), ")" | "]" | "++" | "--"))
            }
        };
    }
    match prev {
        None => true,
        Some(prev) => {
            (prev.kind == Kind::Op && !matches!(prev.text.as_str(), ")" | "]" | "++" | "--"))
                || (prev.kind == Kind::Word
                    && matches!(
                        prev.text.as_str(),
                        "return" | "throw" | "case" | "yield" | "assert" | "else" | "do"
                    ))
        }
    }
}

fn case_label_active(tokens: &[Token], index: usize) -> bool {
    let mut i = index;
    while i > 0 {
        i -= 1;
        let text = tokens[i].text.as_str();
        if matches!(text, "case" | "default") {
            return true;
        }
        if matches!(text, ";" | "{" | "}" | ":" | "->") {
            return false;
        }
    }
    false
}

fn in_for_parens(tokens: &[Token], index: usize) -> bool {
    let mut depth = 0usize;
    let mut i = index;
    while i > 0 {
        i -= 1;
        match tokens[i].text.as_str() {
            ")" => depth += 1,
            "(" => {
                if depth == 0 {
                    return i > 0 && tokens[i - 1].text == "for";
                }
                depth -= 1;
            }
            ";" if depth == 0 => return false,
            _ => {}
        }
    }
    false
}

fn is_label_colon(tokens: &[Token], index: usize) -> bool {
    let Some(prev) = index.checked_sub(1).and_then(|i| tokens.get(i)) else {
        return false;
    };
    if prev.kind != Kind::Word {
        return false;
    }
    match index.checked_sub(2).and_then(|i| tokens.get(i)) {
        None => true,
        Some(before) => matches!(before.text.as_str(), "{" | "}" | ";" | ":"),
    }
}

fn next_brace_is_inline(tokens: &[Token], index: usize) -> bool {
    tokens
        .get(index + 1)
        .is_some_and(|next| next.text == "}" && next.kind == Kind::Op)
}

fn brace_body_has_newline(source: &str, tokens: &[Token], open: usize) -> bool {
    let mut depth = 0usize;
    let mut i = open;
    while i < tokens.len() {
        let text = tokens[i].text.as_str();
        if text == "{" {
            depth += 1;
        } else if text == "}" {
            depth -= 1;
            if depth == 0 {
                return i > open + 1 && gap_between(source, tokens, i).0 > 0;
            }
        }
        if i > open && gap_between(source, tokens, i).0 > 0 {
            return true;
        }
        i += 1;
    }
    true
}

impl<'a> State<'a> {
    fn new(source: &'a str, tokens: &'a [Token], options: &'a FormatOptions) -> Self {
        let generic_opens = (0..tokens.len())
            .map(|index| generic_open_at(tokens, index))
            .collect();
        Self {
            source,
            tokens,
            options,
            lines: Vec::new(),
            depth: 0,
            parens: Vec::new(),
            bracket_depth: 0,
            generics: Vec::new(),
            ternary: vec![0],
            braces: Vec::new(),
            extra_switch: 0,
            switch_open: 0,
            pending_break: false,
            pending_blank: false,
            prev_ended_operator: false,
            prev_closed_explicit_angle: false,
            generic_opens,
        }
    }

    fn continuation_for_line(&self) -> usize {
        if !self.parens.is_empty() || self.bracket_depth > 0 || self.prev_ended_operator {
            1
        } else {
            0
        }
    }

    fn effective_depth(&self, line_starts_with_case: bool) -> usize {
        if !line_starts_with_case
            && self.extra_switch > 0
            && self
                .braces
                .last()
                .is_some_and(|brace| brace.kind == BraceKind::Switch)
        {
            self.depth + 1
        } else {
            self.depth
        }
    }

    fn start_line(&mut self, blank: bool, line_starts_with_case: bool) {
        if self.pending_break
            || self.lines.is_empty()
            || !self.lines.last().unwrap().fragments.is_empty()
        {
            let depth = self.effective_depth(line_starts_with_case);
            let continuation = self.continuation_for_line();
            self.lines.push(BuildLine {
                depth,
                continuation,
                blank,
                fragments: Vec::new(),
            });
        } else {
            let line = self.lines.last_mut().unwrap();
            line.blank |= blank;
        }
        self.pending_break = false;
        self.pending_blank = false;
    }

    fn ends_current_line(&self) -> bool {
        self.lines
            .last()
            .is_some_and(|line| !line.fragments.is_empty())
    }

    fn run(&mut self) {
        let count = self.tokens.len();
        let mut last_word: Option<String> = None;
        let mut switch_header = false;
        let mut just_closed_paren: Option<ParenKind> = None;
        let mut do_pending = false;
        let mut line_base_depth = 0usize;
        let mut statement_began_with_do = false;
        for index in 0..count {
            let token_kind = self.tokens[index].kind;
            let text_owned = self.tokens[index].text.clone();
            let text = text_owned.as_str();
            let (newlines, _) = gap_between(self.source, self.tokens, index);
            let prev_text_owned = if index > 0 {
                self.tokens[index - 1].text.clone()
            } else {
                String::new()
            };
            let prev_text = prev_text_owned.as_str();
            let prev_kind = if index > 0 {
                Some(self.tokens[index - 1].kind)
            } else {
                None
            };
            let next_text_owned = if index + 1 < count {
                self.tokens[index + 1].text.clone()
            } else {
                String::new()
            };
            let next_text = next_text_owned.as_str();
            let in_parens = !self.parens.is_empty();
            let starts_with_case = matches!(text, "case" | "default") && self.switch_open > 0;

            if index == 0 {
                self.start_line(false, false);
                line_base_depth = self.depth;
            } else {
                let mut brk = false;
                let mut blank = newlines >= 2;
                if self.pending_break {
                    brk = true;
                }
                if newlines > 0 {
                    brk = true;
                }
                // Attach tokens that never begin a line.
                if matches!(text, ";" | "," | ")" | "]" | "::" | ">") {
                    brk = false;
                }
                if text == ")" && prev_text == "(" && self.pending_break && newlines > 0 {
                    brk = true;
                }
                if text == "." && newlines == 0 {
                    brk = false;
                }
                if token_kind.is_comment() && newlines == 0 && self.ends_current_line() {
                    brk = false;
                    self.pending_break = false;
                }
                if text == "}" {
                    if let Some(brace) = self.braces.last() {
                        if brace.inline {
                            brk = false;
                        }
                    }
                }
                if text == "{" && !matches!(prev_text, ";" | "{" | "}") {
                    brk = false;
                }
                if matches!(text, "else" | "catch" | "finally") && prev_text == "}" {
                    brk = false;
                }
                if text == "while" && prev_text == "}" && do_pending {
                    brk = false;
                }
                if prev_text == "}" && matches!(text, ";" | "," | ")" | "]" | "." | "(") {
                    brk = false;
                }
                if prev_text == "." || prev_text == "@" && token_kind.is_word() {
                    if prev_text == "@" {
                        brk = false;
                    }
                }
                if text == "("
                    && prev_kind == Some(Kind::Word)
                    && !is_control_keyword(prev_text)
                    && !matches!(prev_text, "return" | "throw" | "assert")
                {
                    brk = false;
                }
                if token_kind == Kind::BlockComment && newlines == 0 && !self.ends_current_line() {
                    brk = false;
                }
                if brk {
                    if text == "}" || matches!(text, "else" | "catch" | "finally") {
                        blank = blank && !self.ends_current_line();
                    }
                    self.pending_break = true;
                    let starts_continuation =
                        matches!(text, "." | "?" | ":" | "throws" | "extends" | "implements")
                            || (prev_text == "<" || prev_text == ",") && !self.generics.is_empty()
                            || (is_binary_operator(text)
                                && !matches!(text, "!" | "~" | "++" | "--"));
                    self.start_line(blank && !self.lines.is_empty(), starts_with_case);
                    if starts_continuation {
                        if let Some(line) = self.lines.last_mut() {
                            line.continuation = line.continuation.max(1);
                        }
                    }
                    line_base_depth = self.depth;
                } else if self.lines.is_empty() {
                    self.start_line(false, starts_with_case);
                    line_base_depth = self.depth;
                } else if self.lines.last().unwrap().fragments.is_empty() {
                    self.start_line(false, starts_with_case);
                    line_base_depth = self.depth;
                }
            }
            let _ = line_base_depth;

            // Depth adjustment for closing brace before placing it when it is the
            // first token of its line.
            let line_empty = self
                .lines
                .last()
                .is_some_and(|line| line.fragments.is_empty());
            if text == "}" && line_empty {
                // depth was already decremented when `}` was processed? We
                // decrement at processing time below; before rendering the line
                // indent of a `}` line we need one level less.
                let line = self.lines.last_mut().unwrap();
                line.depth = line.depth.saturating_sub(1);
            }

            // Spacing decision.
            let space = if self
                .lines
                .last()
                .is_some_and(|line| line.fragments.is_empty())
                || index == 0
            {
                false
            } else {
                self.space_before(index)
            };
            let breakable = self.is_breakable_token(index);
            if let Some(line) = self.lines.last_mut() {
                line.fragments.push(Fragment {
                    text: text_owned.clone(),
                    kind: token_kind,
                    space,
                    breakable,
                });
            }

            // ---- state updates ----
            let mut ended_operator = false;
            match text {
                "(" => {
                    let kind = if prev_kind == Some(Kind::Word) && prev_text == "switch" {
                        ParenKind::Switch
                    } else if prev_kind == Some(Kind::Word) && prev_text == "for" {
                        ParenKind::For
                    } else {
                        ParenKind::Other
                    };
                    if kind == ParenKind::Switch {
                        switch_header = true;
                    }
                    self.parens.push(kind);
                    self.ternary.push(0);
                    if next_text == ")" && gap_between(self.source, self.tokens, index + 1).0 > 0 {
                        self.pending_break = true;
                    }
                }
                ")" => {
                    just_closed_paren = self.parens.pop();
                    if just_closed_paren == Some(ParenKind::Switch) {
                        switch_header = true;
                    }
                    self.ternary.pop();
                    if self.ternary.is_empty() {
                        self.ternary.push(0);
                    }
                }
                "[" => self.bracket_depth += 1,
                "]" => self.bracket_depth = self.bracket_depth.saturating_sub(1),
                "{" => {
                    let is_array = matches!(prev_text, "=" | "(" | ",")
                        || self
                            .braces
                            .last()
                            .is_some_and(|brace| brace.kind == BraceKind::Array)
                        || (prev_text == "]" && index >= 2 && self.tokens[index - 2].text == "new");
                    let is_switch = switch_header
                        || (prev_text == ")" && just_closed_paren == Some(ParenKind::Switch));
                    let is_enum = last_word.as_deref() == Some("enum")
                        && !matches!(prev_text, "class" | "interface" | "record");
                    let inline = if is_array {
                        !brace_body_has_newline(self.source, self.tokens, index)
                    } else if is_enum {
                        next_brace_is_inline(self.tokens, index)
                            || !brace_body_has_newline(self.source, self.tokens, index)
                    } else {
                        next_brace_is_inline(self.tokens, index)
                    };
                    let kind = if is_array {
                        BraceKind::Array
                    } else if is_enum {
                        BraceKind::Enum
                    } else if is_switch {
                        BraceKind::Switch
                    } else {
                        BraceKind::Block
                    };
                    let do_body = statement_began_with_do;
                    if is_switch {
                        self.switch_open += 1;
                    }
                    self.braces.push(Brace {
                        kind,
                        inline,
                        do_body,
                    });
                    switch_header = false;
                    just_closed_paren = None;
                    do_pending = false;
                    statement_began_with_do = false;
                    if kind == BraceKind::Switch {
                        self.extra_switch = 0;
                    }
                    if !inline && !is_array {
                        self.pending_break = true;
                        if newlines >= 2 {
                            self.pending_blank = true;
                        }
                    } else if is_array && newlines > 0 {
                        self.pending_break = true;
                    }
                    self.depth += 1;
                }
                "}" => {
                    self.depth = self.depth.saturating_sub(1);
                    let brace = self.braces.pop();
                    if let Some(brace) = &brace {
                        if brace.kind == BraceKind::Switch {
                            self.switch_open = self.switch_open.saturating_sub(1);
                            self.extra_switch = 0;
                        }
                        if brace.do_body {
                            do_pending = true;
                        }
                    }
                    if !brace.as_ref().is_some_and(|b| b.inline) {
                        let after = next_text;
                        if matches!(
                            after,
                            ";" | "," | ")" | "]" | "." | "(" | "else" | "catch" | "finally"
                        ) || (after == "while" && do_pending)
                        {
                        } else if brace.as_ref().is_some_and(|b| b.kind == BraceKind::Array) {
                        } else {
                            self.pending_break = true;
                        }
                    }
                }
                ";" => {
                    if !in_parens {
                        self.pending_break = true;
                        statement_began_with_do = false;
                    }
                    just_closed_paren = None;
                }
                "," => {}
                ":" => {
                    let in_for = self.parens.last() == Some(&ParenKind::For);
                    let in_ternary = self.ternary.last().copied().unwrap_or(0) > 0;
                    if in_ternary {
                        if let Some(last) = self.ternary.last_mut() {
                            *last = last.saturating_sub(1);
                        }
                    } else if in_for {
                    } else if self
                        .braces
                        .last()
                        .is_some_and(|b| b.kind == BraceKind::Switch)
                        && case_label_active(self.tokens, index)
                    {
                        self.extra_switch = 1;
                        self.pending_break = true;
                    } else {
                        self.pending_break = newlines > 0;
                    }
                }
                "?" => {
                    if self.generics.is_empty() {
                        if let Some(last) = self.ternary.last_mut() {
                            *last += 1;
                        }
                        ended_operator = true;
                    }
                }
                "->" => ended_operator = true,
                _ => {}
            }
            if token_kind == Kind::LineComment {
                self.pending_break = true;
            }
            if token_kind == Kind::BlockComment && text.contains('\n') {
                self.pending_break = true;
            }
            if token_kind == Kind::Word {
                if matches!(text, "case" | "default") && self.extra_switch > 0 {
                    self.extra_switch = 0;
                }
                if text == "do" {
                    statement_began_with_do = true;
                }
                if matches!(text, "class" | "interface" | "enum" | "record") {
                    last_word = Some(text.to_owned());
                } else if !matches!(text, "extends" | "implements" | "permits") {
                    last_word = Some(text.to_owned());
                }
            }
            if token_kind == Kind::Op {
                if is_binary_operator(text)
                    && !matches!(text, "!")
                    && !(matches!(text, "+" | "-" | "++" | "--") && unary_at(self.tokens, index))
                {
                    ended_operator = true;
                }
                if text == "<" && self.generic_opens[index] {
                    self.generics.push(prev_text == ".");
                } else if text == ">" && !self.generics.is_empty() {
                    let explicit = self.generics.pop().unwrap_or(false);
                    self.prev_closed_explicit_angle = explicit;
                    ended_operator = false;
                } else if matches!(text, ">>" | ">>>") && !self.generics.is_empty() {
                    let count = text.len();
                    let mut explicit = false;
                    for _ in 0..count {
                        if let Some(value) = self.generics.pop() {
                            explicit = value;
                        }
                    }
                    self.prev_closed_explicit_angle = explicit;
                    ended_operator = false;
                } else if text != ">" && !matches!(text, ">>" | ">>>") {
                    self.prev_closed_explicit_angle = false;
                }
            }
            if !matches!(text, ">" | ">>" | ">>>") {
                // keep the explicit flag until the next token after a closer
            }
            self.prev_ended_operator = ended_operator;
            // clear statement do flag when a statement ended without a body
            if text == ";" {
                statement_began_with_do = false;
            }
        }
    }

    fn is_breakable_token(&self, index: usize) -> bool {
        let token = &self.tokens[index];
        let text = token.text.as_str();
        if matches!(
            text,
            "." | "?"
                | ":"
                | "throws"
                | "extends"
                | "implements"
                | "&&"
                | "||"
                | "->"
                | "+"
                | "-"
                | "*"
                | "/"
                | "%"
                | "|"
                | "&"
                | "^"
                | "<="
                | ">="
                | "=="
                | "!="
                | "<<"
                | ">>"
                | ">>>"
                | "="
                | "+="
                | "-="
                | "*="
                | "/="
                | "%="
                | "&="
                | "|="
                | "^="
        ) {
            return true;
        }
        if text == "<" && self.generic_opens[index] {
            return true;
        }
        if index > 0 && self.tokens[index - 1].text == "," {
            return true;
        }
        false
    }

    fn space_before(&self, index: usize) -> bool {
        let tokens = self.tokens;
        let token = &tokens[index];
        let text = token.text.as_str();
        let prev = &tokens[index - 1];
        let prev_text = prev.text.as_str();
        let prev_prev_text = index
            .checked_sub(2)
            .and_then(|i| tokens.get(i))
            .map(|t| t.text.as_str())
            .unwrap_or("");

        if token.kind.is_comment() {
            return !matches!(prev_text, "(" | "[" | "." | "@") || prev.kind == Kind::LineComment;
        }
        if prev.kind.is_comment() {
            return !prev.text.ends_with('\n');
        }
        if prev_text == "," {
            return true;
        }
        if prev_text == ";" {
            if !matches!(text, ";" | ")") {
                return true;
            }
            if text == ")" && index >= 2 && !matches!(tokens[index - 2].text.as_str(), "(" | ";") {
                return true;
            }
        }
        // Closers and tight punctuation.
        if text == "[" {
            return index >= 2 && tokens[index - 2].text == "@";
        }
        if matches!(text, ")" | "]" | ";" | "," | "." | "::" | "...") {
            return false;
        }
        if matches!(prev_text, "(" | "[" | "." | "::" | "@") {
            return false;
        }
        if text == "(" {
            return matches!(
                prev_text,
                "if" | "for"
                    | "while"
                    | "switch"
                    | "catch"
                    | "synchronized"
                    | "try"
                    | "return"
                    | "throw"
                    | "assert"
                    | "?"
            ) || is_binary_operator(prev_text)
                || matches!(prev_text, "=" | "->" | ":" | "==" | "!=");
        }
        if text == "{" {
            return !matches!(prev_text, "(" | "[" | "{" | "," | "@");
        }
        if text == "}" {
            return false;
        }
        if prev_text == "{" {
            return false;
        }
        if text == "@" {
            return !matches!(prev_text, "(" | "[" | "." | "@" | "<");
        }
        if prev_text == "," {
            return true;
        }
        if matches!(text, "++" | "--") {
            if unary_at(tokens, index)
                && prev.kind == Kind::Word
                && matches!(prev_text, "return" | "throw" | "case" | "yield" | "assert")
            {
                return true;
            }
            return false;
        }
        if matches!(prev_text, "++" | "--")
            && !(is_binary_operator(text) || text == "?" || text == ":" || text == "->")
            && !unary_at(tokens, index - 1)
        {
            return true;
        }
        if matches!(text, "!" | "~") {
            return !matches!(prev_text, "(" | "[" | "." | "::" | "{" | "!" | "~");
        }
        if matches!(prev_text, "!" | "~") {
            return false;
        }
        // Unary +/- and prefix ++/--.
        if matches!(text, "+" | "-") && unary_at(tokens, index) {
            return matches!(
                prev_text,
                "return" | "throw" | "case" | "yield" | "assert" | "else" | "?"
            ) || prev_text == "="
                || is_binary_operator(prev_text);
        }
        if matches!(prev_text, "+" | "-") && unary_at(tokens, index - 1) {
            return false;
        }
        // Generic angles.
        let cur_generic_open = text == "<" && self.generic_opens[index];
        let cur_generic_close = matches!(text, ">" | ">>" | ">>>")
            && !self.generics.is_empty()
            && self.generics.len() + 1 >= text.len();
        let prev_generic_open = prev_text == "<" && self.generic_opens[index - 1];
        let prev_generic_close = matches!(prev_text, ">" | ">>" | ">>>")
            && (!self.generics.is_empty()
                || prev_prev_text == "<"
                || (index >= 2 && self.generic_opens[index - 2])
                || (index >= 3 && self.generic_opens[index - 3])
                || self.prev_closed_explicit_angle);
        if cur_generic_open {
            return matches!(
                prev_text,
                "public"
                    | "private"
                    | "protected"
                    | "static"
                    | "final"
                    | "abstract"
                    | "default"
                    | "synchronized"
                    | "native"
                    | "strictfp"
                    | "class"
                    | "interface"
                    | "record"
                    | "new"
                    | "extends"
                    | "implements"
            );
        }
        if prev_generic_open {
            return false;
        }
        if cur_generic_close {
            return false;
        }
        if text == "?" && !self.generics.is_empty() {
            return false;
        }
        if prev_text == "?" {
            if !self.generics.is_empty() {
                return matches!(text, "extends" | "super");
            }
            return true;
        }
        if self.prev_closed_explicit_angle
            && matches!(prev_text, ">" | ">>" | ">>>")
            && token.kind == Kind::Word
        {
            return false;
        }
        if prev_generic_close {
            if matches!(text, "(" | "[" | "." | ")" | "]" | "," | ";" | "::") {
                return false;
            }
            if self.prev_closed_explicit_angle && token.kind == Kind::Word {
                return false;
            }
            return true;
        }
        // Ternary and other colons.
        if text == ":" {
            let ternary = self.ternary.last().copied().unwrap_or(0) > 0;
            if ternary || in_for_parens(tokens, index) {
                return true;
            }
            if is_label_colon(tokens, index)
                || prev_text == "default"
                || case_label_active(tokens, index)
            {
                return false;
            }
            return true;
        }
        if prev_text == ":" {
            return true;
        }
        if text == "?" {
            return true;
        }
        if prev_text == "..." {
            return true;
        }
        if text == "*" && prev_text == "." && next_is_semicolon(tokens, index) {
            return false;
        }
        if prev_text == "*" && prev_prev_text == "." {
            return false;
        }
        // Binary operators and assignments take spaces around them.
        let cur_binary =
            is_binary_operator(text) || matches!(text, "<" | ">" | "<<" | ">>" | ">>>" | "?");
        if cur_binary {
            return true;
        }
        let prev_binary =
            is_binary_operator(prev_text) || matches!(prev_text, "<" | ">" | "<<" | ">>" | ">>>");
        if prev_binary && !(matches!(prev_text, "+" | "-") && unary_at(tokens, index - 1)) {
            return true;
        }
        if text == "->" || prev_text == "->" {
            return true;
        }
        if prev_text == "@" {
            return false;
        }
        let word_like = |kind: Kind| {
            matches!(
                kind,
                Kind::Word | Kind::Number | Kind::String | Kind::Char | Kind::TextBlock
            )
        };
        if word_like(prev.kind) && word_like(token.kind) {
            return true;
        }
        if matches!(prev_text, ")" | "]" | "}") && word_like(token.kind) {
            return true;
        }
        if matches!(prev_text, ")" | "]" | ">")
            && matches!(
                token.kind,
                Kind::Number | Kind::String | Kind::Char | Kind::TextBlock
            )
        {
            return true;
        }
        if prev_text == "}" && word_like(token.kind) {
            return true;
        }
        if prev_text == "]" && word_like(token.kind) {
            return true;
        }
        if matches!(prev_text, ">" | ">>" | ">>>") && word_like(token.kind) {
            return true;
        }
        if prev_text == "..." {
            return true;
        }
        false
    }

    fn render(&self) -> String {
        let newline = if self.source.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        let mut lines: Vec<String> = Vec::new();
        for line in &self.lines {
            if line.fragments.is_empty() {
                continue;
            }
            if line.blank && !lines.is_empty() && !lines.last().is_some_and(|last| last.is_empty())
            {
                lines.push(String::new());
            }
            let base = base_prefix(self.options, line.depth);
            let continuation = continuation_prefix(self.options, line.continuation);
            let prefix = format!("{base}{continuation}");
            let rendered = render_fragments(&line.fragments);
            let max = self.options.right_margin;
            let has_multiline = line
                .fragments
                .iter()
                .any(|f| f.kind == Kind::TextBlock || f.text.contains('\n'));
            if display_width(&prefix) + display_width(&rendered) <= max
                || has_multiline
                || line
                    .fragments
                    .iter()
                    .all(|f| f.breakable == false && !f.text.starts_with(' '))
                    && !rendered.contains(' ')
                || !line.fragments.iter().any(|f| f.breakable)
            {
                lines.push(format!("{prefix}{rendered}"));
            } else {
                for wrapped in
                    wrap_fragments(&line.fragments, &base, line.continuation, self.options, max)
                {
                    lines.push(wrapped);
                }
            }
        }
        while lines.first().is_some_and(|line| line.is_empty()) {
            lines.remove(0);
        }
        while lines.last().is_some_and(|line| line.is_empty()) {
            lines.pop();
        }
        let mut out = lines.join(newline);
        out.push_str(newline);
        out
    }
}

fn next_is_semicolon(tokens: &[Token], index: usize) -> bool {
    tokens.get(index + 1).is_some_and(|token| token.text == ";")
}

fn base_prefix(options: &FormatOptions, depth: usize) -> String {
    if options.use_tabs {
        "\t".repeat(depth)
    } else {
        " ".repeat(depth * options.indent_size)
    }
}

fn continuation_prefix(options: &FormatOptions, units: usize) -> String {
    if units == 0 {
        return String::new();
    }
    let width = units * options.continuation_indent;
    if options.use_tabs {
        let tab = options.tab_size.max(1);
        format!("{}{}", "\t".repeat(width / tab), " ".repeat(width % tab))
    } else {
        " ".repeat(width)
    }
}

fn display_width(text: &str) -> usize {
    text.chars().count()
}

fn render_fragment_refs(fragments: &[&Fragment]) -> String {
    let mut out = String::new();
    for fragment in fragments {
        if fragment.space && !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&fragment.text);
    }
    out
}

fn render_fragments(fragments: &[Fragment]) -> String {
    let mut out = String::new();
    for fragment in fragments {
        if fragment.space && !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&fragment.text);
    }
    out
}

fn wrap_fragments(
    fragments: &[Fragment],
    base: &str,
    continuation_units: usize,
    options: &FormatOptions,
    max: usize,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut current_text = String::new();
    let mut current: Vec<&Fragment> = Vec::new();
    let emit = |out: &mut Vec<String>,
                text: &str,
                base: &str,
                continuation_units: usize,
                wrapped: bool| {
        let units = if wrapped {
            continuation_units.max(1)
        } else {
            continuation_units
        };
        let prefix = format!("{}{}", base, continuation_prefix(options, units));
        out.push(format!("{prefix}{text}"));
    };
    let mut wrapped_line = false;
    for fragment in fragments {
        let piece = if fragment.space && !current_text.is_empty() && !current.is_empty() {
            format!(" {}", fragment.text)
        } else {
            fragment.text.clone()
        };
        let units = if wrapped_line {
            continuation_units.max(1)
        } else {
            continuation_units
        };
        let prefix_width = display_width(base) + units * options.continuation_indent;
        if !current.is_empty()
            && prefix_width + display_width(&current_text) + display_width(&piece) > max
        {
            if fragment.breakable {
                emit(
                    &mut out,
                    &current_text,
                    base,
                    continuation_units,
                    wrapped_line,
                );
                current.clear();
                current_text.clear();
                wrapped_line = true;
            } else if let Some(at) = current
                .iter()
                .enumerate()
                .rev()
                .skip(1)
                .find(|(_, f)| f.breakable)
                .map(|(idx, _)| idx)
            {
                let tail: Vec<&Fragment> = current.split_off(at);
                let tail_text = render_fragment_refs(&tail);
                emit(
                    &mut out,
                    &current_text,
                    base,
                    continuation_units,
                    wrapped_line,
                );
                current = tail;
                current_text = tail_text;
                wrapped_line = true;
            } else {
                emit(
                    &mut out,
                    &current_text,
                    base,
                    continuation_units,
                    wrapped_line,
                );
                current.clear();
                current_text.clear();
                wrapped_line = true;
            }
        }
        if current.is_empty() {
            current_text = fragment.text.clone();
        } else {
            if fragment.space {
                current_text.push(' ');
            }
            current_text.push_str(&fragment.text);
        }
        current.push(fragment);
    }
    if !current.is_empty() {
        emit(
            &mut out,
            &current_text,
            base,
            continuation_units,
            wrapped_line,
        );
    }
    out
}

#[allow(dead_code)]
pub fn format_document(text: &str) -> String {
    format_with_options(text, &FormatOptions::default())
}

pub fn format_with_options(source: &str, options: &FormatOptions) -> String {
    if source.trim().is_empty() {
        return if source.is_empty() {
            String::new()
        } else {
            let newline = if source.contains("\r\n") {
                "\r\n"
            } else {
                "\n"
            };
            newline.to_owned()
        };
    }
    let tokens = lex(source);
    if tokens.is_empty() {
        return String::new();
    }
    let render_once = |text: &str| {
        let tokens = lex(text);
        let mut state = State::new(text, &tokens, options);
        state.run();
        state.render()
    };
    let mut current = render_once(source);
    // A second pass must change nothing. Running to a fixpoint here keeps the
    // answer idempotent even for layouts where a first wrap creates a new break
    // opportunity; an unstable layout is left untouched.
    for _ in 0..4 {
        let next = render_once(&current);
        if next == current {
            let after = lex(&current);
            if signature(&tokens) != signature(&after) {
                return source.to_owned();
            }
            return current;
        }
        current = next;
    }
    source.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_simple_indentation_and_idempotent() {
        let source = "package demo;\nclass A {\nvoid f() {\nint x = 1;\n}\n}\n";
        let formatted = format_document(source);
        assert_eq!(
            formatted,
            "package demo;\nclass A {\n    void f() {\n        int x = 1;\n    }\n}\n"
        );
        assert_eq!(format_document(&formatted), formatted);
    }

    #[test]
    fn preserves_strings_comments_and_text_blocks() {
        let source = "class A {\nString s = \"{ not a brace\"; // }\nString t = \"\"\"\n  {keep}\n  trailing   \n\"\"\";\n/*\n {block}\n*/\nvoid f() {}\n}\n";
        let formatted = format_document(source);
        assert!(
            formatted.contains("String s = \"{ not a brace\"; // }"),
            "{formatted}"
        );
        assert!(
            formatted.contains("\"\"\"\n  {keep}\n  trailing   \n\"\"\""),
            "{formatted}"
        );
        assert!(formatted.contains("/*\n {block}\n*/"), "{formatted}");
        assert_eq!(format_document(&formatted), formatted);
    }

    #[test]
    fn handles_braces_inside_literals() {
        let source = "class T {\n    char c = '}'; String s = \"{{\"; void m() { if (true) { int x = 1; } }\n}\n";
        let formatted = format_document(source);
        assert!(formatted.contains("char c = '}';"), "{formatted}");
        assert!(formatted.contains("String s = \"{{\";"), "{formatted}");
        assert!(
            formatted.contains("if (true) {\n            int x = 1;\n        }"),
            "{formatted}"
        );
        assert_eq!(format_document(&formatted), formatted);
    }

    #[test]
    fn formats_demo_fixture_idempotently() {
        let text = include_str!("../fixtures/demo/src/main/java/demo/Main.java");
        let formatted = format_document(text);
        assert!(
            formatted.contains("private final String greeting = \"hello\";"),
            "{formatted}"
        );
        assert!(formatted.contains("Main app = new Main();"), "{formatted}");
        assert_eq!(format_document(&formatted), formatted);
    }

    #[test]
    fn collapses_blank_lines_and_trims_trailing() {
        let source = "class A {   \n\n\n\n    int x;   \n}\n";
        let formatted = format_document(source);
        assert_eq!(formatted, "class A {\n\n    int x;\n}\n");
    }

    #[test]
    fn options_are_applied() {
        let source = "class A {\nvoid f() {\nint x=1+2;\n}\n}\n";
        let options = FormatOptions {
            indent_size: 2,
            continuation_indent: 4,
            tab_size: 2,
            use_tabs: false,
            right_margin: 80,
        };
        let formatted = format_with_options(source, &options);
        assert_eq!(
            formatted,
            "class A {\n  void f() {\n    int x = 1 + 2;\n  }\n}\n"
        );
        assert_eq!(format_with_options(&formatted, &options), formatted);
    }

    #[test]
    fn formats_switch_records_and_lambdas() {
        let source = "record Point(int x,int y){}\nclass A{\nvoid f(int n){\nswitch(n){\ncase 1:\nSystem.out.println(1);\nbreak;\ndefault -> System.out.println(2);\n}\nvar list=java.util.List.of(1,2);\nlist.forEach(x->System.out.println(x));\n}\n}\n";
        let formatted = format_document(source);
        assert!(
            formatted.contains("record Point(int x, int y) {}"),
            "{formatted}"
        );
        assert_eq!(format_document(&formatted), formatted);
    }

    #[test]
    #[ignore]
    fn corpus_check() {
        let roots = std::env::var("ARRO_FORMAT_CHECK").unwrap_or_default();
        let mut files = 0usize;
        let mut changed_files = 0usize;
        let mut changed_lines = 0usize;
        let mut total_lines = 0usize;
        let mut failures = 0usize;
        let mut differences: Vec<(usize, String)> = Vec::new();
        let mut stack: Vec<std::path::PathBuf> = roots
            .split(';')
            .filter(|part| !part.is_empty())
            .map(std::path::PathBuf::from)
            .collect();
        while let Some(path) = stack.pop() {
            if path.is_file() {
                if path.extension().and_then(|e| e.to_str()) != Some("java") {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                files += 1;
                total_lines += text.lines().count();
                let mut options = FormatOptions::default();
                let mut dir = path.parent();
                while let Some(current) = dir {
                    if current.join(".editorconfig").is_file() {
                        options = read_project_options(current);
                        break;
                    }
                    if current.join(".git").exists() {
                        break;
                    }
                    dir = current.parent();
                }
                if let Ok(value) = std::env::var("ARRO_FORMAT_INDENT") {
                    if let Ok(size) = value.parse() {
                        options.indent_size = size;
                    }
                }
                if let Ok(value) = std::env::var("ARRO_FORMAT_CONTINUATION") {
                    if let Ok(size) = value.parse() {
                        options.continuation_indent = size;
                    }
                }
                if let Ok(value) = std::env::var("ARRO_FORMAT_MARGIN") {
                    if let Ok(size) = value.parse() {
                        options.right_margin = size;
                    }
                }
                let formatted = format_with_options(&text, &options);
                let before = lex(&text);
                let after = lex(&formatted);
                if signature(&before) != signature(&after) {
                    eprintln!("TOKEN CHANGE: {}", path.display());
                    failures += 1;
                    continue;
                }
                let again = format_with_options(&formatted, &options);
                if again != formatted {
                    eprintln!("NOT IDEMPOTENT: {}", path.display());
                    let first: Vec<&str> = formatted.lines().collect();
                    let second: Vec<&str> = again.lines().collect();
                    for (line, (a, b)) in first.iter().zip(second.iter()).enumerate() {
                        if a != b {
                            eprintln!(
                                "  line {line}: {a:?}
          {b:?}"
                            );
                            break;
                        }
                    }
                    if first.len() != second.len() {
                        eprintln!("  lines {} -> {}", first.len(), second.len());
                    }
                    failures += 1;
                }
                if formatted != text {
                    if let Ok(needle) = std::env::var("ARRO_FORMAT_DIFF")
                        && path.to_string_lossy().contains(&needle)
                    {
                        let before_lines: Vec<&str> = text.lines().collect();
                        let after_lines: Vec<&str> = formatted.lines().collect();
                        let max = before_lines.len().max(after_lines.len());
                        let mut shown = 0usize;
                        for i in 0..max {
                            let b = before_lines.get(i).copied().unwrap_or("");
                            let a = after_lines.get(i).copied().unwrap_or("");
                            if b != a {
                                eprintln!(
                                    "--- {i}: {b}
+++ {i}: {a}"
                                );
                                shown += 1;
                                if shown >= 120 {
                                    break;
                                }
                            }
                        }
                    }
                    changed_files += 1;
                    let before_lines: Vec<&str> = text.lines().collect();
                    let after_lines: Vec<&str> = formatted.lines().collect();
                    let max = before_lines.len().max(after_lines.len());
                    let mut diff = 0usize;
                    for i in 0..max {
                        if before_lines.get(i) != after_lines.get(i) {
                            diff += 1;
                        }
                    }
                    changed_lines += diff;
                    differences.push((diff, format!("{}", path.display())));
                }
            } else if path.is_dir() {
                if let Ok(entries) = std::fs::read_dir(&path) {
                    for entry in entries.flatten() {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        if matches!(name.as_str(), ".git" | "target" | "build") {
                            continue;
                        }
                        stack.push(entry.path());
                    }
                }
            }
        }
        differences.sort_by_key(|entry| std::cmp::Reverse(entry.0));
        for (diff, path) in differences.iter().take(12) {
            eprintln!("{diff:6} {path}");
        }
        eprintln!(
            "files={files} total_lines={total_lines} changed_files={changed_files} changed_lines={changed_lines} failures={failures}"
        );
        assert_eq!(failures, 0);
    }

    #[test]
    fn wraps_long_lines_with_continuation_indent() {
        let source = "class A {\nvoid f() {\nint total = someLongMethodName(argumentOne, argumentTwo, argumentThree, argumentFour, argumentFive, argumentSix);\n}\n}\n";
        let options = FormatOptions {
            right_margin: 60,
            ..FormatOptions::default()
        };
        let formatted = format_with_options(source, &options);
        assert!(
            formatted.lines().all(|line| line.chars().count() <= 60),
            "{formatted}"
        );
        assert!(formatted.lines().count() > 5, "{formatted}");
        assert_eq!(format_with_options(&formatted, &options), formatted);
    }
}
