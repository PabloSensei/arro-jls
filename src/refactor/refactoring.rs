//! Refactorings behind `java/inferSelection`, `java/getRefactorEdit`,
//! `java/action.applyRefactoringCommand`, `java/checkExtractInterfaceStatus`
//! and `java/getChangeSignatureInfo`.

#![allow(
    clippy::needless_lifetimes,
    clippy::unnecessary_min_or_max,
    clippy::if_same_then_else,
    clippy::trim_split_whitespace
)]
use super::*;
use crate::model::{MemberType, ParamSite, SignatureInfo, TypeInfo};

fn context_of<'a>(params: &'a Value) -> &'a Value {
    if params.get("textDocument").is_some() {
        params
    } else {
        params.get("context").unwrap_or(params)
    }
}

fn context_snapshot(server: &mut Server, params: &Value) -> Option<(Snapshot, usize, usize)> {
    let context = context_of(params);
    let uri = Snapshot::context_uri(context)?;
    let doc = snapshot(server, &uri)?;
    let start = doc.offset(context)?;
    let end = context
        .pointer("/range/end")
        .and_then(|value| serde_json::from_value::<Position>(value.clone()).ok())
        .map(|position| doc.lines.offset(&doc.text, position))
        .unwrap_or(start);
    Some((doc, start, end.max(start)))
}

fn unique_generated_name(text: &str, base: &str) -> String {
    let contains = |word: &str| {
        let mut rest = text;
        while let Some(index) = rest.find(word) {
            let before = rest[..index].chars().next_back();
            let after = rest[index + word.len()..].chars().next();
            let ok_before =
                before.is_none_or(|ch| !(ch.is_alphanumeric() || ch == '_' || ch == '$'));
            let ok_after = after.is_none_or(|ch| !(ch.is_alphanumeric() || ch == '_' || ch == '$'));
            if ok_before && ok_after {
                return true;
            }
            rest = &rest[index + 1..];
        }
        false
    };
    if !contains(base) {
        return base.to_owned();
    }
    let mut index = 2;
    loop {
        let candidate = format!("{base}{index}");
        if !contains(&candidate) {
            return candidate;
        }
        index += 1;
    }
}

fn contains_identifier(text: &str, word: &str) -> bool {
    let mut rest = text;
    while let Some(index) = rest.find(word) {
        let before = rest[..index].chars().next_back();
        let after = rest[index + word.len()..].chars().next();
        let ok_before = before.is_none_or(|ch| !(ch.is_alphanumeric() || ch == '_' || ch == '$'));
        let ok_after = after.is_none_or(|ch| !(ch.is_alphanumeric() || ch == '_' || ch == '$'));
        if ok_before && ok_after {
            return true;
        }
        rest = &rest[index + 1..];
    }
    false
}

fn literal_type(text: &str) -> Option<&'static str> {
    let text = text.trim();
    if text == "true" || text == "false" {
        return Some("boolean");
    }
    if text.starts_with('"') && text.ends_with('"') && text.len() >= 2 && !text.contains('+') {
        return Some("String");
    }
    if text.starts_with('\'') && text.ends_with('\'') && text.len() >= 3 && !text.contains('+') {
        return Some("char");
    }
    if text.starts_with('"') || text.starts_with('\'') {
        return None;
    }
    let body = text.strip_prefix('-').unwrap_or(text);
    let first = body.chars().next()?;
    if !first.is_ascii_digit() && first != '.' {
        return None;
    }
    if !body
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | 'x' | 'X' | '+' | '-'))
        || body.matches(['+', '-']).count() > 0
        || body.matches('.').count() > 1
    {
        return None;
    }
    if body.ends_with('L') || body.ends_with('l') {
        return Some("long");
    }
    if body.ends_with('f') || body.ends_with('F') {
        return Some("float");
    }
    if body.ends_with('d') || body.ends_with('D') || body.contains('.') {
        return Some("double");
    }
    Some("int")
}

fn needs_parentheses(expression: &str) -> bool {
    let trimmed = expression.trim();
    trimmed.contains([
        '+', '-', '*', '/', '%', '&', '|', '^', '<', '>', '=', '?', ':',
    ]) && !(trimmed.starts_with('(') && trimmed.ends_with(')'))
}

fn indentation_at(text: &str, offset: usize) -> String {
    let line_start = text[..offset.min(text.len())]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    text[line_start..offset.min(text.len())]
        .chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .collect()
}

fn apply_byte_edits(text: &str, edits: &[(usize, usize, String)]) -> String {
    let mut sorted = edits.to_vec();
    sorted.sort_by_key(|edit| (edit.0, edit.1));
    let mut output = text.to_owned();
    for (start, end, replacement) in sorted.into_iter().rev() {
        let start = start.min(output.len());
        let end = end.min(output.len()).max(start);
        output.replace_range(start..end, &replacement);
    }
    output
}

fn edits_values(doc: &Snapshot, edits: &[(usize, usize, String)]) -> Vec<Value> {
    let mut sorted = edits.to_vec();
    sorted.sort_by_key(|edit| (edit.0, edit.1));
    sorted
        .into_iter()
        .map(|(start, end, text)| doc.edit(start, end, text))
        .collect()
}

fn utf16_offset(text: &str, byte: usize) -> usize {
    text[..byte.min(text.len())].encode_utf16().count()
}

fn rename_command(uri: &str, text: &str, byte_start: usize, name: &str) -> Value {
    json!({
        "title": "Rename",
        "command": "java.action.rename",
        "arguments": [{
            "uri": uri,
            "offset": utf16_offset(text, byte_start),
            "length": name.encode_utf16().count()
        }]
    })
}

fn find_new_name_offset(text: &str, name: &str, near: usize) -> Option<usize> {
    let start = near
        .saturating_sub(text.len().saturating_sub(near).min(0))
        .min(text.len());
    let _ = start;
    text.find(name)
}

fn enclosing_signature<'a>(
    model: &'a SemanticModel,
    start: usize,
    end: usize,
) -> Option<&'a SignatureInfo> {
    model.signatures.iter().find(|signature| {
        signature
            .body_span
            .is_some_and(|(body_start, body_end)| start >= body_start && end <= body_end)
    })
}

fn expression_type(doc: &Snapshot, start: usize, end: usize) -> Option<String> {
    let model = doc.model.as_ref()?;
    if let Some(analysis) = &model.analysis {
        let mut candidates: Vec<&crate::typeinfer::ExprTypeRecord> = analysis
            .exprs
            .iter()
            .filter(|expr| expr.start < end && start < expr.end)
            .collect();
        candidates.sort_by_key(|expr| expr.end.saturating_sub(expr.start));
        for expr in candidates {
            if !crate::types::is_unknown(expr.ty) {
                return Some(crate::types::render_type(expr.ty));
            }
        }
        for call in &analysis.calls {
            if call.name_start < end
                && start < call.paren_end
                && !crate::types::is_unknown(call.return_ty)
            {
                return Some(crate::types::render_type(call.return_ty));
            }
        }
        for field in &analysis.fields {
            if field.name_start >= start
                && field.name_end <= end
                && !crate::types::is_unknown(field.ty)
            {
                return Some(crate::types::render_type(field.ty));
            }
        }
    }
    let trimmed = doc.text.get(start..end)?.trim();
    if let Some(ty) = literal_type(trimmed) {
        return Some(ty.to_owned());
    }
    if trimmed
        .chars()
        .all(|ch| ch.is_alphanumeric() || ch == '_' || ch == '$')
    {
        if let Some(display) = model.variable_type_display(trimmed, start) {
            return Some(display);
        }
    }
    None
}

fn pure_expression(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty()
        || trimmed.contains('(')
        || trimmed.contains(')')
        || trimmed.contains('=')
        || trimmed.contains("++")
        || trimmed.contains("--")
        || trimmed.contains("new ")
        || trimmed.contains('?')
        || trimmed.contains(',')
        || trimmed.contains('{')
        || trimmed.contains('}')
        || trimmed.contains(';')
    {
        return false;
    }
    true
}

struct ExtractResult {
    edits: Vec<(usize, usize, String)>,
    name: String,
}

fn extract_variable_edits(
    doc: &Snapshot,
    start: usize,
    end: usize,
    replace_all: bool,
) -> Result<ExtractResult, String> {
    let text = &doc.text;
    let trimmed = text.get(start..end).ok_or("Invalid selection")?.trim();
    if trimmed.is_empty() {
        return Err("Nothing is selected".to_owned());
    }
    if trimmed.contains('\n')
        || trimmed.contains(';')
        || trimmed.contains('{')
        || trimmed.contains('}')
    {
        return Err("The selection is not an expression".to_owned());
    }
    if replace_all && !pure_expression(trimmed) {
        return Err("The expression has side effects and cannot be replaced everywhere".to_owned());
    }
    let name = unique_generated_name(text, "extracted");
    let line_start = text[..start].rfind('\n').map_or(0, |index| index + 1);
    let before = &text[line_start..start];
    if before.chars().filter(|ch| *ch == '(').count()
        > before.chars().filter(|ch| *ch == ')').count()
        && before.trim_start().starts_with("for (")
    {
        return Err("Cannot extract from a for-loop header".to_owned());
    }
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    if let Some(delimiter) = before.rfind([';', '{', '}']) {
        let insertion = line_start + delimiter + 1;
        if insertion == start {
            edits.push((start, end, format!("var {name} = {trimmed}; {name}")));
        } else {
            edits.push((insertion, insertion, format!(" var {name} = {trimmed};")));
            edits.push((start, end, name.clone()));
        }
    } else {
        let indent = indentation_at(text, start);
        if line_start == start {
            edits.push((
                start,
                end,
                format!("{indent}var {name} = {trimmed};\n{name}"),
            ));
        } else {
            edits.push((
                line_start,
                line_start,
                format!("{indent}var {name} = {trimmed};\n"),
            ));
            edits.push((start, end, name.clone()));
        }
    }
    if replace_all {
        // Replace every token-boundary occurrence of the expression inside the
        // enclosing method body. The selected occurrence is already replaced.
        let method_edge = doc.model.as_ref().and_then(|model| {
            model.signatures.iter().find_map(|signature| {
                let (body_start, body_end) = signature.body_span?;
                (start >= body_start && end <= body_end).then_some((body_start, body_end))
            })
        });
        if let Some((body_start, body_end)) = method_edge {
            let mut search = body_start;
            while let Some(relative) = text[search..body_end].find(trimmed) {
                let found_start = search + relative;
                let found_end = found_start + trimmed.len();
                search = found_end;
                if found_start == start || (found_start < end && start < found_end) {
                    continue;
                }
                let before_ok = found_start == 0
                    || !text[..found_start]
                        .chars()
                        .next_back()
                        .is_some_and(|ch| ch.is_alphanumeric() || ch == '_' || ch == '$');
                let after_ok = !text[found_end..]
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_alphanumeric() || ch == '_' || ch == '$');
                if before_ok && after_ok {
                    edits.push((found_start, found_end, name.clone()));
                }
            }
        }
    }
    Ok(ExtractResult { edits, name })
}

fn extract_constant_edits(
    doc: &Snapshot,
    model: &SemanticModel,
    start: usize,
    end: usize,
) -> Result<ExtractResult, String> {
    let text = &doc.text;
    let trimmed = text.get(start..end).ok_or("Invalid selection")?.trim();
    let literal_ty = literal_type(trimmed).ok_or("The selection is not a constant literal")?;
    let owner = doc.enclosing_type(start).ok_or("No enclosing type")?;
    let close_brace = text[..owner.span_end.min(text.len())]
        .rfind('}')
        .ok_or("No enclosing type")?;
    let close_line_start = text[..close_brace].rfind('\n').map_or(0, |index| index + 1);
    let close_indent: String = text[close_line_start..close_brace]
        .chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .collect();
    let member_indent = format!("{close_indent}    ");
    let name = unique_generated_name(text, "CONSTANT");
    let modifiers = if matches!(owner.kind, SymbolKind::Interface) {
        ""
    } else {
        "private static final "
    };
    let declaration = format!("{modifiers}{literal_ty} {name} = {trimmed};");
    let mut edits = Vec::new();
    if text[close_line_start..close_brace].trim().is_empty() {
        edits.push((
            close_line_start,
            close_line_start,
            format!("{member_indent}{declaration}\n"),
        ));
    } else {
        edits.push((close_brace, close_brace, format!(" {declaration} ")));
    }
    edits.push((start, end, name.clone()));
    let _ = model;
    Ok(ExtractResult { edits, name })
}

fn extract_method_edits(
    doc: &Snapshot,
    model: &SemanticModel,
    signature: &SignatureInfo,
    start: usize,
    end: usize,
) -> Result<ExtractResult, String> {
    let text = &doc.text;
    let trimmed = text.get(start..end).ok_or("Invalid selection")?.trim();
    if trimmed.is_empty() || !(trimmed.ends_with(';') || trimmed.ends_with('}')) {
        return Err("Select statements to extract".to_owned());
    }
    if ["return", "throw", "break", "continue", "yield"]
        .iter()
        .any(|keyword| contains_identifier(trimmed, keyword))
    {
        return Err(
            "Statements with return, throw, break, continue or yield cannot be extracted"
                .to_owned(),
        );
    }
    // A local declared inside the extracted statements and used afterwards
    // cannot be moved into a void method without changing the meaning.
    if let Some((body_start, body_end)) = signature.body_span {
        for decl in &model.var_decls {
            if decl.is_field
                || decl.name_start < start
                || decl.name_end > end
                || decl.name.is_empty()
            {
                continue;
            }
            for token in &doc.index.tokens {
                if token.kind != TokKind::Ident
                    || token.start < end.max(body_start)
                    || token.end > body_end
                    || java::token_text(&doc.text, token) != decl.name
                {
                    continue;
                }
                if model.resolve_local(&decl.name, token.start).is_some() {
                    return Err(format!(
                        "The extracted statements declare '{}', which is used afterwards",
                        decl.name
                    ));
                }
            }
        }
    }
    let mut locals: Vec<&crate::model::LocalSymbol> = Vec::new();
    for local in &model.locals {
        if local.scope_start <= start
            && end <= local.scope_end
            && contains_identifier(trimmed, &local.name)
            && !locals.iter().any(|existing| existing.name == local.name)
        {
            if local.type_display.is_empty() || local.type_display == "var" {
                return Err("The type of a captured local variable is unknown".to_owned());
            }
            // Only pass locals that are read, not assigned.
            if contains_identifier(trimmed, &format!("{} =", local.name))
                || contains_identifier(trimmed, &format!("{}.", local.name))
            {
                return Err("The extracted statements modify a local variable".to_owned());
            }
            locals.push(local);
        }
    }
    locals.sort_by_key(|local| local.name_start);
    let owner = model
        .types
        .iter()
        .find(|ty| ty.name == signature.owner && ty.span_start <= start && start <= ty.span_end)
        .ok_or("No enclosing type")?;
    let close_brace = text[..owner.span_end.min(text.len())]
        .rfind('}')
        .ok_or("No enclosing type")?;
    let close_line_start = text[..close_brace].rfind('\n').map_or(0, |index| index + 1);
    let close_indent: String = text[close_line_start..close_brace]
        .chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .collect();
    let member_indent = format!("{close_indent}    ");
    let body_indent = format!("{member_indent}    ");
    let original_line_start = text[..start].rfind('\n').map_or(0, |index| index + 1);
    let original_indent: String = text[original_line_start..]
        .chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .collect();
    let mut body_lines = Vec::new();
    for (index, line) in trimmed.lines().enumerate() {
        if index == 0 {
            body_lines.push(format!("{body_indent}{line}"));
        } else if line.trim().is_empty() {
            body_lines.push(String::new());
        } else {
            let rest = line.strip_prefix(original_indent.as_str()).unwrap_or(line);
            body_lines.push(format!("{body_indent}{rest}"));
        }
    }
    let name = unique_generated_name(text, "extracted");
    let params: Vec<String> = locals
        .iter()
        .map(|local| format!("{} {}", local.type_display, local.name))
        .collect();
    let args: Vec<&str> = locals.iter().map(|local| local.name.as_str()).collect();
    let static_kw = if signature.is_static { "static " } else { "" };
    let header = format!(
        "{member_indent}private {static_kw}void {name}({}) {{",
        params.join(", ")
    );
    let method_body = format!("{header}\n{}\n{member_indent}}}\n", body_lines.join("\n"));
    let mut edits = Vec::new();
    if text[close_line_start..close_brace].trim().is_empty() {
        edits.push((close_line_start, close_line_start, method_body));
    } else {
        edits.push((close_brace, close_brace, format!("\n{method_body}")));
    }
    edits.push((start, end, format!("{name}({});", args.join(", "))));
    Ok(ExtractResult { edits, name })
}

fn expression_references_local(
    doc: &Snapshot,
    model: &SemanticModel,
    start: usize,
    end: usize,
) -> bool {
    for token in &doc.index.tokens {
        if token.kind != TokKind::Ident || token.start < start || token.end > end {
            continue;
        }
        let word = java::token_text(&doc.text, token);
        if model.resolve_local(word, token.start).is_some() {
            return true;
        }
    }
    false
}

fn extract_field_edits(
    doc: &Snapshot,
    model: &SemanticModel,
    start: usize,
    end: usize,
) -> Result<ExtractResult, String> {
    let text = &doc.text;
    let trimmed = text.get(start..end).ok_or("Invalid selection")?.trim();
    if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains(';') {
        return Err("The selection is not an expression".to_owned());
    }
    let type_name = expression_type(doc, start, end)
        .or_else(|| literal_type(trimmed).map(str::to_owned))
        .ok_or("Cannot infer the type of the extracted field")?;
    if type_name == "var" || type_name.is_empty() {
        return Err("Cannot infer the type of the extracted field".to_owned());
    }
    let owner = doc.enclosing_type(start).ok_or("No enclosing type")?;
    let signature = model.signatures.iter().find(|signature| {
        signature
            .body_span
            .is_some_and(|(s, e)| start >= s && end <= e)
    });
    let is_static = signature.is_some_and(|signature| signature.is_static);
    let dynamic = expression_references_local(doc, model, start, end);
    if dynamic && matches!(owner.kind, SymbolKind::Interface) {
        return Err("Cannot extract a field initialized from a local into an interface".to_owned());
    }
    let close_brace = text[..owner.span_end.min(text.len())]
        .rfind('}')
        .ok_or("No enclosing type")?;
    let close_line_start = text[..close_brace].rfind('\n').map_or(0, |index| index + 1);
    let close_indent: String = text[close_line_start..close_brace]
        .chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .collect();
    let member_indent = format!("{close_indent}    ");
    let name = unique_generated_name(text, "extracted");
    let modifiers = if matches!(owner.kind, SymbolKind::Interface) {
        ""
    } else if is_static {
        "private static "
    } else {
        "private "
    };
    let declaration = if dynamic {
        format!("{modifiers}{type_name} {name};")
    } else if matches!(owner.kind, SymbolKind::Interface) {
        format!("{type_name} {name} = {trimmed};")
    } else {
        format!("{modifiers}final {type_name} {name} = {trimmed};")
    };
    let replacement = if dynamic {
        if is_static {
            format!("({name} = {trimmed})")
        } else {
            format!("(this.{name} = {trimmed})")
        }
    } else {
        name.clone()
    };
    let mut edits = Vec::new();
    if text[close_line_start..close_brace].trim().is_empty() {
        edits.push((
            close_line_start,
            close_line_start,
            format!("{member_indent}{declaration}\n"),
        ));
    } else {
        edits.push((close_brace, close_brace, format!(" {declaration} ")));
    }
    edits.push((start, end, replacement));
    Ok(ExtractResult { edits, name })
}

fn convert_variable_to_field_edits(
    doc: &Snapshot,
    model: &SemanticModel,
    offset: usize,
) -> Result<ExtractResult, String> {
    let text = &doc.text;
    let decl = model
        .var_decls
        .iter()
        .find(|decl| {
            !decl.is_field
                && offset >= decl.type_start
                && offset <= decl.name_end.max(decl.name_end)
        })
        .or_else(|| {
            model
                .var_decls
                .iter()
                .find(|decl| !decl.is_field && offset >= decl.name_start && offset <= decl.name_end)
        })
        .ok_or("No local variable at the caret")?;
    let mut type_display = decl.type_display.clone();
    if type_display == "var" || type_display.is_empty() {
        type_display = decl
            .init_span
            .and_then(|(s, e)| expression_type(doc, s, e))
            .ok_or("Cannot infer the type of the local variable")?;
    }
    if type_display == "var" || type_display.is_empty() {
        return Err("Cannot infer the type of the local variable".to_owned());
    }
    let owner = doc.enclosing_type(offset).ok_or("No enclosing type")?;
    if matches!(owner.kind, SymbolKind::Interface) {
        return Err("Cannot convert a local variable of an interface to a field".to_owned());
    }
    let signature = model.signatures.iter().find(|signature| {
        signature
            .body_span
            .is_some_and(|(s, e)| offset >= s && offset <= e)
    });
    let is_static = signature.is_some_and(|signature| signature.is_static);
    let line_start = text[..decl.type_start].rfind('\n').map_or(0, |i| i + 1);
    let statement_start = line_start;
    let semi = text[decl.name_end..]
        .find(';')
        .map(|index| decl.name_end + index)
        .ok_or("The declaration has no terminating semicolon")?;
    let mut remove_end = semi + 1;
    if text[remove_end..].starts_with("\r\n") {
        remove_end += 2;
    } else if text[remove_end..].starts_with('\n') || text[remove_end..].starts_with('\r') {
        remove_end += 1;
    }
    let indent = indentation_at(text, decl.type_start);
    let initializer = decl
        .init_span
        .map(|(s, e)| text[s..e].trim().to_owned())
        .unwrap_or_default();
    let name = decl.name.clone();
    let close_brace = text[..owner.span_end.min(text.len())]
        .rfind('}')
        .ok_or("No enclosing type")?;
    let close_line_start = text[..close_brace].rfind('\n').map_or(0, |i| i + 1);
    let close_indent: String = text[close_line_start..close_brace]
        .chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .collect();
    let member_indent = format!("{close_indent}    ");
    let modifiers = if is_static {
        "private static "
    } else {
        "private "
    };
    let declaration = format!("{modifiers}{type_display} {name};");
    let replacement = if initializer.is_empty() {
        String::new()
    } else {
        let target = if is_static {
            name.clone()
        } else {
            format!("this.{name}")
        };
        format!("{indent}{target} = {initializer};{}", doc.line_ending)
    };
    let mut edits = vec![(statement_start, remove_end, replacement)];
    if text[close_line_start..close_brace].trim().is_empty() {
        edits.push((
            close_line_start,
            close_line_start,
            format!("{member_indent}{declaration}\n"),
        ));
    } else {
        edits.push((close_brace, close_brace, format!(" {declaration} ")));
    }
    Ok(ExtractResult { edits, name })
}

fn code_for_extract(command: &str) -> Result<&'static str, String> {
    match command {
        "extractVariable" => Ok("refactor.extract.variable"),
        "introduceParameter" => Ok("refactor.introduce.parameter"),
        "extractConstant" => Ok("refactor.extract.constant"),
        "extractMethod" => Ok("refactor.extract.function"),
        "extractField" => Ok("refactor.extract.field"),
        "convertVariableToField" => Ok("refactor.extract.field"),
        "extractInterface" => Ok("refactor.extract.interface"),
        _ => Err(format!("unknown refactoring command: {command}")),
    }
}

fn edit_reply(doc: &Snapshot, result: ExtractResult, name_hint: bool) -> Value {
    let new_text = apply_byte_edits(&doc.text, &result.edits);
    let rename = if name_hint {
        find_new_name_offset(&new_text, &result.name, 0)
            .map(|offset| rename_command(&doc.uri, &new_text, offset, &result.name))
    } else {
        None
    };
    let mut reply = json!({
        "edit": text_edits(&doc.uri, edits_values(doc, &result.edits))
    });
    if let Some(rename) = rename {
        reply["command"] = rename;
    }
    reply
}

pub(super) fn code_action_extras(server: &mut Server, uri: &str, params: &Value) -> Vec<Value> {
    let Some(doc) = snapshot(server, uri) else {
        return Vec::new();
    };
    let Some(start_pos) = params
        .pointer("/range/start")
        .and_then(|value| serde_json::from_value::<Position>(value.clone()).ok())
    else {
        return Vec::new();
    };
    let end_pos = params
        .pointer("/range/end")
        .and_then(|value| serde_json::from_value::<Position>(value.clone()).ok())
        .unwrap_or(start_pos);
    let start = doc.lines.offset(&doc.text, start_pos);
    let end = doc.lines.offset(&doc.text, end_pos).max(start);
    let context = json!({
        "textDocument": {"uri": uri},
        "range": {
            "start": start_pos,
            "end": end_pos
        },
        "context": {"diagnostics": []}
    });
    let mut actions = Vec::new();
    if doc.model.as_ref().is_some_and(|model| {
        model.signatures.iter().any(|signature| {
            let (line_start, line_end) = signature_line_span(&doc, signature);
            start >= line_start && start <= line_end
        })
    }) {
        actions.push(json!({
            "title": "Change Signature...",
            "kind": "refactor.change.signature",
            "command": {
                "title": "Change Signature",
                "command": "java.action.applyRefactoringCommand",
                "arguments": ["changeSignature", context]
            }
        }));
    }
    if let Some((sel_start, sel_end, trimmed)) = trimmed_selection(&doc.text, start, end) {
        let in_method = doc.model.as_ref().is_some_and(|model| {
            model.signatures.iter().any(|signature| {
                signature.body_span.is_some_and(|(body_start, body_end)| {
                    sel_start >= body_start && sel_end <= body_end
                })
            })
        });
        if in_method && !trimmed.contains(';') && !trimmed.contains('{') && !trimmed.contains('}') {
            let mut param_context = context.clone();
            param_context["range"] = json!({
                "start": doc.lines.position(&doc.text, sel_start),
                "end": doc.lines.position(&doc.text, sel_end),
            });
            actions.push(json!({
                "title": "Introduce Parameter...",
                "kind": "refactor.introduce.parameter",
                "command": {
                    "title": "Introduce Parameter",
                    "command": "java.action.applyRefactoringCommand",
                    "arguments": ["introduceParameter", param_context]
                }
            }));
        }
        if !trimmed.contains('\n')
            && !trimmed.contains(';')
            && !trimmed.contains('{')
            && !trimmed.contains('}')
            && doc.enclosing_type(sel_start).is_some()
        {
            let mut field_context = context.clone();
            field_context["range"] = json!({
                "start": doc.lines.position(&doc.text, sel_start),
                "end": doc.lines.position(&doc.text, sel_end),
            });
            actions.push(json!({
                "title": "Extract Field...",
                "kind": "refactor.extract.field",
                "command": {
                    "title": "Extract Field",
                    "command": "java.action.applyRefactoringCommand",
                    "arguments": ["extractField", field_context, {"initializedScopes": ["Field initializer"]}]
                }
            }));
            if pure_expression(trimmed) {
                let name = unique_generated_name(&doc.text, "extracted");
                actions.push(json!({
                    "title": format!("Extract variable '{name}' (all occurrences)"),
                    "kind": "refactor.extract.variable",
                    "command": {
                        "title": "Extract Variable",
                        "command": "java.action.applyRefactoringCommand",
                        "arguments": ["extractVariable", field_context, {"replaceAll": true}]
                    }
                }));
            }
        }
    }
    if let Some(model) = doc.model.as_ref()
        && model
            .var_decls
            .iter()
            .any(|decl| !decl.is_field && start >= decl.type_start && start <= decl.name_end)
    {
        actions.push(json!({
            "title": "Convert to field...",
            "kind": "refactor.extract.field",
            "command": {
                "title": "Convert to Field",
                "command": "java.action.applyRefactoringCommand",
                "arguments": ["convertVariableToField", context, {"initializedScopes": ["Field initializer"]}]
            }
        }));
    }
    if let Some(ty) = doc.enclosing_type(start)
        && ty.kind == SymbolKind::Class
    {
        let line_start = doc.text[..ty.name_start].rfind('\n').map_or(0, |i| i + 1);
        let line_end = doc.text[ty.name_start..]
            .find('\n')
            .map_or(doc.text.len(), |i| ty.name_start + i);
        if start >= line_start && start <= line_end {
            actions.push(json!({
                "title": "Extract Interface...",
                "kind": "refactor.extract.interface",
                "command": {
                    "title": "Extract Interface",
                    "command": "java.action.applyRefactoringCommand",
                    "arguments": ["extractInterface", context]
                }
            }));
        }
    }
    actions
}

pub(super) fn infer_selection(server: &mut Server, params: &Value) -> Value {
    let command = params
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("extractVariable");
    let context = context_of(params);
    let Some(uri) = Snapshot::context_uri(context) else {
        return Value::Array(Vec::new());
    };
    let Some(doc) = snapshot(server, &uri) else {
        return Value::Array(Vec::new());
    };
    let Some(offset) = doc.offset(context) else {
        return Value::Array(Vec::new());
    };
    let range = context
        .get("range")
        .and_then(|value| serde_json::from_value::<Range>(value.clone()).ok());
    let mut spans: Vec<(usize, usize)> = Vec::new();
    if let Some(range) = range {
        let start = doc.lines.offset(&doc.text, range.start);
        let end = doc.lines.offset(&doc.text, range.end);
        if end > start {
            spans.push((start, end));
        }
    }
    if spans.is_empty() {
        if let Some(model) = doc.model.as_ref() {
            if let Some(analysis) = &model.analysis {
                for expr in &analysis.exprs {
                    if expr.start <= offset && offset <= expr.end {
                        spans.push((expr.start, expr.end));
                    }
                }
            }
            if spans.is_empty() {
                // Tokens and access chains around the caret.
                for (index, token) in doc.index.tokens.iter().enumerate() {
                    if token.start <= offset && offset <= token.end {
                        let mut start = token.start;
                        let mut end = token.end;
                        // Extend to the right through member accesses and calls.
                        let mut cursor = index;
                        while cursor + 1 < doc.index.tokens.len() {
                            let next = doc.index.tokens[cursor + 1];
                            if next.kind == TokKind::Dot && cursor + 2 < doc.index.tokens.len() {
                                end = doc.index.tokens[cursor + 2].end;
                                cursor += 2;
                                if cursor + 1 < doc.index.tokens.len()
                                    && doc.index.tokens[cursor + 1].kind == TokKind::LParen
                                {
                                    if let Some(close) =
                                        matching_paren(&doc.index.tokens, cursor + 1)
                                    {
                                        end = doc.index.tokens[close].end;
                                        cursor = close;
                                    }
                                }
                            } else if next.kind == TokKind::LParen && offset < next.start {
                                break;
                            } else {
                                break;
                            }
                        }
                        // Extend to the left across a receiver chain.
                        let mut before = index;
                        while before >= 2
                            && doc.index.tokens[before - 1].kind == TokKind::Dot
                            && doc.index.tokens[before - 2].kind == TokKind::Ident
                        {
                            start = doc.index.tokens[before - 2].start;
                            before -= 2;
                        }
                        spans.push((start, end));
                        break;
                    }
                }
            }
            if command == "extractMethod" && spans.is_empty() {
                let line_start = doc.text[..offset].rfind('\n').map_or(0, |i| i + 1);
                let line_end = doc.text[offset..]
                    .find('\n')
                    .map_or(doc.text.len(), |i| offset + i);
                let trimmed_start = doc.text[line_start..line_end]
                    .find(|ch: char| !ch.is_whitespace())
                    .map_or(line_start, |i| line_start + i);
                spans.push((trimmed_start, line_end));
            }
        }
        if spans.is_empty() {
            let line_start = doc.text[..offset].rfind('\n').map_or(0, |i| i + 1);
            let line_end = doc.text[offset..]
                .find('\n')
                .map_or(doc.text.len(), |i| offset + i);
            spans.push((line_start, line_end));
        }
    }
    let mut entries: Vec<Value> = Vec::new();
    let mut seen = Vec::new();
    spans.sort_by_key(|(start, end)| end.saturating_sub(*start));
    // Also include parenthesised/whole-statement variants around the caret.
    for (start, end) in spans {
        if start >= end || end > doc.text.len() {
            continue;
        }
        let slice = &doc.text[start..end];
        let trimmed = slice.trim();
        if trimmed.is_empty() || trimmed.contains(';') && command != "extractMethod" {
            continue;
        }
        if seen.contains(&(start, end)) {
            continue;
        }
        seen.push((start, end));
        let name: String = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
        entries.push(json!({
            "name": name,
            "offset": utf16_offset(&doc.text, start),
            "length": doc.text[start..end].encode_utf16().count(),
        }));
    }
    // Always add the enclosing statement/line for extract method.
    if command == "extractMethod" {
        let line_start = doc.text[..offset].rfind('\n').map_or(0, |i| i + 1);
        let line_end = doc.text[offset..]
            .find('\n')
            .map_or(doc.text.len(), |i| offset + i);
        let trimmed_start = doc.text[line_start..line_end]
            .find(|ch: char| !ch.is_whitespace())
            .map_or(line_start, |i| line_start + i);
        let trimmed_end = line_end
            - doc.text[line_start..line_end]
                .len()
                .saturating_sub(doc.text[line_start..line_end].trim_end().len());
        if trimmed_end > trimmed_start && !seen.contains(&(trimmed_start, trimmed_end)) {
            let slice = &doc.text[trimmed_start..trimmed_end];
            entries.push(json!({
                "name": slice,
                "offset": utf16_offset(&doc.text, trimmed_start),
                "length": slice.encode_utf16().count(),
            }));
        }
    }
    Value::Array(entries)
}

fn matching_paren(tokens: &[Token], open: usize) -> Option<usize> {
    if tokens.get(open)?.kind != TokKind::LParen {
        return None;
    }
    let mut depth = 0i32;
    for (index, token) in tokens.iter().enumerate().skip(open) {
        match token.kind {
            TokKind::LParen => depth += 1,
            TokKind::RParen => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

pub(super) fn get_refactor_edit(
    server: &mut Server,
    params: &Value,
    _send: &mut dyn FnMut(Value),
) -> Value {
    let command = params
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let arguments = params
        .get("commandArguments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let context = params
        .get("context")
        .cloned()
        .unwrap_or_else(|| params.clone());
    let uri = match Snapshot::context_uri(&context) {
        Some(uri) => uri,
        None => return error_reply("No document in the refactoring context"),
    };
    let doc = match snapshot(server, &uri) {
        Some(doc) => doc,
        None => return error_reply("The document is not available"),
    };
    if code_for_extract(command).is_err() && !matches!(command, "changeSignature") {
        return error_reply(format!("The refactoring is not supported: {command}"));
    }
    match command {
        "extractVariable" | "extractConstant" | "extractMethod" => {
            let Some(start) = doc.offset(&context) else {
                return error_reply("No selection");
            };
            let end = context
                .pointer("/range/end")
                .and_then(|value| serde_json::from_value::<Position>(value.clone()).ok())
                .map(|position| doc.lines.offset(&doc.text, position))
                .unwrap_or(start);
            let (start, end, _) = match trimmed_selection(&doc.text, start, end.max(start)) {
                Some((s, e, trimmed)) => (s, e, trimmed),
                None => return error_reply("Select an expression or statements"),
            };
            let Some(model) = doc.model.as_ref() else {
                return error_reply("The document cannot be parsed");
            };
            let result = match command {
                "extractVariable" => {
                    let replace_all = params
                        .get("replaceAll")
                        .and_then(Value::as_bool)
                        .or_else(|| {
                            arguments
                                .first()
                                .and_then(|arg| arg.get("replaceAll"))
                                .and_then(Value::as_bool)
                        })
                        .unwrap_or(false);
                    extract_variable_edits(&doc, start, end, replace_all)
                }
                "extractConstant" => extract_constant_edits(&doc, model, start, end),
                "extractMethod" => {
                    let Some(signature) = enclosing_signature(model, start, end) else {
                        return error_reply("The selection is not inside a method");
                    };
                    extract_method_edits(&doc, model, signature, start, end)
                }
                _ => unreachable!(),
            };
            match result {
                Ok(result) => edit_reply(&doc, result, true),
                Err(message) => error_reply(message),
            }
        }
        "extractField" => {
            let Some(start) = doc.offset(&context) else {
                return error_reply("No selection");
            };
            let end = context
                .pointer("/range/end")
                .and_then(|value| serde_json::from_value::<Position>(value.clone()).ok())
                .map(|position| doc.lines.offset(&doc.text, position))
                .unwrap_or(start);
            let Some((start, end, _)) = trimmed_selection(&doc.text, start, end.max(start)) else {
                return error_reply("Select an expression");
            };
            let Some(model) = doc.model.as_ref() else {
                return error_reply("The document cannot be parsed");
            };
            match extract_field_edits(&doc, model, start, end) {
                Ok(result) => edit_reply(&doc, result, true),
                Err(message) => error_reply(message),
            }
        }
        "convertVariableToField" => {
            let Some(offset) = doc.offset(&context) else {
                return error_reply("No position");
            };
            let Some(model) = doc.model.as_ref() else {
                return error_reply("The document cannot be parsed");
            };
            match convert_variable_to_field_edits(&doc, model, offset) {
                Ok(result) => edit_reply(&doc, result, false),
                Err(message) => error_reply(message),
            }
        }
        "introduceParameter" => {
            let Some(start) = doc.offset(&context) else {
                return error_reply("No selection");
            };
            let end = context
                .pointer("/range/end")
                .and_then(|value| serde_json::from_value::<Position>(value.clone()).ok())
                .map(|position| doc.lines.offset(&doc.text, position))
                .unwrap_or(start);
            let Some((start, end, _)) = trimmed_selection(&doc.text, start, end.max(start)) else {
                return error_reply("Select an expression to introduce as a parameter");
            };
            let Some(model) = doc.model.as_ref() else {
                return error_reply("The document cannot be parsed");
            };
            introduce_parameter_edit(server, &doc, model, start, end)
        }
        "extractInterface" => extract_interface_edit(server, &doc, &arguments, &context),
        "changeSignature" => change_signature_edit(server, &doc, &arguments, &context),
        _ => error_reply("The refactoring is not supported"),
    }
}

fn trimmed_selection(text: &str, start: usize, end: usize) -> Option<(usize, usize, &str)> {
    let len = text.len();
    let start = start.min(len);
    let end = end.min(len);
    if start >= end {
        return None;
    }
    let slice = &text[start..end];
    let trimmed = slice.trim();
    if trimmed.is_empty() {
        return None;
    }
    let leading = slice.find(trimmed)?;
    let selection_start = start + leading;
    Some((selection_start, selection_start + trimmed.len(), trimmed))
}

// ---------------------------------------------------------------------------
// Extract interface

pub(super) fn check_extract_interface_status(server: &mut Server, params: &Value) -> Value {
    let Some((doc, offset, _)) = context_snapshot(server, params) else {
        return error_reply("No type here");
    };
    let Some(ty) = doc.enclosing_type(offset) else {
        return error_reply("No type here");
    };
    if !matches!(ty.kind, SymbolKind::Class) {
        return error_reply("Extract Interface is only available for a class");
    }
    let mut members = Vec::new();
    for (index, member) in ty.members.iter().enumerate() {
        if member.kind == SymbolKind::Method
            && !member.is_private
            && !member.is_static
            && member.name != "<init>"
            && !matches!(member.name.as_str(), "toString" | "equals" | "hashCode")
        {
            members.push(json!({
                "name": member.name,
                "typeName": member.type_display,
                "handleIdentifier": format!("M{index}:{}", member.name),
                "signature": member.detail,
            }));
        } else if member.kind == SymbolKind::Field
            && member.is_static
            && member.is_final
            && !member.is_private
        {
            members.push(json!({
                "name": member.name,
                "typeName": member.type_display,
                "handleIdentifier": format!("F{index}:{}", member.name),
            }));
        }
    }
    let source_package = doc
        .model
        .as_ref()
        .map(|m| m.package.clone())
        .unwrap_or_default();
    let mut destinations = Vec::new();
    let source_dir = doc
        .path
        .as_ref()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    destinations.push(json!({
        "displayName": if source_package.is_empty() { "(default package)" } else { source_package.as_str() },
        "path": source_dir.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
        "isParentOfSelectedFile": true,
        "package": source_package,
        "uri": source_dir.as_ref().map(|p| path_to_uri(p)).unwrap_or_default(),
    }));
    let mut seen = std::collections::HashSet::new();
    seen.insert(source_package.clone());
    if let Some(root) = server.root.clone()
        && let Some(files) = server.files.as_ref()
    {
        let mut folders: Vec<(String, PathBuf)> = Vec::new();
        for file in files {
            if file.path == PathBuf::new() {
                continue;
            }
            let dir = file.path.parent().map(Path::to_path_buf);
            if let Some(dir) = dir
                && seen.insert(file.package.clone())
            {
                folders.push((file.package.clone(), dir));
            }
        }
        folders.sort_by(|a, b| a.0.cmp(&b.0));
        for (package, dir) in folders.into_iter().take(100) {
            let relative = dir
                .strip_prefix(&root)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| dir.display().to_string());
            destinations.push(json!({
                "displayName": if package.is_empty() { "(default package)".to_owned() } else { package.clone() },
                "path": relative,
                "isParentOfSelectedFile": false,
                "package": package,
                "uri": path_to_uri(&dir),
            }));
        }
    }
    json!({
        "subTypeName": ty.name,
        "members": members,
        "destinationResponse": {"destinations": destinations},
    })
}

fn extract_interface_edit(
    server: &mut Server,
    doc: &Snapshot,
    arguments: &[Value],
    context: &Value,
) -> Value {
    let Some(model) = doc.model.as_ref() else {
        return error_reply("The document cannot be parsed");
    };
    let Some(offset) = doc.offset(context) else {
        return error_reply("No type here");
    };
    let Some(ty) = doc.enclosing_type(offset) else {
        return error_reply("No type here");
    };
    let handles: Vec<String> = arguments
        .first()
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .or_else(|| value.get("handleIdentifier")?.as_str().map(str::to_owned))
        })
        .collect();
    let name = arguments
        .get(1)
        .and_then(Value::as_str)
        .unwrap_or("Interface")
        .trim()
        .to_owned();
    if !is_valid_java_identifier(&name) {
        return error_reply("The interface name is not a valid Java identifier");
    }
    let destination = arguments.get(2).cloned().unwrap_or(Value::Null);
    let destination_package = destination
        .get("package")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            destination
                .get("displayName")
                .and_then(Value::as_str)
                .and_then(|display| (!display.contains("(default")).then(|| display.to_owned()))
        })
        .unwrap_or_default();
    let source_package = model.package.clone();
    let source_path = doc.path.clone().unwrap_or_default();
    // Find the source root by removing the current package path.
    let mut source_root = source_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    if !source_package.is_empty() {
        for _ in source_package.split('.') {
            source_root = source_root
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default();
        }
    }
    let destination_dir = if let Some(dir) = destination
        .get("path")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            destination
                .get("uri")
                .and_then(Value::as_str)
                .and_then(uri_to_path)
        }) {
        dir
    } else if destination_package.is_empty() {
        source_root.clone()
    } else {
        source_root.join(destination_package.replace('.', "/"))
    };
    let target_path = destination_dir.join(format!("{name}.java"));
    let target_uri = path_to_uri(&target_path);
    let mut interface_members = Vec::new();
    let mut class_edits: Vec<(usize, usize, String)> = Vec::new();
    let mut used_types = Vec::new();
    for handle in &handles {
        let Some(rest) = handle.strip_prefix('M') else {
            if let Some(rest) = handle.strip_prefix('F') {
                if let Some(index) = rest
                    .split(':')
                    .next()
                    .and_then(|value| value.parse::<usize>().ok())
                    && let Some(member) = ty.members.get(index)
                {
                    interface_members.push(format!(
                        "{} {}({}) = 0;",
                        member.type_display, member.name, ""
                    ));
                    let _ = member;
                    // Constants keep the original expression when available.
                    if let Some(decl) = model.var_decls.iter().find(|decl| {
                        decl.is_field && decl.name == member.name && decl.owner_type == ty.name
                    }) && let Some((s, e)) = decl.init_span
                    {
                        let init = doc.text[s..e].trim();
                        interface_members.pop();
                        interface_members.push(format!(
                            "{} {} = {};",
                            member.type_display, member.name, init
                        ));
                    }
                }
            }
            continue;
        };
        let Some(index) = rest
            .split(':')
            .next()
            .and_then(|value| value.parse::<usize>().ok())
        else {
            continue;
        };
        let Some(member) = ty.members.get(index) else {
            continue;
        };
        let (return_type, params) = parse_member_signature(&member.detail);
        let param_text = params
            .iter()
            .map(|(ty, name)| format!("{ty} {name}"))
            .collect::<Vec<_>>()
            .join(", ");
        let mut signature = format!(
            "{}{} {}({})",
            generic_prefix(member),
            return_type,
            member.name,
            param_text
        );
        if !member.throws.is_empty() {
            signature.push_str(&format!(" throws {}", member.throws.join(", ")));
        }
        interface_members.push(format!("{signature};"));
        collect_type_words(&format!("{} {}", return_type, param_text), &mut used_types);
        // Make the class method public if it is not.
        let line_start = doc.text[..member.name_start]
            .rfind('\n')
            .map_or(0, |i| i + 1);
        let line_prefix = &doc.text[line_start..member.name_start];
        if !line_prefix.contains("public") {
            let insert_at = doc.text[line_start..member.name_start]
                .find(|ch: char| !ch.is_whitespace())
                .map_or(line_start, |i| line_start + i);
            class_edits.push((insert_at, insert_at, "public ".to_owned()));
        }
        // Copy annotations on the method line? Not required for validity.
        let _ = doc;
    }
    if interface_members.is_empty() {
        return error_reply("Select at least one member to extract");
    }
    let mut interface_text = String::new();
    if !destination_package.is_empty() {
        interface_text.push_str(&format!("package {destination_package};\n\n"));
    }
    interface_text.push_str(&format!("public interface {name} {{\n"));
    for member in &interface_members {
        interface_text.push_str(&format!("    {member}\n"));
    }
    interface_text.push_str("}\n");
    // Add `implements Name` (or `extends` for an interface).
    let keyword = if ty.kind == SymbolKind::Interface {
        "extends"
    } else {
        "implements"
    };
    // Find the type header end: before `{` of the type declaration.
    let brace = doc.text[ty.name_start..ty.span_end]
        .find('{')
        .map(|index| ty.name_start + index);
    let Some(brace) = brace else {
        return error_reply("Cannot find the class body");
    };
    let header_before_brace = doc.text[..brace].trim_end();
    let header_insert = header_before_brace.len();
    class_edits.push((header_insert, header_insert, format!(" {keyword} {name}")));
    if destination_package != source_package {
        let import_insert = model
            .import_decls
            .iter()
            .map(|import| import.span_end)
            .max()
            .and_then(|end| doc.text[end..].find('\n').map(|index| end + index + 1))
            .or_else(|| {
                model
                    .package_span
                    .and_then(|(_, end)| doc.text[end..].find('\n').map(|index| end + index + 1))
            })
            .unwrap_or(0);
        class_edits.push((
            import_insert,
            import_insert,
            format!("import {}.{name};{}", destination_package, doc.line_ending),
        ));
    }
    let mut used_types_result = used_types;
    if destination_package != source_package {
        // Imports needed by the extracted interface methods.
        for ty_name in &used_types_result {
            if let Some(found) = builtins().find_type(ty_name)
                && !found.package.is_empty()
                && found.package != "java.lang"
                && found.package != destination_package
            {
                let needs = !interface_text.contains(&format!("import {}.", found.package));
                if needs {
                    interface_text = interface_text.replacen(
                        &format!("public interface {name} {{"),
                        &format!(
                            "import {}.{};\n\npublic interface {name} {{",
                            found.package, found.name
                        ),
                        1,
                    );
                }
            }
        }
    }
    used_types_result.clear();
    let document_changes = json!([
        {
            "kind": "create",
            "uri": target_uri,
            "options": {"overwrite": true, "ignoreIfExists": false}
        },
        {
            "textDocument": {"uri": target_uri, "version": Value::Null},
            "edits": [{
                "range": {
                    "start": {"line": 0, "character": 0},
                    "end": {"line": 0, "character": 0}
                },
                "newText": interface_text
            }]
        },
        {
            "textDocument": {"uri": doc.uri, "version": Value::Null},
            "edits": edits_values(doc, &class_edits)
        }
    ]);
    let _ = server;
    let mut reply = json!({"edit": {"documentChanges": document_changes}});
    let name_line_offset = interface_text
        .find(&format!("public interface {name}"))
        .map(|index| index + "public interface ".len())
        .unwrap_or(0);
    reply["command"] = rename_command(&target_uri, &interface_text, name_line_offset, &name);
    reply
}

fn generic_prefix(member: &MemberType) -> String {
    if member.type_params.is_empty() {
        return String::new();
    }
    let mut parts = Vec::new();
    for (index, param) in member.type_params.iter().enumerate() {
        if let Some(bounds) = member
            .type_param_bounds
            .get(index)
            .filter(|bounds| !bounds.is_empty())
        {
            parts.push(format!("{param} extends {}", bounds.join(" & ")));
        } else {
            parts.push(param.clone());
        }
    }
    format!("<{}> ", parts.join(", "))
}

fn parse_member_signature(detail: &str) -> (String, Vec<(String, String)>) {
    let Some(open) = detail.find('(') else {
        return (detail.trim().to_owned(), Vec::new());
    };
    let Some(close) = detail.rfind(')') else {
        return (detail.trim().to_owned(), Vec::new());
    };
    let before = detail[..open].trim();
    let name = before.split_whitespace().last().unwrap_or("");
    let return_type = before[..before.len().saturating_sub(name.len())]
        .trim()
        .to_owned();
    let params = split_params_list(&detail[open + 1..close]);
    (return_type, params)
}

fn split_params_list(inner: &str) -> Vec<(String, String)> {
    let mut params = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    let mut pieces = Vec::new();
    for (index, ch) in inner.char_indices() {
        match ch {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth -= 1,
            ',' if depth == 0 => {
                pieces.push(inner[start..index].trim().to_owned());
                start = index + 1;
            }
            _ => {}
        }
    }
    let tail = inner[start..].trim();
    if !tail.is_empty() {
        pieces.push(tail.to_owned());
    }
    for (index, raw) in pieces.into_iter().enumerate() {
        let words: Vec<&str> = raw
            .split_whitespace()
            .filter(|word| !matches!(*word, "final"))
            .collect();
        if words.is_empty() {
            continue;
        }
        let mut param = words.join(" ");
        if words.len() >= 2
            && words
                .last()
                .is_some_and(|name| is_valid_java_identifier(name))
            && !raw.trim().ends_with("[]")
            && !raw.trim().ends_with("...")
            && !raw.trim().ends_with("[]")
            && !raw.trim().contains("[] ")
        {
            let name = words.last().unwrap().to_owned();
            let ty = words[..words.len() - 1].join(" ");
            param = format!("{} {}", ty, name);
            params.push((ty, name.to_owned()));
        } else {
            params.push((raw.trim().to_owned(), format!("arg{index}")));
        }
        let _ = param;
    }
    params
}

fn collect_type_words(text: &str, out: &mut Vec<String>) {
    let mut word = String::new();
    for ch in text.chars().chain(std::iter::once(' ')) {
        if ch.is_alphanumeric() || ch == '_' || ch == '$' {
            word.push(ch);
        } else {
            if word.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                && !matches!(word.as_str(), "String" | "Object" | "Override")
                && !out.contains(&word)
            {
                out.push(word.clone());
            }
            word.clear();
        }
    }
}

fn introduce_parameter_edit(
    server: &mut Server,
    doc: &Snapshot,
    model: &SemanticModel,
    start: usize,
    end: usize,
) -> Value {
    let trimmed = doc.text.get(start..end).unwrap_or("").trim();
    if trimmed.is_empty() {
        return error_reply("Select an expression to introduce as a parameter");
    }
    let Some(signature) = enclosing_signature(model, start, end) else {
        return error_reply("The selection is not inside a method");
    };
    let type_name = expression_type(doc, start, end)
        .or_else(|| literal_type(trimmed).map(str::to_owned))
        .unwrap_or_default();
    if type_name.is_empty() || type_name == "var" {
        return error_reply("Cannot infer the type of the new parameter");
    }
    let parameter_name = unique_generated_name(&doc.text, "param");
    let open = doc.text[signature.name_end..]
        .find('(')
        .map(|index| signature.name_end + index);
    let Some(open) = open else {
        return error_reply("Cannot find the parameter list");
    };
    let Some(close) = find_matching_close(&doc.text, open, '(', ')') else {
        return error_reply("Cannot find the end of the parameter list");
    };
    let insertion = if close > open + 1 && !doc.text[open + 1..close].trim().is_empty() {
        format!(", {type_name} {parameter_name}")
    } else {
        format!("{type_name} {parameter_name}")
    };
    let mut edits: Vec<(usize, usize, String)> = vec![
        (close, close, insertion),
        (start, end, parameter_name.clone()),
        // Keep the parameter name referenced at least once (it replaces the expression).
    ];
    rename_param_uses(doc, model, signature, &signature.params, &[], &mut edits);
    let old_name = signature.name.clone();
    let owner = signature.owner.clone();
    let old_params: Vec<(String, String)> = signature
        .params
        .iter()
        .map(|param| (param.type_name.clone(), param.name.clone()))
        .collect();
    let old_key = method_key_public(&old_name, &old_params);
    let mut changes: Vec<(String, Vec<Value>)> =
        vec![(doc.uri.clone(), super::edits_values(doc, &edits))];
    let _ = server.workspace_files();
    let mut uris: Vec<String> = Vec::new();
    for uri in server.open.keys() {
        if uri != &doc.uri {
            uris.push(uri.clone());
        }
    }
    for file in server.files.as_deref().unwrap_or(&[]) {
        if file.uri == doc.uri || uris.contains(&file.uri) {
            continue;
        }
        if file.path.is_file()
            && let Some(text) = read_text_file(&file.path)
            && text.contains(&old_name)
        {
            uris.push(file.uri.clone());
        }
    }
    for uri in uris {
        let Some(file_doc) = snapshot(server, &uri) else {
            continue;
        };
        if !file_doc.text.contains(&old_name) {
            continue;
        }
        let Some(file_model) = file_doc.model.as_ref() else {
            continue;
        };
        let analysis_owners: std::collections::HashSet<usize> = file_model
            .analysis
            .as_ref()
            .map(|analysis| {
                analysis
                    .calls
                    .iter()
                    .filter(|call| {
                        !call.is_constructor
                            && call.name == old_name
                            && (call.owner_name == owner
                                || call.owner_key == owner
                                || call.owner_key.ends_with(&format!(".{owner}"))
                                || call.owner_key.ends_with(&format!("${owner}")))
                    })
                    .map(|call| call.name_start)
                    .collect()
            })
            .unwrap_or_default();
        let mut file_edits: Vec<(usize, usize, String)> = Vec::new();
        for call in &file_model.calls {
            if call.is_constructor || call.name != old_name || call.args.len() != old_params.len() {
                continue;
            }
            if !(analysis_owners.contains(&call.name_start)
                || call_targets_owner(&file_doc, file_model, call, &owner))
            {
                continue;
            }
            let close = call.paren_end;
            if close == 0 || close > file_doc.text.len() {
                continue;
            }
            let before_close = close - 1;
            let text = if file_doc.text[call.paren_start + 1..before_close]
                .trim()
                .is_empty()
            {
                trimmed.to_owned()
            } else {
                format!(", {trimmed}")
            };
            file_edits.push((before_close, before_close, text));
        }
        // Overriding declarations also get the parameter.
        for other in &file_model.signatures {
            if other.name != old_name {
                continue;
            }
            let other_params: Vec<(String, String)> = other
                .params
                .iter()
                .map(|p| (p.type_name.clone(), p.name.clone()))
                .collect();
            if method_key_public(&other.name, &other_params) != old_key {
                continue;
            }
            let related = other.owner == owner
                || other.owner == signature.owner
                || is_subtype_in_model(file_model, &other.owner, &owner);
            if !related {
                continue;
            }
            if let Some(open) = file_doc.text[other.name_end..]
                .find('(')
                .map(|index| other.name_end + index)
                && let Some(close) = find_matching_close(&file_doc.text, open, '(', ')')
            {
                let insertion =
                    if close > open + 1 && !file_doc.text[open + 1..close].trim().is_empty() {
                        format!(", {type_name} {parameter_name}")
                    } else {
                        format!("{type_name} {parameter_name}")
                    };
                file_edits.push((close, close, insertion));
            }
        }
        if !file_edits.is_empty() {
            changes.push((uri, super::edits_values(&file_doc, &file_edits)));
        }
    }
    let mut reply = json!({"edit": workspace_edit_from_changes(&changes)});
    let target_text = apply_byte_edits(&doc.text, &edits);
    if let Some(offset) = target_text.find(&format!("{type_name} {parameter_name}")) {
        reply["command"] = rename_command(
            &doc.uri,
            &target_text,
            offset + type_name.len() + 1,
            &parameter_name,
        );
    }
    reply
}

// ---------------------------------------------------------------------------
// Change signature

fn signature_line_span(doc: &Snapshot, signature: &SignatureInfo) -> (usize, usize) {
    let start_line = doc.text[..signature.name_start.min(doc.text.len())]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    // Include the return type line if the signature spans multiple lines.
    let mut line_start = start_line;
    if let Some((ret_start, _)) = signature.return_type_span
        && ret_start < start_line
    {
        // multi-line annotations/modifiers before the return type
        let previous = doc.text[..ret_start]
            .rfind('\n')
            .map_or(0, |index| index + 1);
        line_start = previous;
    }
    let body_start = signature
        .body_span
        .map(|(start, _)| start)
        .unwrap_or(signature.name_end);
    let header_end = doc.text[signature.name_end..body_start]
        .find('{')
        .map(|index| signature.name_end + index)
        .unwrap_or(body_start);
    let line_end = doc.text[signature.name_start..]
        .find('\n')
        .map(|index| signature.name_start + index);
    (line_start, line_end.unwrap_or(header_end).max(header_end))
}

fn signature_at<'a>(doc: &'a Snapshot, offset: usize) -> Option<&'a SignatureInfo> {
    let model = doc.model.as_ref()?;
    model.signatures.iter().find(|signature| {
        let (start, end) = signature_line_span(doc, signature);
        if offset >= start && offset <= end {
            return true;
        }
        // Also accept a caret on the return type or modifiers on the same line as the name.
        let name_line_start = doc.text[..signature.name_start]
            .rfind('\n')
            .map_or(0, |i| i + 1);
        let name_line_end = doc.text[signature.name_start..]
            .find('\n')
            .map_or(doc.text.len(), |i| signature.name_start + i);
        offset >= name_line_start && offset <= name_line_end.max(end)
    })
}

fn modifier_of(ty: &TypeInfo, signature: &SignatureInfo) -> String {
    if let Some(member) = ty.members.iter().find(|member| {
        member.kind
            == if signature.is_constructor {
                SymbolKind::Constructor
            } else {
                SymbolKind::Method
            }
            && member.name == signature.name
            && member.name_start == signature.name_start
    }) {
        if member.is_public {
            return "public".to_owned();
        }
        if member.is_protected {
            return "protected".to_owned();
        }
        if member.is_private {
            return "private".to_owned();
        }
        return String::new();
    }
    if signature.is_private {
        "private".to_owned()
    } else {
        "public".to_owned()
    }
}

pub(super) fn change_signature_info(server: &mut Server, params: &Value) -> Value {
    let context = context_of(params);
    let Some(uri) = Snapshot::context_uri(context) else {
        return error_reply("No document");
    };
    let Some(doc) = snapshot(server, &uri) else {
        return error_reply("The document is not available");
    };
    let Some(offset) = doc.offset(context) else {
        return error_reply("No position");
    };
    let Some(signature) = signature_at(&doc, offset) else {
        return error_reply("Cannot change the signature here");
    };
    let Some(model) = doc.model.as_ref() else {
        return error_reply("The document cannot be parsed");
    };
    let Some(ty) = doc.enclosing_type(signature.name_start) else {
        return error_reply("Cannot change the signature here");
    };
    let return_type = signature
        .return_type_span
        .and_then(|(start, end)| doc.text.get(start..end))
        .map(|text| {
            text.trim()
                .split_whitespace()
                .last()
                .unwrap_or(text.trim())
                .to_owned()
        })
        .or_else(|| {
            model
                .types
                .iter()
                .find(|ty| ty.name == signature.owner)
                .and_then(|ty| {
                    ty.members
                        .iter()
                        .find(|member| {
                            member.kind == SymbolKind::Method
                                && member.name == signature.name
                                && member.name_start == signature.name_start
                        })
                        .map(|member| member.type_display.clone())
                })
        })
        .unwrap_or_else(|| "void".to_owned());
    let parameters: Vec<Value> = signature
        .params
        .iter()
        .enumerate()
        .map(|(index, param)| {
            json!({
                "type": param.type_name,
                "name": param.name,
                "defaultValue": "",
                "originalIndex": index,
                "isVarargs": param.varargs,
            })
        })
        .collect();
    let exceptions: Vec<Value> = signature
        .throws
        .iter()
        .map(|exception| {
            json!({
                "type": exception,
                "typeHandleIdentifier": exception,
            })
        })
        .collect();
    let key = signature
        .params
        .iter()
        .map(|param| param.type_name.clone())
        .collect::<Vec<_>>()
        .join(",");
    json!({
        "methodIdentifier": format!("{}#{}#{}", ty.name, signature.name, key),
        "methodName": signature.name,
        "modifier": modifier_of(ty, signature),
        "returnType": return_type,
        "parameters": parameters,
        "exceptions": exceptions,
        "isConstructor": signature.is_constructor,
        "isStatic": signature.is_static,
    })
}

fn rename_param_uses(
    doc: &Snapshot,
    model: &SemanticModel,
    signature: &SignatureInfo,
    old_params: &[ParamSite],
    new_params: &[NewParam],
    edits: &mut Vec<(usize, usize, String)>,
) {
    let Some((body_start, body_end)) = signature.body_span else {
        return;
    };
    let open = doc.text[signature.name_end..]
        .find('(')
        .map(|index| signature.name_end + index);
    let Some(open) = open else {
        return;
    };
    let close = find_matching_close(&doc.text, open, '(', ')').unwrap_or(open);
    for (index, old) in old_params.iter().enumerate() {
        let Some(new) = new_params
            .iter()
            .find(|param| param.original_index == Some(index))
        else {
            continue;
        };
        if new.name == old.name || new.name.is_empty() {
            continue;
        }
        // Find the declaration token of the old parameter in the parameter list.
        let param_name_start =
            find_param_name_span(&doc.text, open, close, index).map(|(start, _)| start);
        let Some(param_name_start) = param_name_start else {
            continue;
        };
        for token in &doc.index.tokens {
            if token.kind != TokKind::Ident
                || token.start < body_start
                || token.end > body_end
                || java::token_text(&doc.text, token) != old.name
            {
                continue;
            }
            if let Some(local) = model.resolve_local(&old.name, token.start)
                && local.name_start == param_name_start
            {
                edits.push((token.start, token.end, new.name.clone()));
            }
        }
    }
}

fn find_param_name_span(
    text: &str,
    open: usize,
    close: usize,
    index: usize,
) -> Option<(usize, usize)> {
    let inner = text.get(open + 1..close)?;
    let mut depth = 0i32;
    let mut start = 0usize;
    let mut pieces = Vec::new();
    for (offset, ch) in inner.char_indices() {
        match ch {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth -= 1,
            ',' if depth == 0 => {
                pieces.push((start, offset));
                start = offset + 1;
            }
            _ => {}
        }
    }
    if start <= inner.len() {
        pieces.push((start, inner.len()));
    }
    let (start, end) = *pieces.get(index)?;
    let piece = &inner[start..end];
    let trimmed_end = piece.len() - piece.trim_end().len();
    let trimmed = piece.trim_end();
    if trimmed.is_empty() {
        return None;
    }
    // Last identifier before the trailing whitespace/array brackets.
    let mut name_end_rel = trimmed_end;
    let mut cut = trimmed;
    while cut.ends_with(']') || cut.ends_with('[') {
        let pos = cut.rfind('[').unwrap_or(0);
        cut = &cut[..pos];
        name_end_rel = cut.len() + trimmed_end - trimmed.len();
    }
    let bytes = cut.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    let mut begin = end;
    while begin > 0
        && ((bytes[begin - 1] as char).is_ascii_alphanumeric()
            || bytes[begin - 1] == b'_'
            || bytes[begin - 1] == b'$')
    {
        begin -= 1;
    }
    if begin == end {
        return None;
    }
    let absolute_start = open + 1 + start + begin;
    let absolute_end = open + 1 + start + end;
    let _ = name_end_rel;
    Some((absolute_start, absolute_end))
}

fn find_matching_close(text: &str, open: usize, open_ch: char, close_ch: char) -> Option<usize> {
    let mut depth = 0i32;
    let mut in_string = false;
    let mut in_char = false;
    let mut escape = false;
    for (offset, ch) in text[open..].char_indices() {
        if escape {
            escape = false;
            continue;
        }
        if in_string {
            if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if in_char {
            if ch == '\\' {
                escape = true;
            } else if ch == '\'' {
                in_char = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '\'' => in_char = true,
            ch if ch == open_ch => depth += 1,
            ch if ch == close_ch => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + offset);
                }
            }
            _ => {}
        }
    }
    None
}

#[derive(Clone, Debug)]
struct NewParam {
    type_name: String,
    name: String,
    default_value: String,
    original_index: Option<usize>,
}

fn parse_new_params(arguments: &[Value]) -> Result<Vec<NewParam>, String> {
    let array = arguments
        .get(5)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut params = Vec::new();
    for item in array {
        let type_name = item
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        let default_value = item
            .get("defaultValue")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        let original_index = item
            .get("originalIndex")
            .and_then(Value::as_i64)
            .filter(|index| *index >= 0)
            .map(|index| index as usize);
        if type_name.is_empty() || !is_valid_java_identifier(&name) {
            return Err(format!("Invalid parameter declaration: {type_name} {name}"));
        }
        params.push(NewParam {
            type_name,
            name,
            default_value,
            original_index,
        });
    }
    if params.is_empty() && arguments.get(5).is_none() {
        return Err("No parameter list in the change signature request".to_owned());
    }
    Ok(params)
}

fn is_valid_java_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !java::is_ident_start(first) || JAVA_KEYWORDS.contains(&name) {
        return false;
    }
    chars.all(java::is_ident_continue)
}

fn change_signature_edit(
    server: &mut Server,
    doc: &Snapshot,
    arguments: &[Value],
    context: &Value,
) -> Value {
    let Some(model) = doc.model.as_ref() else {
        return error_reply("The document cannot be parsed");
    };
    let Some(offset) = doc.offset(context) else {
        return error_reply("No position");
    };
    let Some(signature) = signature_at(doc, offset) else {
        return error_reply("Cannot change the signature here");
    };
    let new_name = arguments
        .get(2)
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
        .map(|name| name.trim().to_owned())
        .unwrap_or_else(|| signature.name.clone());
    if !is_valid_java_identifier(&new_name) {
        return error_reply("The method name is not a valid Java identifier");
    }
    let new_return = arguments
        .get(4)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    let new_params = match parse_new_params(arguments) {
        Ok(params) => params,
        Err(message) => return error_reply(message),
    };
    let new_exceptions: Vec<String> = arguments
        .get(6)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .or_else(|| value.get("type")?.as_str().map(str::to_owned))
        })
        .collect();
    let old_params = &signature.params;
    let old_name = signature.name.clone();
    let owner = signature.owner.clone();
    let old_key = method_key_public(
        &old_name,
        &old_params
            .iter()
            .map(|param| (param.type_name.clone(), param.name.clone()))
            .collect::<Vec<_>>(),
    );
    let new_params_text = new_params
        .iter()
        .map(|param| format!("{} {}", param.type_name, param.name))
        .collect::<Vec<_>>()
        .join(", ");
    let mut changes: Vec<(String, Vec<Value>)> = Vec::new();
    let mut target_edits: Vec<(usize, usize, String)> = Vec::new();
    let paren_open = doc.text[signature.name_end..]
        .find('(')
        .map(|index| signature.name_end + index);
    let Some(paren_open) = paren_open else {
        return error_reply("Cannot find the parameter list");
    };
    let Some(paren_close) = find_matching_close(&doc.text, paren_open, '(', ')') else {
        return error_reply("Cannot find the end of the parameter list");
    };
    target_edits.push((paren_open + 1, paren_close, new_params_text.clone()));
    if new_name != old_name {
        target_edits.push((signature.name_start, signature.name_end, new_name.clone()));
    }
    if let Some(new_return) = new_return.as_deref()
        && !signature.is_constructor
        && let Some((start, end)) = signature.return_type_span
    {
        let old_return = doc.text.get(start..end).unwrap_or("").trim();
        if old_return != new_return {
            target_edits.push((start, end, new_return.to_owned()));
        }
    }
    if new_exceptions != signature.throws {
        if let Some(throws_at) = doc.text[paren_close..]
            .find("throws")
            .map(|index| paren_close + index)
            .filter(|_| {
                let between = &doc.text[paren_close..];
                let before_body = between
                    .find('{')
                    .or_else(|| between.find(';'))
                    .unwrap_or(between.len());
                between[..before_body].contains("throws")
            })
        {
            let mut end = throws_at + "throws".len();
            let rest = &doc.text[end..];
            let stop = rest
                .find('{')
                .or_else(|| rest.find(';'))
                .unwrap_or(rest.len());
            end += stop;
            let replacement = if new_exceptions.is_empty() {
                " ".to_owned()
            } else {
                format!(" throws {}", new_exceptions.join(", "))
            };
            target_edits.push((throws_at, end, replacement));
        } else if !new_exceptions.is_empty() {
            let insert_at = doc.text[paren_close..]
                .find('{')
                .or_else(|| doc.text[paren_close..].find(';'))
                .map(|index| paren_close + index)
                .unwrap_or(paren_close + 1);
            target_edits.push((
                insert_at,
                insert_at,
                format!(" throws {}", new_exceptions.join(", ")),
            ));
        }
    }
    rename_param_uses(
        doc,
        model,
        signature,
        old_params,
        &new_params,
        &mut target_edits,
    );
    // Replace occurrences of renamed parameters in the body when the name is unchanged
    // but the order changed? Names stay at their original locations, so only renames matter.
    changes.push((doc.uri.clone(), edits_values(doc, &target_edits)));

    // Update callers across the workspace and open documents.
    let _ = server.workspace_files();
    let mut uris: Vec<String> = vec![doc.uri.clone()];
    for uri in server.open.keys() {
        if !uris.contains(uri) {
            uris.push(uri.clone());
        }
    }
    for file in server.files.as_deref().unwrap_or(&[]) {
        if uris.contains(&file.uri) {
            continue;
        }
        if file.path.is_file() {
            if let Some(text) = read_text_file(&file.path)
                && text.contains(&old_name)
            {
                uris.push(file.uri.clone());
            }
        }
    }
    let mut error: Option<String> = None;
    for uri in uris {
        let Some(file_doc) = snapshot(server, &uri) else {
            continue;
        };
        if !file_doc.text.contains(&old_name) {
            continue;
        }
        let analysis_call_owners: std::collections::HashSet<usize> = file_doc
            .model
            .as_ref()
            .and_then(|model| model.analysis.as_ref())
            .map(|analysis| {
                analysis
                    .calls
                    .iter()
                    .filter(|call| {
                        !call.is_constructor
                            && call.name == old_name
                            && (call.owner_name == owner
                                || call.owner_key == owner
                                || call.owner_key.ends_with(&format!(".{owner}"))
                                || call.owner_key.ends_with(&format!("${owner}")))
                    })
                    .map(|call| call.name_start)
                    .collect()
            })
            .unwrap_or_default();
        let Some(file_model) = file_doc.model.as_ref() else {
            continue;
        };
        let mut edits: Vec<(usize, usize, String)> = Vec::new();
        // Call sites.
        for call in &file_model.calls {
            if call.is_constructor || call.name != old_name || call.args.len() != old_params.len() {
                continue;
            }
            if uri == doc.uri && call.name_start == signature.name_start {
                continue;
            }
            // Is this call targeting the changed method?
            let target_matches = analysis_call_owners.contains(&call.name_start)
                || call_targets_owner(&file_doc, file_model, call, &owner);
            if !target_matches {
                continue;
            }
            // Build the new argument list.
            let mut new_args = Vec::new();
            for param in &new_params {
                if let Some(index) = param.original_index
                    && index < old_params.len()
                {
                    let Some((start, end)) = call.args.get(index) else {
                        continue;
                    };
                    let arg = file_doc
                        .text
                        .get(*start..*end)
                        .unwrap_or("")
                        .trim()
                        .to_owned();
                    new_args.push(arg);
                } else if !param.default_value.is_empty() {
                    new_args.push(param.default_value.clone());
                } else {
                    error = Some(format!(
                        "A default value is required for the new parameter '{}'",
                        param.name
                    ));
                    break;
                }
            }
            if error.is_some() {
                break;
            }
            let open = call.paren_start;
            let close = call.paren_end;
            if close <= open || close > file_doc.text.len() {
                continue;
            }
            edits.push((open + 1, close - 1, new_args.join(", ")));
        }
        if error.is_some() {
            break;
        }
        // Overriding / overridden declarations and renamed test methods.
        for other in &file_model.signatures {
            if other.name != old_name {
                continue;
            }
            if uri == doc.uri && other.name_start == signature.name_start {
                continue;
            }
            let other_params: Vec<(String, String)> = other
                .params
                .iter()
                .map(|p| (p.type_name.clone(), p.name.clone()))
                .collect();
            if method_key_public(&other.name, &other_params) != old_key {
                continue;
            }
            let is_related = other.owner == owner
                || other.owner == signature.owner
                || is_subtype_in_model(file_model, &other.owner, &owner);
            if !is_related {
                continue;
            }
            let Some(open) = file_doc.text[other.name_end..]
                .find('(')
                .map(|index| other.name_end + index)
            else {
                continue;
            };
            let Some(close) = find_matching_close(&file_doc.text, open, '(', ')') else {
                continue;
            };
            edits.push((open + 1, close, new_params_text.clone()));
            if new_name != old_name {
                edits.push((other.name_start, other.name_end, new_name.clone()));
            }
            if let Some(new_return) = new_return.as_deref()
                && !other.is_constructor
                && let Some((start, end)) = other.return_type_span
            {
                let old_return = file_doc.text.get(start..end).unwrap_or("").trim();
                if old_return != new_return {
                    edits.push((start, end, new_return.to_owned()));
                }
            }
            rename_param_uses(
                &file_doc,
                file_model,
                other,
                &other.params,
                &new_params,
                &mut edits,
            );
        }
        if !edits.is_empty() {
            changes.push((uri, edits_values(&file_doc, &edits)));
        }
    }
    if let Some(error) = error {
        return error_reply(error);
    }
    let mut reply = json!({"edit": workspace_edit_from_changes(&changes)});
    let target_text = apply_byte_edits(&doc.text, &target_edits);
    if new_name != old_name {
        // Point the rename at the renamed declaration when it changed.
        let new_name_start = if let Some(open) = target_text.find(&format!(" {new_name}(")) {
            open + 1
        } else {
            0
        };
        reply["command"] = rename_command(&doc.uri, &target_text, new_name_start, &new_name);
    }
    reply
}

fn call_targets_owner(
    doc: &Snapshot,
    model: &SemanticModel,
    call: &crate::model::CallSite,
    owner: &str,
) -> bool {
    let matches = |display: &str| {
        let (base, _) = split_type_display(display);
        base == owner || is_subtype_in_model(model, base, owner)
    };
    if let Some(display) = call.target_display.as_deref()
        && matches(display)
    {
        return true;
    }
    if let Some(target) = call.target_type.as_deref()
        && matches(target)
    {
        return true;
    }
    if call.receiver_chain.as_ref().is_none_or(|chain| {
        chain.is_empty() || (chain.len() == 1 && (chain[0] == "this" || chain[0] == "super"))
    }) {
        if let Some(ty) = doc.enclosing_type(call.name_start) {
            return ty.name == owner || is_subtype_in_model(model, &ty.name, owner);
        }
    }
    false
}

fn is_subtype_in_model(model: &SemanticModel, subtype: &str, base: &str) -> bool {
    if subtype == base {
        return true;
    }
    let mut stack = vec![subtype.to_owned()];
    let mut visited = std::collections::HashSet::new();
    while let Some(current) = stack.pop() {
        if !visited.insert(current.clone()) {
            continue;
        }
        let supers: Vec<String> = if let Some(ty) = model.find_type(&current) {
            if ty.supertypes_full.is_empty() {
                ty.supertypes.clone()
            } else {
                ty.supertypes_full.clone()
            }
        } else if let Some(ty) = builtins().find_type(&current) {
            if ty.supertypes_full.is_empty() {
                ty.supertypes.clone()
            } else {
                ty.supertypes_full.clone()
            }
        } else {
            Vec::new()
        };
        for sup in supers {
            let (simple, _) = split_type_display(&sup);
            if simple == base {
                return true;
            }
            stack.push(simple.to_owned());
        }
    }
    false
}

// Public helpers used by other refactor modules.
pub(crate) fn method_key_public(name: &str, params: &[(String, String)]) -> String {
    let list = params
        .iter()
        .map(|(ty, _)| {
            let base = ty.trim().trim_end_matches("...");
            let (simple, _) = split_type_display(base);
            let mut text = simple.to_owned();
            if ty.trim().ends_with("...") {
                text.push_str("[]");
            }
            text
        })
        .collect::<Vec<_>>()
        .join(",");
    format!("{name}({list})")
}

pub(crate) fn member_method_key(member: &MemberType) -> Option<String> {
    let (_, params) = parse_member_signature(&member.detail);
    Some(method_key_public(&member.name, &params))
}

pub(crate) fn url_fqn(uri: &str) -> String {
    super::classfile::fqn_from_jdt_uri_public(uri).unwrap_or_default()
}

pub(crate) fn relative_uri(fqn: &str) -> String {
    super::classfile::jdt_uri_for_fqn(fqn)
}

pub(crate) fn class_contents_text(server: &mut Server, uri: &str) -> String {
    let value = super::classfile::class_file_contents(server, &json!({"uri": uri}));
    value.as_str().unwrap_or_default().to_owned()
}

pub(crate) fn outline_range(outline: &str, name: &str) -> Range {
    super::classfile::outline_declaration_range(outline, name)
}
