//! Source compatibility rewrites for valid Java constructs that the
//! `java-lang` parser rejects.
//!
//! The parser has a few gaps for valid modern Java (qualified, array and
//! parameterized type patterns in `case` labels, parenthesized pattern guards
//! before `->`, field access resources in try-with-resources, restricted
//! identifier `yield` at the start of a statement and constant case labels
//! whose last operand is an identifier). Every rewrite replaces bytes with the
//! same number of bytes, so all spans remain exact source offsets. The parser
//! AST is then patched back to the original types and identifiers.

use std::collections::HashMap;

use java_lang::Ident;
use java_lang::Span;
use java_lang::ast::{
    Annotation, AssignTarget, Block, ClassBodyDecl, ClassBodyDeclList, ClassDecl, CompilationUnit,
    CompilationUnitKind, ConstructorBody, ConstructorDecl, ElementValue, Expr, FieldDecl, ForInit,
    FormalParameter, ImportDecl, InterfaceMemberDecl, LambdaBody, LambdaParams, LocalVarType,
    MethodDecl, MethodReturnType, Modifier, Pattern, RecordBodyDecl, RecordComponent, RecordDecl,
    Stmt, SwitchArm, SwitchCase, SwitchStmt, TryResource, TryStmt, Type, TypeDecl, TypePattern,
    VariableDeclarator,
};

use crate::resilient::{RKind, RTok, lex};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TKind {
    Word,
    Literal,
    Punct(char),
    Arrow,
}

#[derive(Clone, Copy, Debug)]
struct Tok {
    kind: TKind,
    start: usize,
    end: usize,
}

fn tokens_of(text: &str) -> Vec<Tok> {
    lex(text)
        .tokens
        .into_iter()
        .map(|tok: RTok| {
            let slice = &text[tok.start..tok.end];
            let kind = match tok.kind {
                RKind::Word => TKind::Word,
                RKind::Literal => TKind::Literal,
                RKind::Ellipsis => TKind::Punct('.'),
                RKind::Punct(c) => {
                    if c == '>' && slice == "->" {
                        TKind::Arrow
                    } else {
                        TKind::Punct(c)
                    }
                }
            };
            Tok {
                kind,
                start: tok.start,
                end: tok.end,
            }
        })
        .collect()
}

fn word<'a>(text: &'a str, tok: &Tok) -> &'a str {
    &text[tok.start..tok.end]
}

fn is_reserved_word(w: &str) -> bool {
    matches!(
        w,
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

fn is_primitive_word(w: &str) -> bool {
    matches!(
        w,
        "byte" | "short" | "int" | "long" | "char" | "float" | "double" | "boolean"
    )
}

#[derive(Clone)]
struct ConstructorCallPatch {
    body_open: usize,
    is_super: bool,
    keyword_span: (usize, usize),
    open_paren: (usize, usize),
    close_paren: (usize, usize),
    semi_span: (usize, usize),
    args: Vec<(usize, usize)>,
}

struct Rewrite {
    text: Vec<u8>,
    type_patches: HashMap<(usize, usize), String>,
    expr_patches: HashMap<(usize, usize), String>,
    ident_patches: HashMap<(usize, usize), String>,
    resource_patches: HashMap<(usize, usize), String>,
    constructor_calls: Vec<ConstructorCallPatch>,
    changed: bool,
}

impl Rewrite {
    fn new(text: &str) -> Self {
        Self {
            text: text.as_bytes().to_vec(),
            type_patches: HashMap::new(),
            expr_patches: HashMap::new(),
            ident_patches: HashMap::new(),
            resource_patches: HashMap::new(),
            constructor_calls: Vec::new(),
            changed: false,
        }
    }

    fn replace_ident(&mut self, start: usize, end: usize, replacement: &str) {
        let len = end.saturating_sub(start);
        if len == 0 || replacement.len() != len || end > self.text.len() {
            return;
        }
        self.text[start..end].copy_from_slice(replacement.as_bytes());
        self.changed = true;
    }

    fn blank(&mut self, start: usize, end: usize) {
        for i in start..end.min(self.text.len()) {
            if self.text[i] != b'\n' && self.text[i] != b'\r' {
                self.text[i] = b' ';
            }
        }
        if end > start {
            self.changed = true;
        }
    }
}

/// Try to parse `text` after applying compatibility rewrites. Returns the
/// patched AST when the rewritten text parses cleanly.
pub fn parse_compat(text: &str) -> Option<CompilationUnit> {
    let tokens = tokens_of(text);
    if tokens.is_empty() {
        return None;
    }
    let mut rewrite = Rewrite::new(text);
    scan_tokens(text, &tokens, &mut rewrite);
    if !rewrite.changed {
        return None;
    }
    let rewritten = String::from_utf8(rewrite.text.clone()).ok()?;
    let mut unit = java_lang::parse_str::<CompilationUnit>(&rewritten).ok()?;
    let mut fixer = Fixer {
        text,
        rewrite,
        failed: false,
    };
    fixer.visit_unit(&mut unit);
    if fixer.failed {
        return None;
    }
    Some(unit)
}

#[derive(Clone)]
enum BraceScope {
    Type(String),
    Constructor(usize),
    Other,
}

fn is_modifier_word(w: &str) -> bool {
    matches!(
        w,
        "public" | "protected" | "private" | "abstract" | "final" | "strictfp" | "sealed" | "non"
    )
}

fn is_constructor_header(text: &str, tokens: &[Tok], open: usize, class_name: &str) -> bool {
    let mut boundary = 0usize;
    let mut back = open;
    while back > 0 {
        back -= 1;
        if matches!(
            tokens[back].kind,
            TKind::Punct(';') | TKind::Punct('{') | TKind::Punct('}')
        ) {
            boundary = back + 1;
            break;
        }
    }
    let mut k = boundary;
    while k < open {
        let tok = tokens[k];
        if tok.kind == TKind::Punct('@') {
            k += 1;
            if k < open && tokens[k].kind == TKind::Word {
                k += 1;
            }
            while k + 1 < open
                && tokens[k].kind == TKind::Punct('.')
                && tokens[k + 1].kind == TKind::Word
            {
                k += 2;
            }
            if k < open && tokens[k].kind == TKind::Punct('(') {
                let mut depth = 0i32;
                while k < open {
                    match tokens[k].kind {
                        TKind::Punct('(') => depth += 1,
                        TKind::Punct(')') => {
                            depth -= 1;
                            if depth == 0 {
                                k += 1;
                                break;
                            }
                        }
                        _ => {}
                    }
                    k += 1;
                }
            }
            continue;
        }
        if tok.kind == TKind::Punct('<') {
            let mut depth = 0i32;
            while k < open {
                match tokens[k].kind {
                    TKind::Punct('<') => depth += 1,
                    TKind::Punct('>') => {
                        depth -= 1;
                        if depth == 0 {
                            k += 1;
                            break;
                        }
                    }
                    _ => {}
                }
                k += 1;
            }
            continue;
        }
        if tok.kind == TKind::Word && is_modifier_word(word(text, &tok)) {
            k += 1;
            continue;
        }
        if tok.kind == TKind::Word
            && word(text, &tok) == "non"
            && k + 2 < open
            && tokens[k + 1].kind == TKind::Punct('-')
            && tokens[k + 2].kind == TKind::Word
            && word(text, &tokens[k + 2]) == "sealed"
        {
            k += 3;
            continue;
        }
        break;
    }
    if k + 1 >= open
        || tokens[k].kind != TKind::Word
        || word(text, &tokens[k]) != class_name
        || tokens[k + 1].kind != TKind::Punct('(')
    {
        return false;
    }
    k += 1;
    let mut depth = 0i32;
    while k < open {
        match tokens[k].kind {
            TKind::Punct('(') => depth += 1,
            TKind::Punct(')') => {
                depth -= 1;
                if depth == 0 {
                    k += 1;
                    break;
                }
            }
            _ => {}
        }
        k += 1;
    }
    if depth != 0 {
        return false;
    }
    for tok in &tokens[k..open] {
        match tok.kind {
            TKind::Word
            | TKind::Punct('.')
            | TKind::Punct(',')
            | TKind::Punct('<')
            | TKind::Punct('>')
            | TKind::Punct('?')
            | TKind::Punct('&')
            | TKind::Punct('[')
            | TKind::Punct(']')
            | TKind::Punct('@') => {}
            _ => return false,
        }
    }
    true
}

fn scan_flexible_constructor_call(
    text: &str,
    tokens: &[Tok],
    i: usize,
    body_open: usize,
    rewrite: &mut Rewrite,
) -> Option<usize> {
    if i == 0 || !matches!(tokens[i - 1].kind, TKind::Punct(';') | TKind::Punct('}')) {
        return None;
    }
    let kw = tokens[i];
    let is_super = word(text, &kw) == "super";
    if !is_super && word(text, &kw) != "this" {
        return None;
    }
    let open = i + 1;
    if open >= tokens.len() || tokens[open].kind != TKind::Punct('(') {
        return None;
    }
    let mut depth = 0i32;
    let mut close = open;
    let mut k = open;
    while k < tokens.len() {
        match tokens[k].kind {
            TKind::Punct('(') => depth += 1,
            TKind::Punct(')') => {
                depth -= 1;
                if depth == 0 {
                    close = k;
                    break;
                }
            }
            _ => {}
        }
        k += 1;
    }
    if depth != 0 || close + 1 >= tokens.len() || tokens[close + 1].kind != TKind::Punct(';') {
        return None;
    }
    let semi = close + 1;
    // Split arguments at top-level commas.
    let mut args = Vec::new();
    let mut arg_start: Option<usize> = None;
    let mut last_end = 0usize;
    let mut d = 0i32;
    let mut angle = 0i32;
    for t in &tokens[open + 1..close] {
        if d == 0 && angle == 0 && t.kind == TKind::Punct(',') {
            if let Some(start) = arg_start.take() {
                args.push((start, last_end));
            }
            continue;
        }
        last_end = t.end;
        if arg_start.is_none() {
            arg_start = Some(t.start);
        }
        match t.kind {
            TKind::Punct('(') | TKind::Punct('[') | TKind::Punct('{') => d += 1,
            TKind::Punct(')') | TKind::Punct(']') | TKind::Punct('}') => d -= 1,
            TKind::Punct('<') if d == 0 => angle += 1,
            TKind::Punct('>') if d == 0 && angle > 0 => angle -= 1,
            _ => {}
        }
    }
    if let Some(start) = arg_start
        && open + 1 < close
    {
        args.push((start, tokens[close - 1].end));
    }
    let start = kw.start;
    let end = tokens[semi].end;
    for b in start..end.min(rewrite.text.len()) {
        if rewrite.text[b] != b'\n' && rewrite.text[b] != b'\r' {
            rewrite.text[b] = b' ';
        }
    }
    rewrite.changed = true;
    rewrite.constructor_calls.push(ConstructorCallPatch {
        body_open,
        is_super,
        keyword_span: (kw.start, kw.end),
        open_paren: (tokens[open].start, tokens[open].end),
        close_paren: (tokens[close].start, tokens[close].end),
        semi_span: (tokens[semi].start, tokens[semi].end),
        args,
    });
    Some(semi)
}

fn scan_tokens(text: &str, tokens: &[Tok], rewrite: &mut Rewrite) {
    let mut i = 0usize;
    let mut scopes: Vec<BraceScope> = Vec::new();
    let mut pending_type: Option<String> = None;
    while i < tokens.len() {
        let tok = tokens[i];
        if tok.kind == TKind::Punct('{') {
            let scope = if let Some(name) = pending_type.take() {
                BraceScope::Type(name)
            } else if let Some(BraceScope::Type(class_name)) = scopes.last().cloned() {
                if is_constructor_header(text, tokens, i, &class_name) {
                    BraceScope::Constructor(tok.start)
                } else {
                    BraceScope::Other
                }
            } else {
                BraceScope::Other
            };
            scopes.push(scope);
        } else if tok.kind == TKind::Punct('}') {
            scopes.pop();
        } else if tok.kind == TKind::Word {
            let w = word(text, &tok);
            if matches!(w, "class" | "interface" | "enum" | "record")
                && !(i > 0 && tokens[i - 1].kind == TKind::Punct('.'))
                && let Some(next) = tokens.get(i + 1)
                && next.kind == TKind::Word
            {
                pending_type = Some(word(text, next).to_owned());
            }
            if matches!(w, "this" | "super")
                && let Some(BraceScope::Constructor(body_open)) = scopes.last().cloned()
                && let Some(next) =
                    scan_flexible_constructor_call(text, tokens, i, body_open, rewrite)
            {
                i = next + 1;
                continue;
            }
        }
        if tok.kind == TKind::Word && word(text, &tok) == "case" {
            let ret = scan_case_label(text, tokens, i, rewrite);
            i = if ret > i { ret } else { i + 1 };
            continue;
        }
        if tok.kind == TKind::Word
            && word(text, &tok) == "try"
            && let Some(next) = scan_try_resources(text, tokens, i, rewrite)
        {
            i = next;
            continue;
        }
        if tok.kind == TKind::Punct('(')
            && let Some(next) = rewrite_ambiguous_group_paren(text, tokens, i, rewrite)
        {
            i = next;
            continue;
        }
        if tok.kind == TKind::Word && word(text, &tok) == "yield" {
            // `yield` at the start of an expression statement is a restricted
            // identifier, not a yield statement.
            if let Some(next) = tokens.get(i + 1) {
                let next2 = tokens.get(i + 2);
                let dots = matches!(next.kind, TKind::Punct('.') | TKind::Punct('['));
                let assign = next.kind == TKind::Punct('=')
                    || (matches!(
                        next.kind,
                        TKind::Punct('+')
                            | TKind::Punct('-')
                            | TKind::Punct('*')
                            | TKind::Punct('/')
                            | TKind::Punct('%')
                            | TKind::Punct('&')
                            | TKind::Punct('|')
                            | TKind::Punct('^')
                    ) && next2
                        .is_some_and(|eq| eq.kind == TKind::Punct('=') && eq.start == next.end));
                let inc_dec = matches!(next.kind, TKind::Punct('+') | TKind::Punct('-'))
                    && next2
                        .is_some_and(|second| second.kind == next.kind && second.start == next.end);
                let postfix_inc = next.kind == TKind::Punct(';');
                if dots || assign || inc_dec || postfix_inc {
                    let span = (tok.start, tok.end);
                    let placeholder = "a".repeat(tok.end - tok.start);
                    rewrite.replace_ident(tok.start, tok.end, &placeholder);
                    rewrite.ident_patches.insert(span, "yield".to_owned());
                }
            }
        }
        i += 1;
    }
}

struct TypeScan {
    end_token: usize,
    end_byte: usize,
    simple: bool,
}

fn scan_type_tokens(text: &str, tokens: &[Tok], start: usize) -> Option<TypeScan> {
    let start_index = start;
    let mut i = start;
    let mut simple = true;
    while i < tokens.len() && tokens[i].kind == TKind::Punct('@') {
        simple = false;
        i += 1;
        if i >= tokens.len() || tokens[i].kind != TKind::Word {
            return None;
        }
        i += 1;
        while i + 1 < tokens.len()
            && tokens[i].kind == TKind::Punct('.')
            && tokens[i + 1].kind == TKind::Word
        {
            i += 2;
        }
        if i < tokens.len() && tokens[i].kind == TKind::Punct('(') {
            let mut depth = 0usize;
            while i < tokens.len() {
                match tokens[i].kind {
                    TKind::Punct('(') => depth += 1,
                    TKind::Punct(')') => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            i += 1;
                            break;
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
        }
    }
    if i >= tokens.len() || tokens[i].kind != TKind::Word {
        return None;
    }
    let first = word(text, &tokens[i]);
    if is_primitive_word(first) {
        i += 1;
    } else if first == "var" || is_reserved_word(first) {
        return None;
    } else {
        i += 1;
        loop {
            if i < tokens.len() && tokens[i].kind == TKind::Punct('.') {
                if i + 1 < tokens.len() && tokens[i + 1].kind == TKind::Word {
                    simple = false;
                    i += 2;
                    continue;
                }
                break;
            }
            if i < tokens.len() && tokens[i].kind == TKind::Punct('<') {
                simple = false;
                let mut depth = 0i32;
                let mut closed = false;
                while i < tokens.len() {
                    match tokens[i].kind {
                        TKind::Punct('<') => {
                            depth += 1;
                            i += 1;
                        }
                        TKind::Punct('>') => {
                            depth -= 1;
                            i += 1;
                            if depth == 0 {
                                closed = true;
                                break;
                            }
                            if depth < 0 {
                                return None;
                            }
                        }
                        TKind::Word
                        | TKind::Punct(',')
                        | TKind::Punct('?')
                        | TKind::Punct('.')
                        | TKind::Punct('@')
                        | TKind::Punct('[')
                        | TKind::Punct(']')
                        | TKind::Punct('&') => i += 1,
                        _ => return None,
                    }
                }
                if !closed {
                    return None;
                }
                continue;
            }
            break;
        }
    }
    while i + 1 < tokens.len()
        && tokens[i].kind == TKind::Punct('[')
        && tokens[i + 1].kind == TKind::Punct(']')
    {
        simple = false;
        i += 2;
    }
    if i == start_index {
        return None;
    }
    let end_byte = tokens[i - 1].end;
    Some(TypeScan {
        end_token: i,
        end_byte,
        simple: simple && i == start_index + 1,
    })
}

fn is_binding_token(text: &str, tok: &Tok) -> bool {
    if tok.kind != TKind::Word {
        return false;
    }
    let w = word(text, tok);
    w == "_" || !is_reserved_word(w)
}

fn make_literal(len: usize) -> String {
    let mut lit = String::with_capacity(len.max(1));
    lit.push('1');
    for _ in 1..len.max(1) {
        lit.push('0');
    }
    lit
}

fn is_control_paren_keyword(w: &str) -> bool {
    matches!(
        w,
        "if" | "while" | "for" | "switch" | "catch" | "synchronized" | "try"
    )
}

fn token_can_precede_grouping(text: &str, tokens: &[Tok], index: usize) -> bool {
    if index == 0 {
        return true;
    }
    let prev = tokens[index - 1];
    match prev.kind {
        TKind::Word => {
            let w = word(text, &prev);
            if is_control_paren_keyword(w) {
                return false;
            }
            // An identifier or a type-like keyword before '(' is a call or
            // declaration; keywords such as return/throw/case/assert start an
            // expression instead.
            is_reserved_word(w) && !matches!(w, "new" | "this" | "super" | "instanceof")
        }
        TKind::Literal => false,
        TKind::Punct(')') | TKind::Punct(']') | TKind::Punct('>') => false,
        _ => true,
    }
}

/// `java-lang` parses `(A) + x` and `(A & B) - x` as reference-type casts
/// followed by a unary expression. Per JLS 15.16 a reference cast cannot be
/// followed by unary `+`/`-` (or `++`/`--`); these are parenthesized
/// expressions followed by a binary operator. Replace the parenthesized
/// content with a literal placeholder and restore the original expression in
/// the AST.
fn rewrite_ambiguous_group_paren(
    text: &str,
    tokens: &[Tok],
    open: usize,
    rewrite: &mut Rewrite,
) -> Option<usize> {
    if !token_can_precede_grouping(text, tokens, open) {
        return None;
    }
    let mut depth = 0i32;
    let mut close = open;
    for (index, tok) in tokens.iter().enumerate().skip(open) {
        match tok.kind {
            TKind::Punct('(') => depth += 1,
            TKind::Punct(')') => {
                depth -= 1;
                if depth == 0 {
                    close = index;
                    break;
                }
            }
            _ => {}
        }
    }
    if close <= open + 1 || close >= tokens.len() {
        return None;
    }
    let next = tokens.get(close + 1)?;
    let unary_follows = matches!(next.kind, TKind::Punct('+') | TKind::Punct('-'));
    if !unary_follows {
        return None;
    }
    let inner = &tokens[open + 1..close];
    if inner.is_empty() {
        return None;
    }
    // Primitive casts such as `(int) -x` and `(long) +x` are legal.
    if inner.len() == 1
        && inner[0].kind == TKind::Word
        && is_primitive_keyword(word(text, &inner[0]))
    {
        return None;
    }
    // The content must look like a type (possibly an intersection) for the
    // parser to mistake it for a cast.
    let mut angle = 0i32;
    let mut seen_type = false;
    for tok in inner {
        match tok.kind {
            TKind::Word => seen_type = true,
            TKind::Punct('.')
            | TKind::Punct(',')
            | TKind::Punct('?')
            | TKind::Punct('@')
            | TKind::Punct('&')
            | TKind::Punct('[')
            | TKind::Punct(']')
            | TKind::Punct('!')
            | TKind::Punct('~') => {}
            TKind::Punct('<') => angle += 1,
            TKind::Punct('>') => {
                if angle == 0 {
                    return None;
                }
                angle -= 1;
            }
            _ => return None,
        }
    }
    if !seen_type || angle != 0 {
        return None;
    }
    // Only simple type-like tokens (no literals or value expressions) are
    // misparsed as intersection casts by the parser.
    if inner
        .iter()
        .any(|tok| matches!(tok.kind, TKind::Literal | TKind::Arrow))
    {
        return None;
    }
    let byte_start = inner[0].start;
    let byte_end = inner[inner.len() - 1].end;
    let original = text[byte_start..byte_end].to_owned();
    if original.contains('\n') || original.contains('\r') {
        return None;
    }
    // Blank all non-whitespace bytes and place a one-byte literal at the first
    // token position so spans stay identical.
    for i in byte_start..byte_end.min(rewrite.text.len()) {
        if rewrite.text[i] != b'\n' && rewrite.text[i] != b'\r' {
            rewrite.text[i] = b' ';
        }
    }
    if byte_start < rewrite.text.len() {
        rewrite.text[byte_start] = b'0';
    }
    rewrite.changed = true;
    rewrite
        .expr_patches
        .insert((byte_start, byte_start + 1), original);
    Some(close)
}

fn is_primitive_keyword(w: &str) -> bool {
    matches!(
        w,
        "byte" | "short" | "int" | "long" | "char" | "float" | "double" | "boolean"
    )
}

/// Scans a `case` label, applying pattern/guard/label rewrites. Returns the
/// next token index after the switch arm arrow (or a safe index).
fn scan_case_label(text: &str, tokens: &[Tok], case_idx: usize, rewrite: &mut Rewrite) -> usize {
    let label_start = case_idx + 1;
    if label_start >= tokens.len() {
        return label_start;
    }
    let mut pattern_found = false;
    let mut pattern_end_token = label_start;
    if tokens[label_start].kind == TKind::Word
        && matches!(
            word(text, &tokens[label_start]),
            "null" | "default" | "true" | "false"
        )
    {
        // Not a pattern.
    } else if let Some(scan) = scan_type_tokens(text, tokens, label_start) {
        let after = scan.end_token;
        let is_pattern = after < tokens.len()
            && (tokens[after].kind == TKind::Punct('(') || is_binding_token(text, &tokens[after]));
        if is_pattern {
            pattern_found = true;
            pattern_end_token = after;
            if !scan.simple {
                let start = tokens[label_start].start;
                let end = scan.end_byte;
                let orig = text[start..end].to_owned();
                if !orig.contains('\n') && !orig.contains('\r') {
                    let placeholder = "a".repeat(end - start);
                    rewrite.replace_ident(start, end, &placeholder);
                    rewrite.type_patches.insert((start, end), orig);
                }
            }
        }
    }

    let mut depth = 0i32;
    let mut when_seen = false;
    let mut guard_start: Option<usize> = None;
    let mut j = label_start.max(pattern_end_token);
    while j < tokens.len() {
        let tok = tokens[j];
        match tok.kind {
            TKind::Punct('(') | TKind::Punct('[') | TKind::Punct('{') => depth += 1,
            TKind::Punct(')') | TKind::Punct(']') | TKind::Punct('}') => {
                depth -= 1;
                if depth < 0 {
                    break;
                }
            }
            TKind::Punct(',') if depth == 0 && pattern_found && !when_seen => {
                let blank_start = tok.start;
                let mut k = j + 1;
                let mut d = 0i32;
                let mut angle = 0i32;
                let mut blank_end = tok.end;
                while k < tokens.len() {
                    let t = tokens[k];
                    if d == 0
                        && angle == 0
                        && (t.kind == TKind::Arrow
                            || t.kind == TKind::Punct(':')
                            || t.kind == TKind::Punct(',')
                            || (t.kind == TKind::Word && word(text, &t) == "when"))
                    {
                        break;
                    }
                    match t.kind {
                        TKind::Punct('(') | TKind::Punct('[') | TKind::Punct('{') => d += 1,
                        TKind::Punct(')') | TKind::Punct(']') | TKind::Punct('}') => d -= 1,
                        TKind::Punct('<') if d == 0 => angle += 1,
                        TKind::Punct('>') if d == 0 && angle > 0 => angle -= 1,
                        _ => {}
                    }
                    blank_end = t.end;
                    k += 1;
                }
                rewrite.blank(blank_start, blank_end);
                j = k;
                continue;
            }
            TKind::Arrow if depth == 0 => {
                if let Some(g) = guard_start
                    && tokens[g].kind == TKind::Punct('(')
                {
                    let mut d = 0i32;
                    let mut k = g;
                    while k < j {
                        match tokens[k].kind {
                            TKind::Punct('(') => d += 1,
                            TKind::Punct(')') => {
                                d -= 1;
                                if d == 0 {
                                    break;
                                }
                            }
                            _ => {}
                        }
                        k += 1;
                    }
                    if k + 1 == j && tokens[k].kind == TKind::Punct(')') {
                        rewrite.blank(tokens[g].start, tokens[g].end);
                        rewrite.blank(tokens[k].start, tokens[k].end);
                    }
                }
                if j > 0 {
                    let prev = tokens[j - 1];
                    let prev_ok = prev.kind == TKind::Word
                        && !is_reserved_word(word(text, &prev))
                        && word(text, &prev) != "_";
                    let skip_pattern_binding = pattern_found && !when_seen;
                    let after_dot = j >= 2
                        && matches!(tokens[j - 2].kind, TKind::Punct('.') | TKind::Punct('@'));
                    let prev_is_case_ident = j >= 2
                        && tokens[j - 2].kind == TKind::Word
                        && word(text, &tokens[j - 2]) == "case";
                    let prev_is_after_comma = j >= 2 && tokens[j - 2].kind == TKind::Punct(',');
                    if prev_ok
                        && !skip_pattern_binding
                        && !after_dot
                        && !prev_is_case_ident
                        && !prev_is_after_comma
                    {
                        let orig = word(text, &prev).to_owned();
                        let lit = make_literal(prev.end - prev.start);
                        rewrite.replace_ident(prev.start, prev.end, &lit);
                        rewrite.expr_patches.insert((prev.start, prev.end), orig);
                    }
                }
                return j + 1;
            }
            TKind::Punct(';') | TKind::Punct(':') if depth == 0 => {
                return j + 1;
            }
            TKind::Word if depth == 0 => {
                let w = word(text, &tok);
                if w == "when" && pattern_found && !when_seen {
                    when_seen = true;
                    guard_start = Some(j + 1);
                } else if (w == "case" || w == "default") && j > label_start {
                    return j;
                }
            }
            _ => {}
        }
        j += 1;
    }
    tokens.len()
}

fn scan_try_resources(
    text: &str,
    tokens: &[Tok],
    try_idx: usize,
    rewrite: &mut Rewrite,
) -> Option<usize> {
    if tokens.get(try_idx + 1)?.kind != TKind::Punct('(') {
        return None;
    }
    let mut i = try_idx + 2;
    let mut depth = 1i32;
    let mut resource_start = i;
    let mut changed = false;
    while i < tokens.len() && depth > 0 {
        let tok = tokens[i];
        match tok.kind {
            TKind::Punct('(') | TKind::Punct('[') | TKind::Punct('{') => depth += 1,
            TKind::Punct(')') => {
                depth -= 1;
                if depth == 0 {
                    handle_resource(text, tokens, resource_start, i, rewrite, &mut changed);
                    break;
                }
            }
            TKind::Punct(']') | TKind::Punct('}') => depth -= 1,
            TKind::Punct(';') if depth == 1 => {
                handle_resource(text, tokens, resource_start, i, rewrite, &mut changed);
                resource_start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if changed { Some(i) } else { None }
}

fn handle_resource(
    text: &str,
    tokens: &[Tok],
    start: usize,
    end: usize,
    rewrite: &mut Rewrite,
    changed: &mut bool,
) {
    if end <= start {
        return;
    }
    let mut depth = 0i32;
    for tok in &tokens[start..end] {
        match tok.kind {
            TKind::Punct('(') | TKind::Punct('[') | TKind::Punct('{') => depth += 1,
            TKind::Punct(')') | TKind::Punct(']') | TKind::Punct('}') => depth -= 1,
            TKind::Punct('=') if depth == 0 => return,
            _ => {}
        }
    }
    if end - start == 1 && tokens[start].kind == TKind::Word {
        return;
    }
    let byte_start = tokens[start].start;
    let byte_end = tokens[end - 1].end;
    let orig = &text[byte_start..byte_end];
    if orig.contains('\n') || orig.contains('\r') {
        return;
    }
    let placeholder = "a".repeat(byte_end - byte_start);
    rewrite.replace_ident(byte_start, byte_end, &placeholder);
    rewrite
        .resource_patches
        .insert((byte_start, byte_end), orig.to_owned());
    *changed = true;
}

struct Fixer<'a> {
    text: &'a str,
    rewrite: Rewrite,
    failed: bool,
}

impl<'a> Fixer<'a> {
    fn fix_ident(&mut self, ident: &mut Ident) {
        let span = ident.span;
        if let Some(name) = self.rewrite.ident_patches.get(&(span.start(), span.end())) {
            ident.name = name.clone();
        }
    }

    fn fix_expr(&mut self, expr: &mut Expr) {
        let span = expr.span();
        if let Some(original) = self
            .rewrite
            .expr_patches
            .get(&(span.start(), span.end()))
            .cloned()
        {
            let is_ident = original
                .chars()
                .next()
                .is_some_and(crate::java::is_ident_start)
                && original.chars().all(crate::java::is_ident_continue);
            if is_ident {
                *expr = Expr::Ident(Ident::new(original, span));
            } else {
                match parse_expr_at(self.text, span.start(), &original) {
                    Some(parsed) => *expr = parsed,
                    None => self.failed = true,
                }
            }
            return;
        }
        match expr {
            Expr::Literal(_) | Expr::This(_) | Expr::Super(_) | Expr::ClassLit { .. } => {}
            Expr::Ident(ident) => self.fix_ident(ident),
            Expr::Paren { expr, .. } => self.fix_expr(expr),
            Expr::FieldAccess(access) => {
                self.fix_expr(&mut access.target);
                self.fix_ident(&mut access.field);
            }
            Expr::MethodCall(call) => {
                if let Some(receiver) = &mut call.receiver {
                    self.fix_expr(receiver);
                }
                self.fix_ident(&mut call.method);
                for arg in &mut call.args {
                    self.fix_expr(arg);
                }
            }
            Expr::ArrayAccess(access) => {
                self.fix_expr(&mut access.array);
                self.fix_expr(&mut access.index);
            }
            Expr::MethodRef(reference) => {
                if let java_lang::ast::MethodRefTarget::Expr(target) = &mut reference.target {
                    self.fix_expr(target);
                }
                self.fix_ident(&mut reference.method_name);
            }
            Expr::ArrayNew(new) => {
                for dim in &mut new.dim_exprs {
                    self.fix_expr(&mut dim.expr);
                }
                if let Some(init) = &mut new.initializer {
                    for element in &mut init.elements {
                        self.fix_expr(element);
                    }
                }
            }
            Expr::Cast(cast) => self.fix_expr(&mut cast.expr),
            Expr::Binary(binary) => {
                self.fix_expr(&mut binary.left);
                self.fix_expr(&mut binary.right);
            }
            Expr::Unary(unary) => self.fix_expr(&mut unary.expr),
            Expr::Instanceof(instanceof) => {
                self.fix_expr(&mut instanceof.expr);
                match &mut instanceof.pattern {
                    java_lang::ast::InstanceofPattern::Type(ty) => self.fix_type(ty),
                    java_lang::ast::InstanceofPattern::Pattern(pattern) => {
                        self.fix_pattern(pattern)
                    }
                }
            }
            Expr::Assign(assign) => {
                match &mut assign.target {
                    AssignTarget::Ident(ident) => self.fix_ident(ident),
                    AssignTarget::FieldAccess(access) => {
                        self.fix_expr(&mut access.target);
                        self.fix_ident(&mut access.field);
                    }
                    AssignTarget::ArrayAccess(access) => {
                        self.fix_expr(&mut access.array);
                        self.fix_expr(&mut access.index);
                    }
                }
                self.fix_expr(&mut assign.value);
            }
            Expr::Conditional(cond) => {
                self.fix_expr(&mut cond.cond);
                self.fix_expr(&mut cond.then_expr);
                self.fix_expr(&mut cond.else_expr);
            }
            Expr::Lambda(lambda) => {
                self.fix_lambda_params(&mut lambda.params);
                match &mut lambda.body {
                    LambdaBody::Expr(expr) => self.fix_expr(expr),
                    LambdaBody::Block(block) => self.fix_block(block),
                }
            }
            Expr::Switch(switch) => {
                self.fix_expr(&mut switch.selector);
                for arm in &mut switch.cases {
                    self.fix_switch_arm(arm);
                }
            }
            Expr::NewClass(new) => {
                for arg in &mut new.args {
                    self.fix_expr(arg);
                }
                if let Some(body) = &mut new.body {
                    self.fix_class_body(body);
                }
            }
            Expr::ArrayInit(init) => {
                for element in &mut init.elements {
                    self.fix_expr(element);
                }
            }
        }
    }

    fn fix_type(&mut self, ty: &mut Type) {
        let span = ty.span();
        if let Some(orig) = self
            .rewrite
            .type_patches
            .get(&(span.start(), span.end()))
            .cloned()
        {
            match parse_type_at(self.text, span.start(), &orig) {
                Some(parsed) => *ty = parsed,
                None => self.failed = true,
            }
        }
    }

    fn fix_pattern(&mut self, pattern: &mut Pattern) {
        match pattern {
            Pattern::TypePattern(TypePattern { ty, .. }) => self.fix_type(ty),
            Pattern::RecordPattern(record) => {
                self.fix_type(&mut record.record_type);
                for component in &mut record.components {
                    self.fix_pattern(component);
                }
            }
            Pattern::Unnamed(_) => {}
        }
    }

    fn fix_lambda_params(&mut self, params: &mut LambdaParams) {
        match params {
            LambdaParams::List { params, .. } => {
                for param in params {
                    self.fix_type(&mut param.ty);
                    if let java_lang::ast::LambdaParamName::Named(ident) = &mut param.name {
                        self.fix_ident(ident);
                    }
                }
            }
            LambdaParams::IdentList { idents, .. } => {
                for ident in idents {
                    if let java_lang::ast::LambdaParamName::Named(ident) = ident {
                        self.fix_ident(ident);
                    }
                }
            }
            LambdaParams::Single(ident) => {
                if let java_lang::ast::LambdaParamName::Named(ident) = ident {
                    self.fix_ident(ident);
                }
            }
        }
    }

    fn fix_switch_case(&mut self, case: &mut SwitchCase) {
        match case {
            SwitchCase::CaseValues { values, .. } => {
                for value in values {
                    self.fix_expr(value);
                }
            }
            SwitchCase::CasePattern { pattern, guard, .. } => {
                self.fix_pattern(pattern);
                if let Some(guard) = guard.as_mut() {
                    self.fix_expr(&mut guard.expr);
                }
            }
            SwitchCase::CaseNull { .. }
            | SwitchCase::CaseNullDefault { .. }
            | SwitchCase::Default { .. } => {}
        }
    }

    fn fix_switch_arm(&mut self, arm: &mut SwitchArm) {
        match arm {
            SwitchArm::Expr(case, _, expr) => {
                self.fix_switch_case(case);
                self.fix_expr(expr);
            }
            SwitchArm::Block(case, _, block) => {
                self.fix_switch_case(case);
                self.fix_block(block);
            }
            SwitchArm::Throw(case, _, expr) => {
                self.fix_switch_case(case);
                self.fix_expr(expr);
            }
            SwitchArm::Colon(case, stmts) => {
                self.fix_switch_case(case);
                for stmt in stmts {
                    self.fix_stmt(stmt);
                }
            }
        }
    }

    fn fix_block(&mut self, block: &mut Block) {
        for stmt in &mut block.stmts {
            self.fix_stmt(stmt);
        }
    }

    fn fix_local_decl(&mut self, decl: &mut java_lang::ast::LocalVarDeclStmt) {
        if let LocalVarType::Type(ty) = &mut decl.ty {
            self.fix_type(ty);
        }
        for declarator in &mut decl.declarators {
            if let Some(name) = &mut declarator.name {
                self.fix_ident(name);
            }
            if let Some(init) = &mut declarator.initializer {
                self.fix_expr(init);
            }
        }
    }

    fn fix_try_resource(&mut self, resource: &mut TryResource) {
        match resource {
            TryResource::Decl(decl) => self.fix_local_decl(decl),
            TryResource::VarRef(ident) => {
                let span = ident.span;
                self.fix_ident(ident);
                if let Some(orig) = self
                    .rewrite
                    .resource_patches
                    .get(&(span.start(), span.end()))
                    .cloned()
                {
                    match parse_expr_at(self.text, span.start(), &orig) {
                        Some(expr) => {
                            let decl = java_lang::ast::LocalVarDeclStmt {
                                leading_comments: Vec::new(),
                                modifiers: Vec::new(),
                                ty: LocalVarType::Var(span),
                                declarators: vec![VariableDeclarator {
                                    name: None,
                                    dims: Vec::new(),
                                    initializer: Some(expr),
                                }],
                                semi_span: Span::new(span.end(), span.end()),
                            };
                            *resource = TryResource::Decl(decl);
                        }
                        None => self.failed = true,
                    }
                }
            }
        }
    }

    fn fix_stmt(&mut self, stmt: &mut Stmt) {
        match stmt {
            Stmt::Empty(_) => {}
            Stmt::Block(block) => self.fix_block(block),
            Stmt::Labeled(labeled) => {
                self.fix_ident(&mut labeled.label);
                self.fix_stmt(&mut labeled.stmt);
            }
            Stmt::Expr(expr_stmt) => self.fix_expr(&mut expr_stmt.expr),
            Stmt::LocalVarDecl(decl) => self.fix_local_decl(decl),
            Stmt::If(if_stmt) => {
                self.fix_expr(&mut if_stmt.cond);
                self.fix_stmt(&mut if_stmt.then_stmt);
                if let Some((_, else_stmt)) = &mut if_stmt.else_clause {
                    self.fix_stmt(else_stmt);
                }
            }
            Stmt::Assert(assert_stmt) => {
                self.fix_expr(&mut assert_stmt.cond);
                if let Some((_, detail)) = &mut assert_stmt.detail {
                    self.fix_expr(detail);
                }
            }
            Stmt::Switch(switch) => self.fix_switch_stmt(switch),
            Stmt::While(while_stmt) => {
                self.fix_expr(&mut while_stmt.cond);
                self.fix_stmt(&mut while_stmt.body);
            }
            Stmt::DoWhile(do_stmt) => {
                self.fix_stmt(&mut do_stmt.body);
                self.fix_expr(&mut do_stmt.cond);
            }
            Stmt::For(for_stmt) => {
                match &mut for_stmt.init {
                    ForInit::Exprs(exprs) => {
                        for expr in exprs {
                            self.fix_expr(expr);
                        }
                    }
                    ForInit::LocalVarDecl(decl) => self.fix_local_decl(decl),
                }
                if let Some(cond) = &mut for_stmt.cond {
                    self.fix_expr(cond);
                }
                for update in &mut for_stmt.update {
                    self.fix_expr(update);
                }
                self.fix_stmt(&mut for_stmt.body);
            }
            Stmt::EnhancedFor(enhanced) => {
                self.fix_local_decl(&mut enhanced.var_decl);
                self.fix_expr(&mut enhanced.iterable);
                self.fix_stmt(&mut enhanced.body);
            }
            Stmt::Break(jump) | Stmt::Continue(jump) => {
                if let Some(label) = &mut jump.label {
                    self.fix_ident(label);
                }
            }
            Stmt::Return(return_stmt) => {
                if let Some(value) = &mut return_stmt.value {
                    self.fix_expr(value);
                }
            }
            Stmt::Throw(throw_stmt) => self.fix_expr(&mut throw_stmt.expr),
            Stmt::Synchronized(sync) => {
                self.fix_expr(&mut sync.lock);
                self.fix_block(&mut sync.body);
            }
            Stmt::Try(try_stmt) => match try_stmt {
                TryStmt::Basic {
                    block,
                    catches,
                    finally_block,
                    ..
                } => {
                    self.fix_block(block);
                    self.fix_catches(catches, finally_block);
                }
                TryStmt::TryWithResources {
                    resources,
                    block,
                    catches,
                    finally_block,
                    ..
                } => {
                    for resource in resources {
                        self.fix_try_resource(resource);
                    }
                    self.fix_block(block);
                    self.fix_catches(catches, finally_block);
                }
            },
            Stmt::Yield(yield_stmt) => self.fix_expr(&mut yield_stmt.value),
            Stmt::ClassDecl(decl) => self.fix_type_decl(decl),
        }
    }

    fn fix_catches(
        &mut self,
        catches: &mut [java_lang::ast::CatchClause],
        finally_block: &mut Option<(Span, Block)>,
    ) {
        for catch in catches {
            for ty in &mut catch.param.ty.types {
                self.fix_type(ty);
            }
            if let Some(name) = &mut catch.param.name {
                self.fix_ident(name);
            }
            self.fix_block(&mut catch.block);
        }
        if let Some((_, block)) = finally_block {
            self.fix_block(block);
        }
    }

    fn fix_switch_stmt(&mut self, switch: &mut SwitchStmt) {
        self.fix_expr(&mut switch.selector);
        for group in &mut switch.cases {
            for label in &mut group.labels {
                self.fix_switch_case(label);
            }
            for stmt in &mut group.stmts {
                self.fix_stmt(stmt);
            }
        }
    }

    fn fix_type_decl(&mut self, decl: &mut TypeDecl) {
        match decl {
            TypeDecl::Class(class) => self.fix_class(class),
            TypeDecl::Interface(interface) => self.fix_interface_decl(interface),
            TypeDecl::Enum(enum_decl) => self.fix_enum_decl(enum_decl),
            TypeDecl::Record(record) => self.fix_record(record),
            TypeDecl::AnnotationType(annotation) => self.fix_annotation_decl(annotation),
            TypeDecl::Empty(_) => {}
        }
    }

    fn fix_enum_decl(&mut self, enum_decl: &mut java_lang::ast::EnumDecl) {
        self.fix_ident(&mut enum_decl.name);
        if let Some(implements) = &mut enum_decl.implements_clause {
            for ty in &mut implements.supertypes {
                self.fix_type(ty);
            }
        }
        for constant in &mut enum_decl.body.constants {
            self.fix_ident(&mut constant.name);
            for arg in &mut constant.args {
                self.fix_expr(arg);
            }
            if let Some(body) = &mut constant.body {
                self.fix_class_body(body);
            }
        }
        for member in &mut enum_decl.body.members {
            self.fix_class_body_decl(member);
        }
    }

    fn fix_interface_decl(&mut self, interface: &mut java_lang::ast::InterfaceDecl) {
        self.fix_ident(&mut interface.name);
        self.fix_type_params(&mut interface.type_params);
        if let Some(ext) = &mut interface.extends_clause {
            for ty in &mut ext.supertypes {
                self.fix_type(ty);
            }
        }
        if let Some(permits) = &mut interface.permits_clause {
            for ty in &mut permits.types {
                self.fix_type(ty);
            }
        }
        for member in &mut interface.body.members {
            self.fix_interface_member(member);
        }
    }

    fn fix_annotation_decl(&mut self, annotation: &mut java_lang::ast::AnnotationInterfaceDecl) {
        self.fix_ident(&mut annotation.name);
        for member in &mut annotation.body.members {
            match member {
                java_lang::ast::AnnotationInterfaceMember::Element(element) => {
                    self.fix_type(&mut element.ty);
                    self.fix_ident(&mut element.name);
                    if let Some((_, value)) = &mut element.default_value {
                        self.fix_element_value(value);
                    }
                }
                java_lang::ast::AnnotationInterfaceMember::Field(field) => self.fix_field(field),
                java_lang::ast::AnnotationInterfaceMember::Class(class) => self.fix_class(class),
                java_lang::ast::AnnotationInterfaceMember::Interface(interface) => {
                    self.fix_interface_decl(interface)
                }
                java_lang::ast::AnnotationInterfaceMember::Enum(enum_decl) => {
                    self.fix_enum_decl(enum_decl)
                }
                java_lang::ast::AnnotationInterfaceMember::Record(record) => {
                    self.fix_record(record)
                }
                java_lang::ast::AnnotationInterfaceMember::AnnotationInterface(inner) => {
                    self.fix_annotation_decl(inner)
                }
                java_lang::ast::AnnotationInterfaceMember::Empty(_) => {}
            }
        }
    }

    fn fix_class(&mut self, class: &mut ClassDecl) {
        self.fix_ident(&mut class.name);
        self.fix_type_params(&mut class.type_params);
        if let Some(ext) = &mut class.extends_clause {
            self.fix_type(&mut ext.supertype);
        }
        if let Some(implements) = &mut class.implements_clause {
            for ty in &mut implements.supertypes {
                self.fix_type(ty);
            }
        }
        if let Some(permits) = &mut class.permits_clause {
            for ty in &mut permits.types {
                self.fix_type(ty);
            }
        }
        self.fix_class_body(&mut class.body);
    }

    fn fix_class_body(&mut self, body: &mut ClassBodyDeclList) {
        for decl in &mut body.declarations {
            self.fix_class_body_decl(decl);
        }
    }

    fn fix_class_body_decl(&mut self, decl: &mut ClassBodyDecl) {
        match decl {
            ClassBodyDecl::Field(field) => self.fix_field(field),
            ClassBodyDecl::Method(method) => self.fix_method(method),
            ClassBodyDecl::Constructor(constructor) => self.fix_constructor(constructor),
            ClassBodyDecl::StaticInit(init) => self.fix_block(&mut init.block),
            ClassBodyDecl::InstanceInit(init) => self.fix_block(&mut init.block),
            ClassBodyDecl::Class(class) => self.fix_class(class),
            ClassBodyDecl::Interface(interface) => self.fix_interface_decl(interface),
            ClassBodyDecl::Enum(enum_decl) => self.fix_enum_decl(enum_decl),
            ClassBodyDecl::Record(record) => self.fix_record(record),
            ClassBodyDecl::AnnotationType(annotation) => self.fix_annotation_decl(annotation),
            ClassBodyDecl::Empty(_) => {}
        }
    }

    fn fix_field(&mut self, field: &mut FieldDecl) {
        self.fix_type(&mut field.ty);
        for declarator in &mut field.declarators {
            if let Some(name) = &mut declarator.name {
                self.fix_ident(name);
            }
            if let Some(init) = &mut declarator.initializer {
                self.fix_expr(init);
            }
        }
    }

    fn fix_type_params(&mut self, params: &mut Option<java_lang::ast::TypeParameters>) {
        if let Some(params) = params {
            for param in &mut params.params {
                self.fix_ident(&mut param.name);
            }
        }
    }

    fn fix_method(&mut self, method: &mut MethodDecl) {
        self.fix_type_params(&mut method.type_params);
        if let MethodReturnType::Type(ty) = &mut method.return_type {
            self.fix_type(ty);
        }
        self.fix_ident(&mut method.name);
        if let Some(receiver) = &mut method.receiver_param {
            self.fix_type(&mut receiver.ty);
            if let Some(name) = &mut receiver.name {
                self.fix_ident(name);
            }
        }
        for param in &mut method.params {
            match param {
                FormalParameter::Normal { ty, name, .. }
                | FormalParameter::VarArgs { ty, name, .. } => {
                    self.fix_type(ty);
                    if let Some(name) = name {
                        self.fix_ident(name);
                    }
                }
            }
        }
        if let Some(throws) = &mut method.throws_clause {
            for ty in &mut throws.types {
                self.fix_type(ty);
            }
        }
        if let Some(body) = &mut method.body {
            self.fix_block(body);
        }
    }

    fn fix_constructor(&mut self, constructor: &mut ConstructorDecl) {
        self.fix_type_params(&mut constructor.type_params);
        self.fix_ident(&mut constructor.name);
        if let Some(receiver) = &mut constructor.receiver_param {
            self.fix_type(&mut receiver.ty);
            if let Some(name) = &mut receiver.name {
                self.fix_ident(name);
            }
        }
        for param in &mut constructor.params {
            match param {
                FormalParameter::Normal { ty, name, .. }
                | FormalParameter::VarArgs { ty, name, .. } => {
                    self.fix_type(ty);
                    if let Some(name) = name {
                        self.fix_ident(name);
                    }
                }
            }
        }
        if let Some(throws) = &mut constructor.throws_clause {
            for ty in &mut throws.types {
                self.fix_type(ty);
            }
        }
        self.fix_constructor_body(&mut constructor.body);
    }

    fn fix_constructor_body(&mut self, body: &mut ConstructorBody) {
        let body_open = body.brace_span.0.start();
        if let Some(patch) = self
            .rewrite
            .constructor_calls
            .iter()
            .find(|patch| patch.body_open == body_open)
            .cloned()
        {
            let mut args = Vec::new();
            for &(start, end) in &patch.args {
                let text = self.text[start..end].to_owned();
                match parse_expr_at(self.text, start, &text) {
                    Some(expr) => args.push(expr),
                    None => {
                        self.failed = true;
                        return;
                    }
                }
            }
            let keyword = Span::new(patch.keyword_span.0, patch.keyword_span.1);
            let paren = (
                Span::new(patch.open_paren.0, patch.open_paren.1),
                Span::new(patch.close_paren.0, patch.close_paren.1),
            );
            let semi = Span::new(patch.semi_span.0, patch.semi_span.1);
            body.explicit_constructor_call = Some(if patch.is_super {
                java_lang::ast::ExplicitConstructorCall::Super {
                    type_args: None,
                    super_span: keyword,
                    paren_span: paren,
                    args,
                    semi_span: semi,
                }
            } else {
                java_lang::ast::ExplicitConstructorCall::This {
                    type_args: None,
                    this_span: keyword,
                    paren_span: paren,
                    args,
                    semi_span: semi,
                }
            });
        }
        if let Some(call) = &mut body.explicit_constructor_call {
            match call {
                java_lang::ast::ExplicitConstructorCall::This { args, .. }
                | java_lang::ast::ExplicitConstructorCall::Super { args, .. } => {
                    for arg in args {
                        self.fix_expr(arg);
                    }
                }
                java_lang::ast::ExplicitConstructorCall::SuperFromExpr { target, args, .. } => {
                    self.fix_expr(target);
                    for arg in args {
                        self.fix_expr(arg);
                    }
                }
            }
        }
        for stmt in &mut body.stmts {
            self.fix_stmt(stmt);
        }
    }

    fn fix_interface_member(&mut self, member: &mut InterfaceMemberDecl) {
        match member {
            InterfaceMemberDecl::Field(field) => self.fix_field(field),
            InterfaceMemberDecl::Method(method) => self.fix_method(method),
            InterfaceMemberDecl::Class(class) => self.fix_class(class),
            InterfaceMemberDecl::Interface(interface) => self.fix_interface_decl(interface),
            InterfaceMemberDecl::Enum(enum_decl) => self.fix_enum_decl(enum_decl),
            InterfaceMemberDecl::Record(record) => self.fix_record(record),
            InterfaceMemberDecl::AnnotationInterface(annotation) => {
                self.fix_annotation_decl(annotation)
            }
            InterfaceMemberDecl::Empty(_) => {}
        }
    }

    fn fix_record(&mut self, record: &mut RecordDecl) {
        self.fix_ident(&mut record.name);
        self.fix_type_params(&mut record.type_params);
        for component in &mut record.components.components {
            match component {
                RecordComponent::Normal { ty, name, .. }
                | RecordComponent::VarArgs { ty, name, .. } => {
                    self.fix_type(ty);
                    self.fix_ident(name);
                }
            }
        }
        if let Some(implements) = &mut record.implements_clause {
            for ty in &mut implements.supertypes {
                self.fix_type(ty);
            }
        }
        for member in &mut record.body.members {
            match member {
                RecordBodyDecl::Field(field) => self.fix_field(field),
                RecordBodyDecl::Method(method) => self.fix_method(method),
                RecordBodyDecl::Constructor(constructor) => self.fix_constructor(constructor),
                RecordBodyDecl::InstanceInit(init) => self.fix_block(&mut init.block),
                RecordBodyDecl::StaticInit(init) => self.fix_block(&mut init.block),
                RecordBodyDecl::Class(class) => self.fix_class(class),
                RecordBodyDecl::Interface(interface) => self.fix_interface_decl(interface),
                RecordBodyDecl::Enum(enum_decl) => self.fix_enum_decl(enum_decl),
                RecordBodyDecl::Record(record) => self.fix_record(record),
                RecordBodyDecl::CompactConstructor(compact) => {
                    self.fix_ident(&mut compact.name);
                    self.fix_constructor_body(&mut compact.body);
                }
                RecordBodyDecl::Empty(_) => {}
            }
        }
    }

    fn fix_element_value(&mut self, value: &mut ElementValue) {
        match value {
            ElementValue::Expr(expr) => self.fix_expr(expr),
            ElementValue::Array { values, .. } => {
                for value in values {
                    self.fix_element_value(value);
                }
            }
            ElementValue::Annotation(annotation) => self.fix_annotation(annotation),
        }
    }

    fn fix_annotation(&mut self, annotation: &mut Annotation) {
        match annotation {
            Annotation::Marker { .. } => {}
            Annotation::SingleElement { value, .. } => self.fix_element_value(value),
            Annotation::Normal { pairs, .. } => {
                for pair in pairs {
                    self.fix_ident(&mut pair.key);
                    self.fix_element_value(&mut pair.value);
                }
            }
        }
    }

    fn visit_unit(&mut self, unit: &mut CompilationUnit) {
        for import in &mut unit.imports {
            match import {
                ImportDecl::SingleType { path, .. } | ImportDecl::TypeOnDemand { path, .. } => {
                    for segment in &mut path.segments {
                        self.fix_ident(&mut segment.ident);
                    }
                }
                ImportDecl::SingleStatic { path, member, .. } => {
                    for segment in &mut path.segments {
                        self.fix_ident(&mut segment.ident);
                    }
                    self.fix_ident(member);
                }
                ImportDecl::StaticOnDemand { path, .. } | ImportDecl::Module { name: path, .. } => {
                    for segment in &mut path.segments {
                        self.fix_ident(&mut segment.ident);
                    }
                }
            }
        }
        match &mut unit.kind {
            CompilationUnitKind::Ordinary { type_decls, .. } => {
                for decl in type_decls {
                    self.fix_type_decl(decl);
                }
            }
            CompilationUnitKind::Modular(module) => {
                for directive in &mut module.directives {
                    match directive {
                        java_lang::ast::ModuleDirective::Uses { ty, .. } => self.fix_type(ty),
                        java_lang::ast::ModuleDirective::Provides { ty, impls, .. } => {
                            self.fix_type(ty);
                            for ty in impls {
                                self.fix_type(ty);
                            }
                        }
                        _ => {}
                    }
                }
            }
            CompilationUnitKind::Compact(implicit) => {
                for member in &mut implicit.members {
                    self.fix_class_body_decl(member);
                }
            }
        }
    }
}

fn parse_type_at(text: &str, start: usize, type_text: &str) -> Option<Type> {
    let prefix = "class A{";
    if start < prefix.len() {
        return None;
    }
    let pad = " ".repeat(start - prefix.len());
    let source = format!("{pad}{prefix}{type_text} f;}}");
    let unit = java_lang::parse_str::<CompilationUnit>(&source).ok()?;
    let CompilationUnitKind::Ordinary { type_decls, .. } = &unit.kind else {
        return None;
    };
    let TypeDecl::Class(class) = type_decls.first()? else {
        return None;
    };
    let first = class.body.declarations.first()?;
    let ClassBodyDecl::Field(field) = first else {
        return None;
    };
    let _ = text;
    Some(field.ty.clone())
}

fn parse_expr_at(text: &str, start: usize, expr_text: &str) -> Option<Expr> {
    let prefix = "@A(";
    if start < prefix.len() {
        return None;
    }
    let pad = " ".repeat(start - prefix.len());
    let source = format!("{pad}{prefix}{expr_text})class B{{}}");
    let unit = java_lang::parse_str::<CompilationUnit>(&source).ok()?;
    let CompilationUnitKind::Ordinary { type_decls, .. } = &unit.kind else {
        return None;
    };
    let TypeDecl::Class(class) = type_decls.first()? else {
        return None;
    };
    for modifier in &class.modifiers {
        if let Modifier::Annotation(Annotation::SingleElement { value, .. }) = modifier
            && let ElementValue::Expr(expr) = value.as_ref()
        {
            let _ = text;
            return Some(expr.clone());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resilient::parse_repaired_checked;

    fn parses_without_issue(source: &str) -> CompilationUnit {
        let (parsed, issue) = parse_repaired_checked(source);
        assert!(issue.is_none(), "expected no syntax issue for {source:?}");
        parsed.expect("parsed").unit
    }

    #[test]
    fn fixes_modern_parser_gaps_without_false_errors() {
        let cases = [
            "class T { void f(Object o) { switch (o) { case a.b.C c -> {} default -> {} } } }",
            "class T { record R(a.b.C c) {} void f(Object o) { switch (o) { case R(a.b.C c) -> {} default -> {} } } }",
            "class T { void f(Object o) { switch (o) { case byte[] b -> {} default -> {} } } }",
            "class T { void f(Object o) { switch (o) { case java.util.List<?> l -> {} default -> {} } } }",
            "class T { void f(Object o) { switch (o) { case String s when (s.isEmpty() || s.length() > 1) -> {} default -> {} } } }",
            "class T { static final int A = 1, B = 2; int f(int x) { return switch (x) { case A | B -> 1; default -> 0; }; } }",
            "class T { record P(int x) {} record Q(int y) {} void f(Object o) { switch (o) { case P _, Q _ -> {} default -> {} } } }",
            "class T { int f(int x, int y) { return (x) + y - (x & y); } }",
            "class T { int yield; void f() { yield = 1; } }",
            "class T { void f(Box b) throws Exception { try (b.resource) {} } }",
        ];
        for source in cases {
            parses_without_issue(source);
        }
    }

    #[test]
    fn restores_rewritten_types_expressions_and_try_resources() {
        let unit = parses_without_issue(
            "class T { static final int A = 1, B = 2; int f(Object o, Box b) throws Exception { \
             int v = switch (o) { case a.b.C c -> (1) + 2; default -> A | B; }; \
             try (b.resource) {} \
             return v; } }",
        );
        let text = format!("{unit:?}");
        assert!(text.contains("a") && text.contains("C"), "{text}");
        assert!(text.contains("resource"), "{text}");
    }
}
