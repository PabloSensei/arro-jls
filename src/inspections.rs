//! Warning-level inspections close to Eclipse JDT defaults. Every check is
//! conservative: when a construct is not understood it produces no finding.

use std::collections::HashSet;

use crate::java::{self, JavaIndex, SymbolKind, TokKind, Token};
use crate::model::SemanticModel;

pub(crate) struct Finding {
    pub start: usize,
    pub end: usize,
    pub code: &'static str,
    pub suffix: &'static str,
    pub severity: u64,
    pub message: String,
}

fn push(
    out: &mut Vec<Finding>,
    start: usize,
    end: usize,
    code: &'static str,
    suffix: &'static str,
    message: impl Into<String>,
) {
    out.push(Finding {
        start,
        end: end.max(start),
        code,
        suffix,
        severity: 2,
        message: message.into(),
    });
}

pub(crate) fn is_inspection_suffix(suffix: &str) -> bool {
    matches!(
        suffix,
        "rawTypeReference"
            | "uncheckedTypeOperation"
            | "deprecation"
            | "missingOverrideAnnotation"
            | "nullReference"
            | "potentialNullReference"
            | "fallthroughCase"
            | "indirectStaticAccess"
            | "hiddenCatchBlock"
            | "parameterAssignment"
            | "unusedParameter"
            | "unusedTypeParameter"
            | "unnecessaryElse"
            | "unnecessarySemicolon"
            | "unusedObjectAllocation"
            | "missingSerialVersion"
            | "noEffectAssignment"
            | "redundantNullCheck"
            | "unnecessaryCast"
            | "unusedLabel"
    )
}

pub(crate) fn analyze(
    text: &str,
    index: &JavaIndex,
    model: Option<&SemanticModel>,
) -> Vec<Finding> {
    let mut out = Vec::new();
    if text.is_empty() {
        return out;
    }
    let tokens = &index.tokens;
    let line_has = |offset: usize, prefix: &str| {
        let start = text[..offset.min(text.len())]
            .rfind('\n')
            .map_or(0, |i| i + 1);
        text[start..offset.min(text.len())]
            .trim_start()
            .starts_with(prefix)
    };
    if let Some(model) = model {
        check_parameter_assignment(text, tokens, model, &mut out);
        check_indirect_static_access(text, model, &mut out);
        check_deprecation(model, &mut out);
        check_missing_override(text, model, &mut out);
        check_unused_parameters(text, tokens, model, &mut out);
        check_missing_serial_version(text, model, &mut out);
        check_null_checks(text, tokens, model, &mut out);
        check_unused_type_parameters(text, tokens, model, &mut out);
    }
    check_unnecessary_semicolon(tokens, &mut out);
    check_unused_labels(text, tokens, &mut out);
    check_fallthrough_case(text, tokens, &mut out);
    check_hidden_catch(text, tokens, model, &mut out);
    check_raw_types(text, tokens, index, model, &line_has, &mut out);
    check_unchecked_casts(text, tokens, &line_has, &mut out);
    check_unnecessary_casts(text, tokens, &mut out);
    check_no_effect_assignment(text, tokens, &mut out);
    check_unused_object_allocation(text, tokens, &mut out);
    check_unnecessary_else(text, tokens, &mut out);
    out
}

fn floor_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn token_ident<'a>(text: &'a str, token: &Token) -> &'a str {
    java::token_text(text, token)
}

fn in_span(span: (usize, usize), start: usize, end: usize) -> bool {
    start >= span.0 && end <= span.1
}

fn check_parameter_assignment(
    text: &str,
    tokens: &[Token],
    model: &SemanticModel,
    out: &mut Vec<Finding>,
) {
    for signature in &model.signatures {
        let Some(body) = signature.body_span else {
            continue;
        };
        for param in &signature.params {
            if param.name.is_empty() {
                continue;
            }
            for (i, token) in tokens.iter().enumerate() {
                if token.kind != TokKind::Ident
                    || !in_span(body, token.start, token.end)
                    || token_ident(text, token) != param.name
                {
                    continue;
                }
                if i > 0 && tokens[i - 1].kind == TokKind::Dot {
                    continue;
                }
                let after = &text[token.end..body.1.min(text.len())];
                let after = after.trim_start();
                let before = &text[body.0..token.start];
                let before_trimmed = before.trim_end();
                let assignment = after.starts_with('=') && !after.starts_with("==")
                    || after.starts_with("+=")
                    || after.starts_with("-=")
                    || after.starts_with("*=")
                    || after.starts_with("/=")
                    || after.starts_with("%=")
                    || after.starts_with("&=")
                    || after.starts_with("|=")
                    || after.starts_with("^=")
                    || after.starts_with("<<=")
                    || after.starts_with(">>=")
                    || after.starts_with(">>>=")
                    || after.starts_with("++")
                    || after.starts_with("--")
                    || before_trimmed.ends_with("++")
                    || before_trimmed.ends_with("--");
                if assignment {
                    push(
                        out,
                        token.start,
                        token.end + 1.min(text.len() - token.end),
                        "parameter-assignment",
                        "parameterAssignment",
                        format!("The parameter '{}' should not be assigned", param.name),
                    );
                    break;
                }
            }
        }
    }
}

fn workspace_type_has_static_member(name: &str, member: &str) -> Option<bool> {
    let (_, model, index) = crate::semantic::resolve_fqn_type(name)?;
    let ty = model.types.get(index)?;
    ty.members
        .iter()
        .find(|m| m.name == member && m.kind != SymbolKind::Constructor)
        .map(|m| m.is_static)
}

fn check_indirect_static_access(text: &str, model: &SemanticModel, out: &mut Vec<Finding>) {
    for call in &model.calls {
        if call.is_constructor || call.receiver_chain.is_none() {
            continue;
        }
        let Some(target) = call.target_type.as_deref() else {
            continue;
        };
        let simple = target.rsplit('.').next().unwrap_or(target);
        let same_file = model.types.iter().find(|ty| ty.name == simple);
        let is_static = if let Some(ty) = same_file {
            ty.members
                .iter()
                .find(|m| m.name == call.name && m.kind == SymbolKind::Method)
                .map(|m| m.is_static)
        } else {
            workspace_type_has_static_member(target, &call.name)
        };
        if is_static == Some(true) {
            push(
                out,
                call.name_start,
                call.name_end,
                "indirect-static-access",
                "indirectStaticAccess",
                format!(
                    "The static method {}() should be accessed in a static way",
                    call.name
                ),
            );
        }
    }
    let _ = text;
}

fn check_deprecation(model: &SemanticModel, out: &mut Vec<Finding>) {
    let Some(analysis) = model.analysis.as_ref() else {
        return;
    };
    for call in &analysis.calls {
        if let Some(chosen) = &call.chosen
            && chosen.member.is_deprecated
        {
            push(
                out,
                call.name_start,
                call.name_end,
                "deprecation",
                "deprecation",
                format!(
                    "The method {}() from the type {} is deprecated",
                    call.name, call.owner_name
                ),
            );
        }
    }
    for call in &model.calls {
        if call.is_constructor {
            continue;
        }
        let Some(target) = call.target_type.as_deref() else {
            continue;
        };
        let simple = target.rsplit('.').next().unwrap_or(target);
        let deprecated = model
            .types
            .iter()
            .find(|ty| ty.name == simple)
            .is_some_and(|ty| {
                ty.members.iter().any(|member| {
                    member.kind == crate::java::SymbolKind::Method
                        && member.name == call.name
                        && member.is_deprecated
                })
            });
        if deprecated
            && !out.iter().any(|finding| {
                finding.code == "deprecation"
                    && finding.start <= call.name_start
                    && finding.end >= call.name_end
            })
        {
            push(
                out,
                call.name_start,
                call.name_end,
                "deprecation",
                "deprecation",
                format!(
                    "The method {}() from the type {} is deprecated",
                    call.name, simple
                ),
            );
        }
    }
}

fn type_has_method(
    package: &str,
    imports: &[crate::model::ImportInfo],
    type_name: &str,
    method: &str,
    param_count: usize,
    depth: usize,
) -> Option<bool> {
    if depth > 4 {
        return None;
    }
    let simple = type_name.rsplit('.').next().unwrap_or(type_name);
    if matches!(simple, "Object") {
        return Some(matches!(
            (method, param_count),
            ("toString", 0) | ("hashCode", 0) | ("equals", 1) | ("clone", 0) | ("finalize", 0)
        ));
    }
    if let Some((_, model, index, _)) =
        crate::semantic::resolve_type_in_scope(package, imports, type_name)
    {
        let ty = model.types.get(index)?;
        let mut found = false;
        for member in &ty.members {
            if member.kind != SymbolKind::Method
                || member.name != method
                || member.is_static
                || member.is_private
            {
                continue;
            }
            let count = member_params(&member.detail).len();
            if count == param_count {
                found = true;
                break;
            }
        }
        if found {
            return Some(true);
        }
        for base in &ty.supertypes {
            if let Some(result) = type_has_method(
                &model.package,
                &model.import_decls,
                base,
                method,
                param_count,
                depth + 1,
            ) && result
            {
                return Some(true);
            }
        }
        return Some(false);
    }
    None
}

fn member_params(detail: &str) -> Vec<String> {
    let Some(open) = detail.find('(') else {
        return Vec::new();
    };
    let Some(close) = detail.rfind(')') else {
        return Vec::new();
    };
    if close <= open {
        return Vec::new();
    }
    let inner = detail[open + 1..close].trim();
    if inner.is_empty() {
        return Vec::new();
    }
    inner.split(',').map(str::to_owned).collect()
}

fn check_missing_override(text: &str, model: &SemanticModel, out: &mut Vec<Finding>) {
    for ty in &model.types {
        if ty.kind == SymbolKind::Interface {
            continue;
        }
        for member in &ty.members {
            if member.kind != SymbolKind::Method
                || member.is_static
                || member.is_private
                || !text[..member.name_start.min(text.len())].contains('{')
            {
                continue;
            }
            let header_start = text[..member.name_start.min(text.len())]
                .rfind([';', '}', '{', '\n'])
                .map_or(0, |i| i + 1);
            let window_start = floor_boundary(text, header_start.saturating_sub(200));
            let before = &text[window_start..member.name_start.min(text.len())];
            if before.contains("@Override") {
                continue;
            }
            let count = member_params(&member.detail).len();
            let mut inherited = false;
            for base in &ty.supertypes {
                if matches!(
                    type_has_method(
                        &model.package,
                        &model.import_decls,
                        base,
                        &member.name,
                        count,
                        0
                    ),
                    Some(true)
                ) {
                    inherited = true;
                    break;
                }
            }
            if !inherited && matches!(member.name.as_str(), "toString" | "hashCode" | "equals") {
                let expected = if member.name == "equals" { 1 } else { 0 };
                inherited = count == expected;
            }
            if inherited {
                push(
                    out,
                    member.name_start,
                    member.name_end,
                    "missing-override",
                    "missingOverrideAnnotation",
                    format!(
                        "The method '{}' is not annotated with @Override",
                        member.name
                    ),
                );
            }
        }
    }
}

fn check_unused_parameters(
    text: &str,
    tokens: &[Token],
    model: &SemanticModel,
    out: &mut Vec<Finding>,
) {
    for signature in &model.signatures {
        let Some(body) = signature.body_span else {
            continue;
        };
        if body.1 <= body.0 || signature.params.is_empty() {
            continue;
        }
        let header_start = text[..signature.name_start.min(text.len())]
            .rfind([';', '}', '{', '\n'])
            .map_or(0, |i| i + 1);
        let before = &text[floor_boundary(text, header_start.saturating_sub(120))
            ..signature.name_start.min(text.len())];
        if before.contains("@Override") || before.contains("abstract") {
            continue;
        }
        for param in &signature.params {
            if param.name.is_empty() {
                continue;
            }
            let used = tokens.iter().any(|token| {
                token.kind == TokKind::Ident
                    && in_span(body, token.start, token.end)
                    && token_ident(text, token) == param.name
            });
            if used {
                continue;
            }
            if let Some(token) = tokens.iter().find(|token| {
                token.kind == TokKind::Ident
                    && token.end <= signature.body_span.map_or(0, |(start, _)| start)
                    && token.start >= signature.params_span.0
                    && token_ident(text, token) == param.name
            }) {
                push(
                    out,
                    token.start,
                    token.end,
                    "unused-parameter",
                    "unusedParameter",
                    format!("The value of the parameter '{}' is not used", param.name),
                );
            }
        }
    }
}

fn check_missing_serial_version(text: &str, model: &SemanticModel, out: &mut Vec<Finding>) {
    for ty in &model.types {
        if ty.kind != SymbolKind::Class || ty.is_abstract {
            continue;
        }
        let serializable = ty.supertypes.iter().any(|base| {
            let simple = base.rsplit('.').next().unwrap_or(base);
            if simple == "Serializable" {
                return true;
            }
            crate::semantic::resolve_type_in_scope(&model.package, &model.import_decls, base)
                .is_some_and(|(_, model, index, _)| {
                    model
                        .types
                        .get(index)
                        .is_some_and(|base| base.name == "Serializable")
                })
        });
        if !serializable {
            continue;
        }
        if ty.members.iter().any(|m| m.name == "serialVersionUID") {
            continue;
        }
        let name_text = text.get(ty.name_start..ty.name_end).unwrap_or(&ty.name);
        if name_text != ty.name {
            continue;
        }
        push(
            out,
            ty.name_start,
            ty.name_end,
            "missing-serial-version",
            "missingSerialVersion",
            format!(
                "The serializable class {} does not declare a static final serialVersionUID field",
                ty.name
            ),
        );
    }
}

fn check_null_checks(text: &str, tokens: &[Token], model: &SemanticModel, out: &mut Vec<Finding>) {
    for decl in &model.var_decls {
        if decl.is_field || decl.name.is_empty() {
            continue;
        }
        let Some(init) = decl.init_span else {
            continue;
        };
        let init_text = text.get(init.0..init.1).unwrap_or("").trim();
        if init_text.is_empty() {
            continue;
        }
        let is_null = init_text == "null";
        let non_null = init_text.starts_with("new ")
            || init_text.starts_with('"')
            || init_text.starts_with('\'')
            || init_text == "this"
            || init_text.starts_with("List.of(")
            || init_text.starts_with("Set.of(")
            || init_text.starts_with("Map.of(");
        if !is_null && !non_null {
            continue;
        }
        if is_null {
            // Definite null dereference before any assignment to the variable.
            for (i, token) in tokens.iter().enumerate() {
                if token.kind != TokKind::Ident
                    || token.start <= init.1
                    || token_ident(text, token) != decl.name
                {
                    continue;
                }
                if i > 0 && tokens[i - 1].kind == TokKind::Dot {
                    continue;
                }
                let rest = text[token.end..].trim_start();
                if rest.starts_with('.') || rest.starts_with('[') {
                    push(
                        out,
                        token.start,
                        token.end,
                        "null-reference",
                        "nullReference",
                        format!(
                            "Null pointer access: the variable {} can only be null at this location",
                            decl.name
                        ),
                    );
                    break;
                }
                if rest.starts_with('=') && !rest.starts_with("==") {
                    break;
                }
            }
        } else {
            // Certain redundant null check on a local known to be non-null.
            for (i, token) in tokens.iter().enumerate() {
                if token.kind != TokKind::Ident
                    || token.start <= init.1
                    || token_ident(text, token) != decl.name
                {
                    continue;
                }
                if i > 0 && tokens[i - 1].kind == TokKind::Dot {
                    continue;
                }
                let rest = text[token.end..].trim_start();
                if rest.starts_with('=') && !rest.starts_with("==") {
                    break;
                }
                if (rest.starts_with("==") || rest.starts_with("!="))
                    && rest[2..].trim_start().starts_with("null")
                {
                    push(
                        out,
                        token.start,
                        token.end,
                        "redundant-null-check",
                        "redundantNullCheck",
                        format!(
                            "Redundant null check: The variable {} cannot be null at this location",
                            decl.name
                        ),
                    );
                    break;
                }
            }
        }
    }
}

fn check_unused_type_parameters(
    text: &str,
    tokens: &[Token],
    model: &SemanticModel,
    out: &mut Vec<Finding>,
) {
    for ty in &model.types {
        for param in &ty.type_params {
            if param.is_empty() {
                continue;
            }
            let mut count = 0usize;
            for token in tokens {
                if token.kind == TokKind::Ident && token_ident(text, token) == param {
                    count += 1;
                }
            }
            if count == 1 {
                let start = tokens
                    .iter()
                    .find(|t| t.kind == TokKind::Ident && token_ident(text, t) == param)
                    .map_or(0, |t| t.start);
                let end = start + param.len();
                push(
                    out,
                    start,
                    end,
                    "unused-type-parameter",
                    "unusedTypeParameter",
                    format!("The type parameter {param} is never used"),
                );
                let _ = ty;
            }
        }
    }
}

fn check_unnecessary_semicolon(tokens: &[Token], out: &mut Vec<Finding>) {
    let mut parens = 0usize;
    for (i, token) in tokens.iter().enumerate() {
        match token.kind {
            TokKind::LParen => parens += 1,
            TokKind::RParen => parens = parens.saturating_sub(1),
            TokKind::Semicolon if parens == 0 => {
                if let Some(previous) = i.checked_sub(1).and_then(|i| tokens.get(i))
                    && matches!(
                        previous.kind,
                        TokKind::Semicolon | TokKind::LBrace | TokKind::RBrace | TokKind::Comma
                    )
                {
                    push(
                        out,
                        token.start,
                        token.end,
                        "unnecessary-semicolon",
                        "unnecessarySemicolon",
                        "Unnecessary semicolon",
                    );
                }
            }
            _ => {}
        }
    }
}

fn check_unused_labels(text: &str, tokens: &[Token], out: &mut Vec<Finding>) {
    for (i, token) in tokens.iter().enumerate() {
        if token.kind != TokKind::Ident {
            continue;
        }
        let Some(next) = tokens.get(i + 1) else {
            continue;
        };
        if next.kind != TokKind::Colon {
            continue;
        }
        let label = token_ident(text, token);
        if matches!(label, "case" | "default") {
            continue;
        }
        if i > 0 {
            let prev = token_ident(text, &tokens[i - 1]);
            if matches!(prev, "case" | "default") {
                continue;
            }
            if !matches!(
                tokens[i - 1].kind,
                TokKind::LBrace | TokKind::RBrace | TokKind::Semicolon | TokKind::Colon
            ) && tokens[i - 1].kind != TokKind::Ident
            {
                continue;
            }
            if tokens[i - 1].kind == TokKind::Ident {
                continue;
            }
        }
        let used = tokens.iter().enumerate().any(|(j, other)| {
            if other.kind != TokKind::Ident || token_ident(text, other) != label {
                return false;
            }
            if j == i {
                return false;
            }
            if j == 0 {
                return false;
            }
            let prev = token_ident(text, &tokens[j - 1]);
            prev == "break" || prev == "continue"
        });
        if !used {
            push(
                out,
                token.start,
                token.end,
                "unused-label",
                "unusedLabel",
                format!("The label {label} is never used"),
            );
        }
    }
}

fn check_fallthrough_case(text: &str, tokens: &[Token], out: &mut Vec<Finding>) {
    let mut cases: Vec<(usize, usize, bool)> = Vec::new();
    let mut i = 0usize;
    while i < tokens.len() {
        let word = if tokens[i].kind == TokKind::Ident {
            token_ident(text, &tokens[i])
        } else {
            ""
        };
        if word == "case" || word == "default" {
            // Find the label colon or arrow.
            let mut j = i + 1;
            let mut parens = 0usize;
            let mut arrow = false;
            while j < tokens.len() {
                if parens == 0 && text[tokens[j].start..].starts_with("->") {
                    arrow = true;
                    break;
                }
                if parens == 0
                    && j > i
                    && let Some(gap) = text.get(tokens[j - 1].end..tokens[j].start)
                    && gap.contains("->")
                {
                    arrow = true;
                    break;
                }
                match tokens[j].kind {
                    TokKind::LParen => parens += 1,
                    TokKind::RParen => parens = parens.saturating_sub(1),
                    TokKind::Colon if parens == 0 => break,
                    _ => {}
                }
                j += 1;
            }
            if j < tokens.len() {
                cases.push((
                    tokens[i].start,
                    tokens.get(j).map_or(tokens[i].end, |t| t.end),
                    arrow,
                ));
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    for pair in cases.windows(2) {
        let (start, end, arrow) = pair[0];
        let (next_start, _, next_arrow) = pair[1];
        if arrow || next_arrow && next_start == start {
            continue;
        }
        let arm = &text[end..next_start.min(text.len())];
        let trimmed = arm.trim();
        if trimmed.is_empty() || trimmed.starts_with("->") {
            continue;
        }
        let has_exit = ["break", "return", "throw", "continue", "yield"]
            .iter()
            .any(|keyword| {
                arm.split(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
                    .any(|word| word == *keyword)
            });
        if !has_exit {
            push(
                out,
                next_start,
                next_start + 1,
                "fallthrough-case",
                "fallthroughCase",
                "Switch case may be entered directly by a value and fall through",
            );
        }
    }
}

fn check_hidden_catch(
    text: &str,
    _tokens: &[Token],
    model: Option<&SemanticModel>,
    out: &mut Vec<Finding>,
) {
    let mut catches: Vec<Vec<(usize, String)>> = Vec::new();
    let bytes = text.as_bytes();
    let mut search = 0usize;
    while let Some(found) = text[search..].find("catch") {
        let start = search + found;
        let before_ok =
            start == 0 || !(bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
        let after = start + 5;
        if !before_ok
            || (after < bytes.len()
                && (bytes[after].is_ascii_alphanumeric() || bytes[after] == b'_'))
        {
            search = after;
            continue;
        }
        let mut i = after;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'(' {
            search = after;
            continue;
        }
        let open = i;
        let mut depth = 0usize;
        let mut close = open;
        while close < bytes.len() {
            match bytes[close] {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            close += 1;
        }
        if close >= bytes.len() {
            break;
        }
        let inner = &text[open + 1..close];
        let mut idents: Vec<(usize, String)> = Vec::new();
        let mut pos = 0usize;
        while pos < inner.len() {
            let ch = inner[pos..].chars().next().unwrap();
            if ch.is_alphabetic() || ch == '_' || ch == '$' {
                let id_start = pos;
                pos += ch.len_utf8();
                while pos < inner.len() {
                    let next = inner[pos..].chars().next().unwrap();
                    if next.is_alphanumeric() || next == '_' || next == '$' {
                        pos += next.len_utf8();
                    } else {
                        break;
                    }
                }
                idents.push((open + 1 + id_start, inner[id_start..pos].to_owned()));
            } else {
                pos += ch.len_utf8();
            }
        }
        // The last identifier is the catch parameter; the rest are exception types.
        if idents.len() >= 2 {
            idents.pop();
            // For multi-catch `A | B e` keep every identifier; qualified names lose
            // their package but the simple name suffix still resolves.
            catches.push(idents);
        }
        search = close + 1;
    }
    let Some(model) = model else {
        return;
    };
    for later_clause in 0..catches.len() {
        for earlier_clause in 0..later_clause {
            for later in &catches[later_clause] {
                if let Some(earlier) = catches[earlier_clause].iter().find(|earlier| {
                    catch_contains(&model.package, &model.import_decls, &earlier.1, &later.1)
                }) {
                    push(
                        out,
                        later.0,
                        later.0 + later.1.len(),
                        "hidden-catch",
                        "hiddenCatchBlock",
                        format!(
                            "Unreachable catch block for {}. It is already handled by the catch block for {}",
                            later.1, earlier.1
                        ),
                    );
                }
            }
        }
        for later in 0..catches[later_clause].len() {
            for earlier in 0..later {
                if catch_contains(
                    &model.package,
                    &model.import_decls,
                    &catches[later_clause][earlier].1,
                    &catches[later_clause][later].1,
                ) {
                    push(
                        out,
                        catches[later_clause][later].0,
                        catches[later_clause][later].0 + catches[later_clause][later].1.len(),
                        "hidden-catch",
                        "hiddenCatchBlock",
                        format!(
                            "Unreachable catch block for {}. It is already handled by the catch block for {}",
                            catches[later_clause][later].1, catches[later_clause][earlier].1
                        ),
                    );
                }
            }
        }
    }
}

fn catch_contains(package: &str, imports: &[crate::model::ImportInfo], a: &str, b: &str) -> bool {
    if a == b || a.rsplit('.').next() == b.rsplit('.').next() {
        return true;
    }
    if let Some((_, model, index, _)) = crate::semantic::resolve_type_in_scope(package, imports, a)
        && let Some(ty) = model.types.get(index)
        && ty.supertypes.iter().any(|base| {
            base.rsplit('.').next() == b.rsplit('.').next()
                || catch_contains(&model.package, &model.import_decls, base, b)
        })
    {
        return true;
    }
    if let Some(ty) = crate::builtins::builtins().find_type(a)
        && ty.supertypes.iter().any(|base| {
            base.rsplit('.').next() == b.rsplit('.').next() || catch_contains("", &[], base, b)
        })
    {
        return true;
    }
    false
}

fn generic_type_names(model: Option<&SemanticModel>) -> HashSet<String> {
    let mut names = HashSet::new();
    if let Some(model) = model {
        for ty in &model.types {
            if !ty.type_params.is_empty() && ty.name != "<compact>" {
                names.insert(ty.name.clone());
            }
        }
    }
    for name in crate::builtins::generic_type_names() {
        names.insert(name);
    }
    names
}

fn check_raw_types(
    text: &str,
    tokens: &[Token],
    _index: &JavaIndex,
    model: Option<&SemanticModel>,
    line_has: &dyn Fn(usize, &str) -> bool,
    out: &mut Vec<Finding>,
) {
    let generic = generic_type_names(model);
    for (i, token) in tokens.iter().enumerate() {
        if token.kind != TokKind::Ident {
            continue;
        }
        let name = token_ident(text, token);
        if !generic.contains(name) {
            continue;
        }
        if line_has(token.start, "import ") || line_has(token.start, "package ") {
            continue;
        }
        if i > 0 {
            let prev = token_ident(text, &tokens[i - 1]);
            if matches!(prev, "class" | "interface" | "enum" | "record" | "new")
                || tokens[i - 1].kind == TokKind::Dot
            {
                continue;
            }
        }
        let Some(next) = tokens.get(i + 1) else {
            continue;
        };
        if next.kind == TokKind::Lt || next.kind == TokKind::LParen {
            continue;
        }
        if tokens
            .get(i.wrapping_sub(1))
            .is_some_and(|p| p.kind == TokKind::At)
        {
            continue;
        }
        // Only when it is clearly used as a type: followed by an identifier (declaration),
        // an array bracket, or a dot/comma in a declaration list.
        if next.kind != TokKind::Ident && next.kind != TokKind::LBracket {
            continue;
        }
        push(
            out,
            token.start,
            token.end,
            "raw-type",
            "rawTypeReference",
            format!(
                "The type {} is raw. References to generic type {} should be parameterized",
                name, name
            ),
        );
    }
}

fn check_unchecked_casts(
    text: &str,
    tokens: &[Token],
    line_has: &dyn Fn(usize, &str) -> bool,
    out: &mut Vec<Finding>,
) {
    for (i, token) in tokens.iter().enumerate() {
        if token.kind != TokKind::LParen || i + 3 >= tokens.len() {
            continue;
        }
        if line_has(token.start, "@SuppressWarnings") {
            continue;
        }
        let Some(name_token) = tokens.get(i + 1) else {
            continue;
        };
        if name_token.kind != TokKind::Ident {
            continue;
        }
        let Some(lt) = tokens.get(i + 2) else {
            continue;
        };
        if lt.kind != TokKind::Lt {
            continue;
        }
        // Find the matching `>` and `)`.
        let mut depth = 0usize;
        let mut j = i + 2;
        while j < tokens.len() {
            match tokens[j].kind {
                TokKind::Lt => depth += 1,
                TokKind::Gt => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            j += 1;
        }
        if j + 1 < tokens.len()
            && tokens[j + 1].kind == TokKind::RParen
            && tokens
                .get(j + 2)
                .is_some_and(|t| t.kind == TokKind::Ident || t.kind == TokKind::LParen)
        {
            let name = token_ident(text, name_token);
            let start = text[..token.start].rfind('\n').map_or(0, |n| n + 1);
            if line_has(token.start, "@SuppressWarnings") {
                continue;
            }
            let _ = start;
            push(
                out,
                token.start,
                tokens[j + 1].end,
                "unchecked-cast",
                "uncheckedTypeOperation",
                format!("Type safety: Unchecked cast to {}", name),
            );
        }
    }
}

fn check_unnecessary_casts(text: &str, tokens: &[Token], out: &mut Vec<Finding>) {
    for (i, token) in tokens.iter().enumerate() {
        if token.kind != TokKind::LParen || i + 3 >= tokens.len() {
            continue;
        }
        let Some(type_token) = tokens.get(i + 1) else {
            continue;
        };
        if type_token.kind != TokKind::Ident {
            continue;
        }
        if tokens.get(i + 2).map(|t| t.kind) != Some(TokKind::RParen) {
            continue;
        }
        let ty = token_ident(text, type_token);
        let rest = text[tokens[i + 2].end..].trim_start();
        let redundant = match ty {
            "String" => rest.starts_with('"'),
            "boolean" | "Boolean" => rest.starts_with("true") || rest.starts_with("false"),
            "int" | "Integer" => rest.chars().next().is_some_and(|c| c.is_ascii_digit()),
            "char" | "Character" => rest.starts_with('\''),
            _ => false,
        };
        if redundant {
            push(
                out,
                token.start,
                tokens[i + 2].end,
                "unnecessary-cast",
                "unnecessaryCast",
                format!("Unnecessary cast to type {}", ty),
            );
        }
    }
}

fn check_no_effect_assignment(text: &str, tokens: &[Token], out: &mut Vec<Finding>) {
    for i in 0..tokens.len().saturating_sub(3) {
        if tokens[i].kind != TokKind::Ident {
            continue;
        }
        if i > 0 && tokens[i - 1].kind == TokKind::Dot {
            continue;
        }
        let name = token_ident(text, &tokens[i]);
        let after = text[tokens[i].end..].trim_start();
        if !after.starts_with('=') || after.starts_with("==") {
            continue;
        }
        // Find next token after the `=` by scanning tokens in the gap.
        let Some(eq_index) = (i + 1..tokens.len())
            .find(|&j| tokens[j].start >= tokens[i].end && tokens[j].kind == TokKind::Equals)
        else {
            continue;
        };
        let Some(rhs) = tokens.get(eq_index + 1) else {
            continue;
        };
        if rhs.kind != TokKind::Ident || token_ident(text, rhs) != name {
            continue;
        }
        let after_rhs = text[rhs.end..].trim_start();
        if after_rhs.starts_with(';') || after_rhs.starts_with(',') || after_rhs.starts_with(')') {
            push(
                out,
                tokens[i].start,
                rhs.end,
                "no-effect-assignment",
                "noEffectAssignment",
                format!("The assignment to variable {} has no effect", name),
            );
        }
    }
}

fn check_unused_object_allocation(text: &str, tokens: &[Token], out: &mut Vec<Finding>) {
    for i in 0..tokens.len().saturating_sub(4) {
        if tokens[i].kind != TokKind::Ident || token_ident(text, &tokens[i]) != "new" {
            continue;
        }
        let Some(class) = tokens.get(i + 1) else {
            continue;
        };
        if class.kind != TokKind::Ident {
            continue;
        }
        let before = text[..tokens[i].start].trim_end();
        if !(before.ends_with(';')
            || before.ends_with('{')
            || before.ends_with('}')
            || before.is_empty())
        {
            continue;
        }
        let mut j = i + 2;
        if tokens.get(j).is_some_and(|t| t.kind == TokKind::Lt) {
            let mut depth = 0usize;
            while j < tokens.len() {
                match tokens[j].kind {
                    TokKind::Lt => depth += 1,
                    TokKind::Gt => {
                        depth -= 1;
                        if depth == 0 {
                            j += 1;
                            break;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
        }
        if tokens.get(j).map(|t| t.kind) != Some(TokKind::LParen) {
            continue;
        }
        let mut paren = 0usize;
        while j < tokens.len() {
            match tokens[j].kind {
                TokKind::LParen => paren += 1,
                TokKind::RParen => {
                    paren -= 1;
                    if paren == 0 {
                        j += 1;
                        break;
                    }
                }
                _ => {}
            }
            j += 1;
        }
        if tokens.get(j).map(|t| t.kind) == Some(TokKind::Semicolon) {
            push(
                out,
                tokens[i].start,
                tokens[j].end,
                "unused-object-allocation",
                "unusedObjectAllocation",
                "The allocated object is never used",
            );
        }
    }
}

fn check_unnecessary_else(text: &str, tokens: &[Token], out: &mut Vec<Finding>) {
    for (i, token) in tokens.iter().enumerate() {
        if token.kind != TokKind::Ident || token_ident(text, token) != "else" {
            continue;
        }
        if i + 1 < tokens.len() && token_ident(text, &tokens[i + 1]) == "if" {
            continue;
        }
        let Some(prev) = i.checked_sub(1).and_then(|j| tokens.get(j)) else {
            continue;
        };
        if prev.kind != TokKind::RBrace {
            continue;
        }
        let mut depth = 0usize;
        let mut open = None;
        for j in (0..i).rev() {
            match tokens[j].kind {
                TokKind::RBrace => depth += 1,
                TokKind::LBrace => {
                    depth -= 1;
                    if depth == 0 {
                        open = Some(j);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(open) = open else { continue };
        let block = &text[tokens[open].end..prev.start];
        let exits = block
            .split(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
            .any(|word| matches!(word, "return" | "throw" | "break" | "continue"));
        if exits {
            push(
                out,
                token.start,
                token.end,
                "unnecessary-else",
                "unnecessaryElse",
                "Unnecessary 'else' clause",
            );
        }
    }
}
