//! Generate / override / accessor / hashCode-equals / toString / delegate
//! requests compatible with the shapes the Arro IDE parses.

#![allow(
    clippy::needless_lifetimes,
    clippy::manual_pattern_char_comparison,
    clippy::if_same_then_else,
    clippy::double_ended_iterator_last,
    clippy::let_and_return,
    clippy::useless_format
)]
use super::*;
use crate::model::{MemberType, TypeInfo, split_type_display, substitute_type};
use crate::overrides;

fn context_of<'a>(params: &'a Value) -> &'a Value {
    if params.get("textDocument").is_some() {
        params
    } else {
        params.get("context").unwrap_or(params)
    }
}

fn context_snapshot(server: &mut Server, params: &Value) -> Option<(Snapshot, usize)> {
    let context = context_of(params);
    let uri = Snapshot::context_uri(context)?;
    let doc = snapshot(server, &uri)?;
    let offset = doc.offset(context)?;
    Some((doc, offset))
}

fn capitalize(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => {
            let mut out = first.to_uppercase().collect::<String>();
            out.push_str(chars.as_str());
            out
        }
        None => String::new(),
    }
}

fn type_indent(text: &str, name_start: usize) -> String {
    let line_start = text[..name_start.min(text.len())]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    text[line_start..name_start.min(text.len())]
        .chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .collect()
}

fn insertion_offset(
    text: &str,
    ty: &TypeInfo,
    type_indent: &str,
    body: &str,
) -> Option<(usize, String)> {
    let close_index = text[..ty.span_end.min(text.len())].rfind('}')?;
    if close_index < ty.span_start {
        return None;
    }
    let close_line_start = text[..close_index].rfind('\n').map_or(0, |index| index + 1);
    if text[close_line_start..close_index].trim().is_empty() {
        Some((close_line_start, format!("{body}\n")))
    } else {
        Some((close_index, format!("\n{body}\n{type_indent}")))
    }
}

fn instance_fields_with<'a>(ty: &'a TypeInfo, selected: Option<&[String]>) -> Vec<&'a MemberType> {
    ty.members
        .iter()
        .filter(|member| {
            member.kind == SymbolKind::Field
                && !member.is_static
                && !member.name.is_empty()
                && !member.type_display.is_empty()
                && !member.name.starts_with('$')
                && selected.is_none_or(|names| names.contains(&member.name))
        })
        .collect()
}

fn field_value(field: &MemberType, selected: bool) -> Value {
    json!({
        "name": field.name,
        "type": field.type_display,
        "isSelected": selected,
        "isFinal": field.is_final,
        "handleIdentifier": field.name,
    })
}

fn field_names_from_params(params: &Value, key: &str) -> Option<Vec<String>> {
    let array = params.get(key)?.as_array()?;
    let mut names = Vec::new();
    for item in array {
        if let Some(text) = item.as_str() {
            names.push(text.to_owned());
        } else if let Some(name) = item.get("name").and_then(Value::as_str) {
            names.push(name.to_owned());
        } else if let Some(name) = item
            .get("field")
            .and_then(|field| field.get("name"))
            .and_then(Value::as_str)
        {
            names.push(name.to_owned());
        }
    }
    Some(names)
}

/// Parses `"String combine(String left, int n)"` into return type and parameter
/// `(type, name)` pairs. Tolerates leading modifiers.
fn parse_signature(detail: &str) -> Option<(String, Vec<(String, String)>)> {
    let open = detail.find('(')?;
    let close = detail.rfind(')')?;
    if close < open {
        return None;
    }
    let before = detail[..open].trim();
    let name = before.split_whitespace().last()?;
    let return_type = before[..before.len() - name.len()].trim();
    let return_type = if return_type.is_empty() {
        String::new()
    } else {
        return_type
            .split_whitespace()
            .filter(|word| {
                !matches!(
                    *word,
                    "public"
                        | "protected"
                        | "private"
                        | "static"
                        | "abstract"
                        | "final"
                        | "default"
                        | "synchronized"
                        | "native"
                        | "strictfp"
                )
            })
            .collect::<Vec<_>>()
            .join(" ")
    };
    let params = parse_param_list(&detail[open + 1..close]);
    Some((return_type, params))
}

fn parse_param_list(inner: &str) -> Vec<(String, String)> {
    let mut params = Vec::new();
    for (index, raw) in split_top_level(inner, ',').into_iter().enumerate() {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let raw = raw
            .split_whitespace()
            .filter(|word| !matches!(*word, "final"))
            .collect::<Vec<_>>()
            .join(" ");
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        // Separate a trailing parameter name from the type.
        let trimmed = raw.trim_end_matches("...");
        let last_space = find_last_top_level_space(trimmed);
        let (ty, name) = match last_space {
            Some(space) if !trimmed.ends_with("[]") || !looks_like_type_only(trimmed) => {
                let candidate_name = trimmed[space + 1..].trim();
                if is_identifier(candidate_name)
                    && !candidate_name.chars().all(|c| c == '[' || c == ']')
                {
                    let mut ty = raw[..space].trim().to_owned();
                    if raw.ends_with("...") && !ty.ends_with("...") {
                        ty.push_str("...");
                    }
                    (ty, candidate_name.to_owned())
                } else {
                    (raw.to_owned(), format!("arg{index}"))
                }
            }
            _ => (raw.to_owned(), format!("arg{index}")),
        };
        let ty = ty
            .trim_end_matches(|c: char| c == ' ' || c == '\t')
            .replace(" ...", "...");
        params.push((ty, name));
    }
    params
}

fn looks_like_type_only(text: &str) -> bool {
    text.ends_with("[]") || text.ends_with("...")
}

fn is_identifier(text: &str) -> bool {
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|ch| ch == '_' || ch == '$' || ch.is_alphabetic())
        && chars.all(|ch| ch == '_' || ch == '$' || ch.is_alphanumeric())
}

fn find_last_top_level_space(text: &str) -> Option<usize> {
    let mut depth = 0i32;
    let mut last = None;
    for (index, ch) in text.char_indices() {
        match ch {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth -= 1,
            ch if ch.is_whitespace() && depth <= 0 => last = Some(index),
            _ => {}
        }
    }
    last
}

pub(super) fn split_top_level(inner: &str, separator: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (index, ch) in inner.char_indices() {
        match ch {
            '<' | '(' | '[' | '{' => depth += 1,
            '>' | ')' | ']' | '}' => depth -= 1,
            ch if ch == separator && depth == 0 => {
                parts.push(inner[start..index].trim());
                start = index + ch.len_utf8();
            }
            _ => {}
        }
    }
    let tail = inner[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

fn erased_param_type(param: &str) -> String {
    let base = param.trim().trim_end_matches("...").to_owned();
    let (simple, _) = split_type_display(&base);
    let mut text = simple.to_owned();
    if param.ends_with("...") {
        text.push_str("[]");
    }
    if base.matches("[]").count() > 0 && !text.ends_with("[]") {
        let dims = base.matches("[]").count();
        text = format!("{simple}{}", "[]".repeat(dims));
    }
    text
}

fn method_key(name: &str, params: &[(String, String)]) -> String {
    let list = params
        .iter()
        .map(|(ty, _)| erased_param_type(ty))
        .collect::<Vec<_>>()
        .join(",");
    format!("{name}({list})")
}

fn method_key_from_member(member: &MemberType) -> Option<String> {
    let (_, params) = parse_signature(&member.detail)?;
    Some(method_key(&member.name, &params))
}

fn type_args_of(display: &str) -> (&str, Vec<String>) {
    let trimmed = display.trim();
    let base = trimmed.split('<').next().unwrap_or(trimmed).trim();
    if let (Some(open), Some(_)) = (trimmed.find('<'), trimmed.rfind('>')) {
        let inner = &trimmed[open + 1..trimmed.len() - 1];
        let args = split_top_level(inner, ',')
            .into_iter()
            .map(|arg| {
                arg.trim()
                    .strip_prefix("? extends ")
                    .or_else(|| arg.strip_prefix("? super "))
                    .unwrap_or(arg.trim())
                    .to_owned()
            })
            .collect();
        (base, args)
    } else {
        (trimmed, Vec::new())
    }
}

fn builtin_or_model_type(
    server: &mut Server,
    model: &SemanticModel,
    display: &str,
) -> Option<(Vec<String>, Vec<Vec<String>>, Vec<MemberType>, Vec<String>)> {
    let base = display
        .split('<')
        .next()
        .unwrap_or(display)
        .trim()
        .rsplit('.')
        .next()
        .unwrap_or(display);
    if let Some(ty) = model.find_type(base) {
        let supers = if ty.supertypes_full.is_empty() {
            ty.supertypes.clone()
        } else {
            ty.supertypes_full.clone()
        };
        return Some((
            ty.type_params.clone(),
            ty.type_param_bounds.clone(),
            ty.members.clone(),
            supers,
        ));
    }
    // Workspace types declared in other files.
    let workspace_uri = {
        let files = server.workspace_files();
        files
            .iter()
            .find(|file| {
                file.symbols
                    .iter()
                    .any(|symbol| symbol.kind.is_type() && symbol.name == base)
            })
            .map(|file| file.uri.clone())
    };
    if let Some(uri) = workspace_uri
        && let Some(doc) = snapshot(server, &uri)
        && let Some(ty) = doc.model.as_ref().and_then(|found| found.find_type(base))
    {
        let supers = if ty.supertypes_full.is_empty() {
            ty.supertypes.clone()
        } else {
            ty.supertypes_full.clone()
        };
        return Some((
            ty.type_params.clone(),
            ty.type_param_bounds.clone(),
            ty.members.clone(),
            supers,
        ));
    }
    let index = builtins();
    let ty = index.find_type(display).or_else(|| index.find_type(base))?;
    Some((
        ty.type_params.clone(),
        ty.type_param_bounds.clone(),
        ty.members.clone(),
        if ty.supertypes_full.is_empty() {
            ty.supertypes.clone()
        } else {
            ty.supertypes_full.clone()
        },
    ))
}

/// Collects overridable methods of all supertypes of `ty`, with generic
/// substitution down the hierarchy. Returns `(member, declaring_type)` pairs.
pub(super) fn collect_super_methods(
    server: &mut Server,
    model: &SemanticModel,
    ty: &TypeInfo,
) -> Vec<(MemberType, String)> {
    let mut out = Vec::new();
    let mut visited = Vec::new();
    let sus = if ty.supertypes_full.is_empty() {
        &ty.supertypes
    } else {
        &ty.supertypes_full
    };
    for supertype in sus {
        collect_from_supertype(
            server,
            model,
            supertype,
            &HashMap::new(),
            &mut visited,
            &mut out,
            0,
        );
    }
    out
}

fn collect_from_supertype(
    server: &mut Server,
    model: &SemanticModel,
    display: &str,
    inherited: &HashMap<String, String>,
    visited: &mut Vec<String>,
    out: &mut Vec<(MemberType, String)>,
    depth: usize,
) {
    if depth > 12 {
        return;
    }
    let display = substitute_type(display, inherited);
    let (base, args) = type_args_of(&display);
    let simple = base.rsplit('.').next().unwrap_or(base);
    if simple == "Object" || visited.iter().any(|seen| seen == simple) {
        return;
    }
    visited.push(simple.to_owned());
    let Some((type_params, bounds, members, supertypes)) =
        builtin_or_model_type(server, model, &display)
    else {
        return;
    };
    let mut substitutions = HashMap::new();
    for (index, param) in type_params.iter().enumerate() {
        let param_name = param.split_whitespace().next().unwrap_or(param);
        let arg = args.get(index).map(|arg| arg.trim()).unwrap_or("");
        if !arg.is_empty() && arg != "?" {
            substitutions.insert(param_name.to_owned(), arg.to_owned());
        } else if args.len() < type_params.len() {
            // A raw supertype: use the erasure of the type parameter.
            let erased = bounds
                .get(index)
                .and_then(|bounds| bounds.first())
                .map(|bound| bound.trim().to_owned())
                .filter(|bound| !bound.is_empty())
                .unwrap_or_else(|| "Object".to_owned());
            substitutions.insert(param_name.to_owned(), erased);
        }
    }
    for member in members {
        if member.kind != SymbolKind::Method
            || member.is_static
            || member.is_private
            || member.name == "<init>"
        {
            continue;
        }
        let mut member = if substitutions.is_empty() {
            member
        } else {
            member.substituted(&substitutions)
        };
        while let Some(base) = member.name.strip_suffix("[]").map(str::to_owned) {
            member.name = base;
        }
        out.push((member, simple.to_owned()));
    }
    let mut next_inherited = inherited.clone();
    next_inherited.extend(substitutions);
    for parent in supertypes {
        collect_from_supertype(
            server,
            model,
            &parent,
            &next_inherited,
            visited,
            out,
            depth + 1,
        );
    }
}

fn modifiers_text(member: &MemberType, is_override: bool) -> String {
    let mut text = String::new();
    if is_override {
        text.push_str("@Override ");
    }
    if member.is_abstract || !member.is_public {
        text.push_str("public ");
    } else {
        text.push_str("public ");
    }
    text
}

fn generic_params_text(member: &MemberType) -> String {
    if member.type_params.is_empty() {
        return String::new();
    }
    let mut parts = Vec::new();
    for (index, param) in member.type_params.iter().enumerate() {
        let bounds = member
            .type_param_bounds
            .get(index)
            .filter(|bounds| !bounds.is_empty());
        if let Some(bounds) = bounds {
            parts.push(format!("{param} extends {}", bounds.join(" & ")));
        } else {
            parts.push(param.clone());
        }
    }
    format!("<{}> ", parts.join(", "))
}

fn throws_text(member: &MemberType) -> String {
    if member.throws.is_empty() {
        String::new()
    } else {
        format!(" throws {}", member.throws.join(", "))
    }
}

fn method_stub(
    member: &MemberType,
    indent: &str,
    with_override: bool,
    delegate_target: Option<&str>,
) -> String {
    let (return_type, params) = parse_signature(&member.detail)
        .unwrap_or_else(|| (member.type_display.clone(), Vec::new()));
    let return_type = if return_type.is_empty() {
        member.type_display.clone()
    } else {
        return_type
    };
    let params_text = params
        .iter()
        .map(|(ty, name)| format!("{ty} {name}"))
        .collect::<Vec<_>>()
        .join(", ");
    let args = params
        .iter()
        .map(|(_, name)| name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let generic = generic_params_text(member);
    let throws = throws_text(member);
    let mut out = String::new();
    if with_override {
        out.push_str(&format!("{indent}@Override\n"));
    }
    out.push_str(&format!(
        "{indent}public {generic}{return_type} {}({params_text}){throws} {{\n",
        member.name
    ));
    if let Some(target) = delegate_target {
        if return_type == "void" {
            out.push_str(&format!("{indent}    {target}.{}({args});\n", member.name));
        } else {
            out.push_str(&format!(
                "{indent}    return {target}.{}({args});\n",
                member.name
            ));
        }
    } else if return_type == "void" {
        out.push_str(&format!(
            "{indent}    throw new UnsupportedOperationException(\"TODO\");\n"
        ));
    } else {
        out.push_str(&format!(
            "{indent}    throw new UnsupportedOperationException(\"TODO\");\n"
        ));
    }
    out.push_str(&format!("{indent}}}"));
    out
}

fn collect_type_names_from_members(members: &[&MemberType]) -> Vec<String> {
    let mut names = Vec::new();
    for member in members {
        let text = format!(
            "{} {} {}",
            member.detail,
            member.throws.join(" "),
            member.type_params.join(" ")
        );
        collect_uppercase_idents(&text, &mut names);
    }
    names
}

fn collect_uppercase_idents(text: &str, out: &mut Vec<String>) {
    let mut index = 0usize;
    while index < text.len() {
        let ch = text[index..].chars().next().expect("char boundary");
        if crate::java::is_ident_start(ch) {
            let start = index;
            index += ch.len_utf8();
            while index < text.len() {
                let next = text[index..].chars().next().expect("char boundary");
                if crate::java::is_ident_continue(next) {
                    index += next.len_utf8();
                } else {
                    break;
                }
            }
            let word = &text[start..index];
            if word
                .chars()
                .next()
                .is_some_and(|first| first.is_uppercase())
                && !is_java_keyword_type(word)
                && !out.iter().any(|existing| existing == word)
            {
                out.push(word.to_owned());
            }
        } else {
            index += ch.len_utf8();
        }
    }
}

fn is_java_keyword_type(word: &str) -> bool {
    matches!(word, "String" | "Object" | "Override" | "SuppressWarnings") && word.len() <= 2
        || word == "TODO"
}

fn imports_edit(
    doc: &Snapshot,
    model: &SemanticModel,
    type_names: &[String],
) -> Option<(usize, String)> {
    let mut needed: Vec<(String, String)> = Vec::new();
    let visible = |simple: &str| -> bool {
        if model.package.split('.').last() == Some(simple) {
            return true;
        }
        model.import_decls.iter().any(|import| {
            if import.is_static {
                return false;
            }
            if import.is_wildcard {
                return true;
            }
            import.simple_name == simple
        })
    };
    for name in type_names {
        if visible(name) {
            continue;
        }
        // A type declared in the same file needs no import.
        if model.types.iter().any(|ty| ty.name == *name) {
            continue;
        }
        let mut found = None;
        if let Some(ty) = builtins().find_type(name) {
            if !ty.package.is_empty() && ty.package != "java.lang" {
                found = Some(format!("{}.{}", ty.package, ty.name));
            }
        }
        if found.is_none()
            && let Some(root_files) = None::<Vec<PathBuf>>
        {
            let _ = root_files;
        }
        if let Some(fqn) = found
            && !needed.iter().any(|(existing, _)| existing == name)
            && !model.import_decls.iter().any(|import| import.path == fqn)
        {
            needed.push((name.clone(), fqn));
        }
    }
    if needed.is_empty() {
        return None;
    }
    needed.sort_by(|a, b| a.1.cmp(&b.1));
    let lines: String = needed
        .iter()
        .map(|(_, fqn)| format!("import {fqn};{}", doc.line_ending))
        .collect();
    let insert_at = if let Some(last) = model.import_decls.iter().map(|i| i.span_end).max() {
        doc.text[last..]
            .find('\n')
            .map_or(doc.text.len(), |index| last + index + 1)
    } else if let Some((_, end)) = model.package_span {
        doc.text[end..]
            .find('\n')
            .map_or(doc.text.len(), |index| end + index + 1)
    } else {
        0
    };
    let prefix = if insert_at == 0 {
        format!("{lines}")
    } else {
        String::new()
    };
    let _ = prefix;
    Some((
        insert_at,
        if insert_at == 0 {
            format!("{lines}{}", doc.line_ending)
        } else {
            lines
        },
    ))
}

fn add_imports_for(
    doc: &Snapshot,
    model: &SemanticModel,
    type_names: &[String],
    edits: &mut Vec<Value>,
) {
    let mut wanted: Vec<String> = Vec::new();
    for name in type_names {
        let ty_param = model.types.iter().any(|ty| {
            ty.type_params
                .iter()
                .any(|param| param.split_whitespace().next() == Some(name.as_str()))
        });
        if ty_param || wanted.contains(name) {
            continue;
        }
        wanted.push(name.clone());
    }
    if let Some((offset, text)) = imports_edit(doc, model, &wanted) {
        edits.push(doc.edit(offset, offset, text));
    }
}

fn returns_error(message: &str) -> Value {
    json!({"errorMessage": message})
}

pub(super) fn list_overridable_methods(server: &mut Server, params: &Value) -> Value {
    let Some((doc, offset)) = context_snapshot(server, params) else {
        return json!({"type": "", "methods": []});
    };
    let Some(model) = doc.model.as_ref() else {
        return json!({"type": "", "methods": []});
    };
    let Some(ty) = doc.enclosing_type(offset) else {
        return json!({"type": "", "methods": []});
    };
    let mut existing = Vec::new();
    for member in &ty.members {
        if member.kind == SymbolKind::Method
            && let Some(key) = method_key_from_member(member)
        {
            existing.push(key);
        }
    }
    let mut seen = Vec::new();
    let mut methods = Vec::new();
    for (member, declaring) in collect_super_methods(server, model, ty) {
        let Some(key) = method_key_from_member(&member) else {
            continue;
        };
        if seen.contains(&key) {
            continue;
        }
        seen.push(key.clone());
        let (return_type, params) = parse_signature(&member.detail)
            .unwrap_or_else(|| (member.type_display.clone(), Vec::new()));
        let param_types: Vec<String> = params.iter().map(|(ty, _)| ty.clone()).collect();
        let unimplemented = !existing.contains(&key);
        let mut entry = json!({
            "name": member.name,
            "declaringClass": declaring,
            "parameters": param_types,
            "returnType": return_type,
            "unimplemented": unimplemented,
            "isAbstract": member.is_abstract,
            "isDefault": member.is_default,
            "isStatic": member.is_static,
            "isFinal": member.is_final,
            "signature": member.detail,
            "throws": member.throws,
            "typeParams": member.type_params,
            "typeParamBounds": member.type_param_bounds,
            "modifiers": {
                "public": member.is_public,
                "protected": member.is_protected,
                "private": member.is_private,
            },
        });
        entry["handleIdentifier"] = json!(entry.to_string());
        methods.push(entry);
    }
    json!({"type": ty.name, "methods": methods})
}

pub(super) fn add_overridable_methods(server: &mut Server, params: &Value) -> Value {
    let Some((doc, offset)) = context_snapshot(server, params) else {
        return empty_edit();
    };
    let Some(model) = doc.model.as_ref() else {
        return empty_edit();
    };
    let Some(ty) = doc.enclosing_type(offset) else {
        return empty_edit();
    };
    let selected = params
        .get("overridableMethods")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if selected.is_empty() {
        return empty_edit();
    }
    let indent = type_indent(&doc.text, ty.name_start);
    let member_indent = format!("{indent}    ");
    let mut blocks = Vec::new();
    let mut used_types = Vec::new();
    for entry in selected {
        let signature = entry.get("signature").and_then(Value::as_str);
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if name.is_empty() {
            continue;
        }
        let (return_type, params_list) = match signature {
            Some(signature) => parse_signature(signature).unwrap_or_else(|| {
                (
                    entry
                        .get("returnType")
                        .and_then(Value::as_str)
                        .unwrap_or("void")
                        .to_owned(),
                    Vec::new(),
                )
            }),
            None => {
                let return_type = entry
                    .get("returnType")
                    .and_then(Value::as_str)
                    .unwrap_or("void")
                    .to_owned();
                let params_list = entry
                    .get("parameters")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .enumerate()
                    .filter_map(|(index, ty)| {
                        ty.as_str().map(|ty| (ty.to_owned(), format!("arg{index}")))
                    })
                    .collect();
                (return_type, params_list)
            }
        };
        let type_params: Vec<String> = entry
            .get("typeParams")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        let bounds: Vec<Vec<String>> = entry
            .get("typeParamBounds")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|bounds| {
                bounds
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .collect();
        let throws: Vec<String> = entry
            .get("throws")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        let member = MemberType {
            name: name.to_owned(),
            kind: SymbolKind::Method,
            type_name: split_type_display(&return_type).0.to_owned(),
            type_display: return_type.clone(),
            detail: format!(
                "{return_type} {name}({})",
                params_list
                    .iter()
                    .map(|(t, n)| format!("{t} {n}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            qualified_detail: None,
            name_start: 0,
            name_end: 0,
            is_static: false,
            is_final: false,
            type_params,
            type_param_bounds: bounds,
            is_abstract: false,
            is_default: false,
            is_private: false,
            is_public: true,
            is_protected: false,
            is_deprecated: false,
            throws,
        };
        collect_uppercase_idents(
            &format!(
                "{} {}",
                return_type,
                params_list
                    .iter()
                    .map(|(t, _)| t.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
            &mut used_types,
        );
        blocks.push(method_stub(&member, &member_indent, true, None));
    }
    if blocks.is_empty() {
        return empty_edit();
    }
    let body = blocks.join("\n\n");
    let Some((insert_at, text)) = insertion_offset(&doc.text, ty, &indent, &body) else {
        return empty_edit();
    };
    let mut edits = vec![doc.edit(insert_at, insert_at, text)];
    add_imports_for(&doc, model, &used_types, &mut edits);
    text_edits(&doc.uri, edits)
}

pub(super) fn check_constructors_status(server: &mut Server, params: &Value) -> Value {
    let Some((doc, offset)) = context_snapshot(server, params) else {
        return returns_error("No class here");
    };
    let Some(_model) = doc.model.as_ref() else {
        return returns_error("No class here");
    };
    let Some(ty) = doc.enclosing_type(offset) else {
        return returns_error("No class here");
    };
    if !matches!(
        ty.kind,
        SymbolKind::Class | SymbolKind::Enum | SymbolKind::Record
    ) {
        return returns_error("Constructors can only be generated for a class");
    }
    let fields: Vec<Value> = instance_fields_with(ty, None)
        .into_iter()
        .map(|field| field_value(field, true))
        .collect();
    let constructors: Vec<Value> = ty
        .members
        .iter()
        .filter(|member| member.kind == SymbolKind::Constructor)
        .map(|member| json!({"name": member.name, "signature": member.detail}))
        .collect();
    json!({"fields": fields, "constructors": constructors})
}

pub(super) fn generate_constructors(server: &mut Server, params: &Value) -> Value {
    let Some((doc, offset)) = context_snapshot(server, params) else {
        return empty_edit();
    };
    let Some(_model) = doc.model.as_ref() else {
        return empty_edit();
    };
    let Some(ty) = doc.enclosing_type(offset) else {
        return empty_edit();
    };
    let selected = field_names_from_params(params, "fields");
    let fields = instance_fields_with(ty, selected.as_deref());
    if fields.is_empty() {
        return empty_edit();
    }
    let param_types: Vec<String> = fields
        .iter()
        .map(|f| erased_param_type(&f.type_display))
        .collect();
    let already = ty.members.iter().any(|member| {
        member.kind == SymbolKind::Constructor
            && parse_signature(&member.detail).is_some_and(|(_, params)| {
                params
                    .iter()
                    .map(|(ty, _)| erased_param_type(ty))
                    .collect::<Vec<_>>()
                    == param_types
            })
    });
    if already {
        return returns_error("A constructor with the same signature already exists");
    }
    let indent = type_indent(&doc.text, ty.name_start);
    let member_indent = format!("{indent}    ");
    let params_text = fields
        .iter()
        .map(|field| format!("{} {}", field.type_display, field.name))
        .collect::<Vec<_>>()
        .join(", ");
    let assignments = fields
        .iter()
        .map(|field| format!("{member_indent}    this.{} = {};", field.name, field.name))
        .collect::<Vec<_>>()
        .join(&doc.line_ending);
    let visibility = if ty.is_public { "public " } else { "" };
    let body = format!(
        "{member_indent}{visibility}{}({params_text}) {{{}{assignments}{}{member_indent}}}",
        ty.name, doc.line_ending, doc.line_ending
    );
    let Some((insert_at, text)) = insertion_offset(&doc.text, ty, &indent, &body) else {
        return empty_edit();
    };
    text_edits(&doc.uri, vec![doc.edit(insert_at, insert_at, text)])
}

pub(super) fn resolve_unimplemented_accessors(server: &mut Server, params: &Value) -> Value {
    let Some((doc, offset)) = context_snapshot(server, params) else {
        return json!([]);
    };
    let Some(_model) = doc.model.as_ref() else {
        return json!([]);
    };
    let Some(ty) = doc.enclosing_type(offset) else {
        return json!([]);
    };
    if !matches!(ty.kind, SymbolKind::Class) {
        return json!([]);
    }
    let kind = params.get("kind").and_then(Value::as_str).unwrap_or("BOTH");
    let has = |name: &str| {
        ty.members
            .iter()
            .any(|member| member.kind == SymbolKind::Method && member.name == name)
    };
    let mut result = Vec::new();
    for field in instance_fields_with(ty, None) {
        let capitalized = capitalize(&field.name);
        let boolean = field.type_display == "boolean";
        let getter = if boolean {
            format!("is{capitalized}")
        } else {
            format!("get{capitalized}")
        };
        let setter = format!("set{capitalized}");
        if matches!(kind, "GETTER" | "BOTH") && !has(&getter) {
            result.push(json!({
                "fieldName": field.name,
                "typeName": field.type_display,
                "kind": "GETTER",
                "isFinal": field.is_final,
                "isSelected": true,
                "handleIdentifier": format!("GETTER:{}", field.name),
            }));
        }
        if matches!(kind, "SETTER" | "BOTH") && !field.is_final && !has(&setter) {
            result.push(json!({
                "fieldName": field.name,
                "typeName": field.type_display,
                "kind": "SETTER",
                "isFinal": false,
                "isSelected": true,
                "handleIdentifier": format!("SETTER:{}", field.name),
            }));
        }
    }
    Value::Array(result)
}

pub(super) fn generate_accessors(server: &mut Server, params: &Value) -> Value {
    let Some((doc, offset)) = context_snapshot(server, params) else {
        return empty_edit();
    };
    let Some(model) = doc.model.as_ref() else {
        return empty_edit();
    };
    let Some(ty) = doc.enclosing_type(offset) else {
        return empty_edit();
    };
    let accesses = params
        .get("accessors")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let indent = type_indent(&doc.text, ty.name_start);
    let member_indent = format!("{indent}    ");
    let mut blocks = Vec::new();
    for accessor in accesses {
        let field_name = accessor
            .get("fieldName")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let type_name = accessor
            .get("typeName")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let kind = accessor
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("BOTH");
        if field_name.is_empty() || type_name.is_empty() {
            continue;
        }
        let capitalized = capitalize(field_name);
        let boolean = type_name == "boolean";
        let getter = if boolean {
            format!("is{capitalized}")
        } else {
            format!("get{capitalized}")
        };
        let setter = format!("set{capitalized}");
        let has = |name: &str| {
            ty.members
                .iter()
                .any(|member| member.kind == SymbolKind::Method && member.name == name)
        };
        let visibility = if ty.kind == SymbolKind::Interface {
            ""
        } else if ty.is_public {
            "public "
        } else {
            ""
        };
        if matches!(kind, "GETTER" | "BOTH") && !has(&getter) {
            blocks.push(format!(
                "{member_indent}{visibility}{type_name} {getter}() {{{0}{member_indent}    return this.{field_name};{0}{member_indent}}}",
                doc.line_ending
            ));
        }
        if matches!(kind, "SETTER" | "BOTH") && !has(&setter) {
            blocks.push(format!(
                "{member_indent}{visibility}void {setter}({type_name} {field_name}) {{{0}{member_indent}    this.{field_name} = {field_name};{0}{member_indent}}}",
                doc.line_ending
            ));
        }
    }
    if blocks.is_empty() {
        return returns_error("No accessors to generate");
    }
    let body = blocks.join(&format!("{0}{0}", doc.line_ending));
    let Some((insert_at, text)) = insertion_offset(&doc.text, ty, &indent, &body) else {
        return empty_edit();
    };
    let _ = model;
    text_edits(&doc.uri, vec![doc.edit(insert_at, insert_at, text)])
}

pub(super) fn check_hash_code_equals_status(server: &mut Server, params: &Value) -> Value {
    let Some((doc, offset)) = context_snapshot(server, params) else {
        return returns_error("No class here");
    };
    let Some(_model) = doc.model.as_ref() else {
        return returns_error("No class here");
    };
    let Some(ty) = doc.enclosing_type(offset) else {
        return returns_error("No class here");
    };
    let fields: Vec<Value> = instance_fields_with(ty, None)
        .into_iter()
        .map(|field| field_value(field, true))
        .collect();
    json!({"fields": fields, "exists": ty.members.iter().any(|m| m.kind == SymbolKind::Method && m.name == "equals") && ty.members.iter().any(|m| m.kind == SymbolKind::Method && m.name == "hashCode")})
}

pub(super) fn generate_hash_code_equals(server: &mut Server, params: &Value) -> Value {
    let Some((doc, offset)) = context_snapshot(server, params) else {
        return empty_edit();
    };
    let Some(model) = doc.model.as_ref() else {
        return empty_edit();
    };
    let Some(ty) = doc.enclosing_type(offset) else {
        return empty_edit();
    };
    let selected = field_names_from_params(params, "fields");
    let fields = instance_fields_with(ty, selected.as_deref());
    let regenerate = params
        .get("regenerate")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let indent = type_indent(&doc.text, ty.name_start);
    let member_indent = format!("{indent}    ");
    let has = |name: &str| {
        ty.members
            .iter()
            .any(|member| member.kind == SymbolKind::Method && member.name == name)
    };
    let mut blocks = Vec::new();
    if !has("equals") || regenerate {
        let comparisons: Vec<String> = fields
            .iter()
            .map(|field| equals_expression(&field.type_display, &field.name))
            .collect();
        let condition = if comparisons.is_empty() {
            "        return true;".to_owned()
        } else {
            format!("        return {};", comparisons.join(" && "))
        };
        blocks.push(format!(
            "{member_indent}@Override{0}{member_indent}public boolean equals(Object obj) {{{0}{member_indent}    if (this == obj) {{{0}{member_indent}        return true;{0}{member_indent}    }}{0}{member_indent}    if (!(obj instanceof {name} other)) {{{0}{member_indent}        return false;{0}{member_indent}    }}{0}{member_indent}{condition}{0}{member_indent}}}",
            doc.line_ending,
            name = ty.name
        ));
    }
    if !has("hashCode") || regenerate {
        let mut lines = vec![format!("{member_indent}    int result = 1;")];
        for field in &fields {
            lines.push(format!(
                "{member_indent}    result = 31 * result + {};",
                hash_expression(&field.type_display, &field.name)
            ));
        }
        lines.push(format!("{member_indent}    return result;"));
        blocks.push(format!(
            "{member_indent}@Override{0}{member_indent}public int hashCode() {{{0}{1}{0}{member_indent}}}",
            doc.line_ending,
            lines.join(&doc.line_ending)
        ));
    }
    if blocks.is_empty() {
        return returns_error("equals and hashCode already exist");
    }
    let body = blocks.join(&format!("{0}{0}", doc.line_ending));
    let Some((insert_at, text)) = insertion_offset(&doc.text, ty, &indent, &body) else {
        return empty_edit();
    };
    let _ = model;
    text_edits(&doc.uri, vec![doc.edit(insert_at, insert_at, text)])
}

fn equals_expression(type_display: &str, field: &str) -> String {
    match type_display {
        "float" => format!("Float.compare({field}, other.{field}) == 0"),
        "double" => format!("Double.compare({field}, other.{field}) == 0"),
        "byte" | "short" | "int" | "long" | "char" | "boolean" => {
            format!("{field} == other.{field}")
        }
        _ if type_display.ends_with("[]") => {
            format!("java.util.Arrays.equals({field}, other.{field})")
        }
        _ => format!("java.util.Objects.equals({field}, other.{field})"),
    }
}

fn hash_expression(type_display: &str, field: &str) -> String {
    match type_display {
        "boolean" => format!("Boolean.hashCode({field})"),
        "byte" => format!("Byte.hashCode({field})"),
        "short" => format!("Short.hashCode({field})"),
        "char" => format!("Character.hashCode({field})"),
        "int" => format!("Integer.hashCode({field})"),
        "long" => format!("Long.hashCode({field})"),
        "float" => format!("Float.hashCode({field})"),
        "double" => format!("Double.hashCode({field})"),
        _ if type_display.ends_with("[]") => format!("java.util.Arrays.hashCode({field})"),
        _ => format!("java.util.Objects.hashCode({field})"),
    }
}

pub(super) fn check_to_string_status(server: &mut Server, params: &Value) -> Value {
    let Some((doc, offset)) = context_snapshot(server, params) else {
        return returns_error("No class here");
    };
    let Some(_model) = doc.model.as_ref() else {
        return returns_error("No class here");
    };
    let Some(ty) = doc.enclosing_type(offset) else {
        return returns_error("No class here");
    };
    let exists = ty.members.iter().any(|member| {
        member.kind == SymbolKind::Method
            && member.name == "toString"
            && member.detail.contains("toString()")
    });
    let fields: Vec<Value> = instance_fields_with(ty, None)
        .into_iter()
        .map(|field| field_value(field, true))
        .collect();
    json!({"exists": exists, "fields": fields})
}

pub(super) fn generate_to_string(server: &mut Server, params: &Value) -> Value {
    let Some((doc, offset)) = context_snapshot(server, params) else {
        return empty_edit();
    };
    let Some(_model) = doc.model.as_ref() else {
        return empty_edit();
    };
    let Some(ty) = doc.enclosing_type(offset) else {
        return empty_edit();
    };
    let selected = field_names_from_params(params, "fields");
    let fields = instance_fields_with(ty, selected.as_deref());
    let indent = type_indent(&doc.text, ty.name_start);
    let member_indent = format!("{indent}    ");
    let expression = if fields.is_empty() {
        format!("\"{}{{}}\"", ty.name)
    } else {
        let value = |field: &MemberType| {
            if field.type_display.ends_with("[]") {
                format!("java.util.Arrays.toString({})", field.name)
            } else {
                field.name.clone()
            }
        };
        let mut rendered = format!("\"{}{{{}=", ty.name, fields[0].name);
        rendered.push_str(&format!("\" + {} + \"", value(fields[0])));
        for field in &fields[1..] {
            rendered.push_str(&format!(", {}=\" + {} + \"", field.name, value(field)));
        }
        rendered.push_str("}\"");
        rendered
    };
    let body = format!(
        "{member_indent}@Override{0}{member_indent}public String toString() {{{0}{member_indent}    return {expression};{0}{member_indent}}}",
        doc.line_ending
    );
    let Some((insert_at, text)) = insertion_offset(&doc.text, ty, &indent, &body) else {
        return empty_edit();
    };
    text_edits(&doc.uri, vec![doc.edit(insert_at, insert_at, text)])
}

fn delegate_methods_for(
    server: &mut Server,
    model: &SemanticModel,
    field: &MemberType,
) -> Vec<(MemberType, String)> {
    let mut methods = Vec::new();
    let mut visited = Vec::new();
    collect_from_supertype(
        server,
        model,
        &field.type_display,
        &HashMap::new(),
        &mut visited,
        &mut methods,
        0,
    );
    // Object's methods are also delegated by JDT only when selected; keep public ones.
    let mut seen = Vec::new();
    let mut result = Vec::new();
    for (member, _) in methods {
        if member.name == "toString" || member.name == "hashCode" || member.name == "equals" {
            continue;
        }
        if let Some(key) = method_key_from_member(&member)
            && !seen.contains(&key)
        {
            seen.push(key);
            result.push((member, field.type_display.clone()));
        }
    }
    let _ = server;
    result
}

pub(super) fn check_delegate_methods_status(server: &mut Server, params: &Value) -> Value {
    let Some((doc, offset)) = context_snapshot(server, params) else {
        return json!({"delegateFields": []});
    };
    let Some(model) = doc.model.as_ref() else {
        return json!({"delegateFields": []});
    };
    let Some(ty) = doc.enclosing_type(offset) else {
        return json!({"delegateFields": []});
    };
    let mut delegate_fields = Vec::new();
    for field in instance_fields_with(ty, None) {
        let methods = delegate_methods_for(server, model, field);
        if methods.is_empty() {
            continue;
        }
        let method_values: Vec<Value> = methods
            .into_iter()
            .map(|(member, owner)| {
                let (return_type, params_list) = parse_signature(&member.detail)
                    .unwrap_or_else(|| (member.type_display.clone(), Vec::new()));
                let mut value = json!({
                    "name": member.name,
                    "returnType": return_type,
                    "parameters": params_list.iter().map(|(ty, _)| ty.clone()).collect::<Vec<_>>(),
                    "paramNames": params_list.iter().map(|(_, name)| name.clone()).collect::<Vec<_>>(),
                    "signature": member.detail,
                    "throws": member.throws,
                    "owner": owner,
                    "isVoid": return_type == "void",
                });
                value["handleIdentifier"] = json!(format!("{}:{}", field.name, member.detail));
                value
            })
            .collect();
        delegate_fields.push(json!({
            "field": {
                "name": field.name,
                "type": field.type_display,
                "nameStart": field.name_start,
                "nameEnd": field.name_end,
            },
            "delegateMethods": method_values,
        }));
    }
    json!({"delegateFields": delegate_fields})
}

pub(super) fn generate_delegate_methods(server: &mut Server, params: &Value) -> Value {
    let Some((doc, offset)) = context_snapshot(server, params) else {
        return empty_edit();
    };
    let Some(model) = doc.model.as_ref() else {
        return empty_edit();
    };
    let Some(ty) = doc.enclosing_type(offset) else {
        return empty_edit();
    };
    let entries = params
        .get("delegateEntries")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let indent = type_indent(&doc.text, ty.name_start);
    let member_indent = format!("{indent}    ");
    let mut blocks = Vec::new();
    let mut used_types = Vec::new();
    let mut seen = Vec::new();
    for entry in entries {
        let field = entry.get("field").cloned().unwrap_or(Value::Null);
        let method = entry.get("delegateMethod").cloned().unwrap_or(Value::Null);
        let field_name = field
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let _field_type = field
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let name = method
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if field_name.is_empty() || name.is_empty() {
            continue;
        }
        let signature = method.get("signature").and_then(Value::as_str);
        let (return_type, params_list) = match signature {
            Some(sig) => parse_signature(sig).unwrap_or_else(|| ("void".to_owned(), Vec::new())),
            None => {
                let return_type = method
                    .get("returnType")
                    .and_then(Value::as_str)
                    .unwrap_or("void")
                    .to_owned();
                let types = method
                    .get("parameters")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                let names = method
                    .get("paramNames")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                let mut params = Vec::new();
                for (index, ty) in types.into_iter().enumerate() {
                    let name = names
                        .get(index)
                        .cloned()
                        .unwrap_or_else(|| format!("arg{index}"));
                    params.push((ty, name));
                }
                (return_type, params)
            }
        };
        let mut member = MemberType {
            name: name.to_owned(),
            kind: SymbolKind::Method,
            type_name: split_type_display(&return_type).0.to_owned(),
            type_display: return_type.clone(),
            detail: method
                .get("signature")
                .and_then(Value::as_str)
                .unwrap_or(&format!(
                    "{return_type} {name}({})",
                    params_list
                        .iter()
                        .map(|(ty, n)| format!("{ty} {n}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
                .to_owned(),
            qualified_detail: None,
            name_start: 0,
            name_end: 0,
            is_static: false,
            is_final: false,
            type_params: Vec::new(),
            type_param_bounds: Vec::new(),
            is_abstract: false,
            is_default: false,
            is_private: false,
            is_public: true,
            is_protected: false,
            is_deprecated: false,
            throws: method
                .get("throws")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
        };
        let key = method_key_from_member(&member).unwrap_or_default();
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        // Check existing methods in the class.
        let exists = ty.members.iter().any(|existing| {
            existing.kind == SymbolKind::Method
                && method_key_from_member(existing).as_deref()
                    == Some(method_key_from_member(&member).unwrap_or_default().as_str())
        });
        if exists {
            continue;
        }
        collect_uppercase_idents(&member.detail, &mut used_types);
        blocks.push(method_stub(
            &member,
            &member_indent,
            false,
            Some(&format!("this.{field_name}")),
        ));
        let _ = &mut member;
    }
    if blocks.is_empty() {
        return empty_edit();
    }
    let body = blocks.join(&format!("{0}{0}", doc.line_ending));
    let Some((insert_at, text)) = insertion_offset(&doc.text, ty, &indent, &body) else {
        return empty_edit();
    };
    let mut edits = vec![doc.edit(insert_at, insert_at, text)];
    add_imports_for(&doc, model, &used_types, &mut edits);
    text_edits(&doc.uri, edits)
}

/// Exposed for other modules: missing override stubs with @Override.
pub(super) fn missing_override_stubs(
    text: &str,
    model: &SemanticModel,
    offset: usize,
) -> Option<(String, Vec<crate::overrides::OverrideStub>, usize, String)> {
    overrides::missing_overrides_for_offset(text, model, offset)
}
