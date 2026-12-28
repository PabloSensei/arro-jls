//! Extract Method for expressions and statements. The return type, parameter
//! types, type variables and checked exceptions come from the structured type
//! engine; the generated method is placed into the innermost enclosing type.

use std::collections::{HashMap, HashSet};

use super::*;
use crate::java::{TokKind, Token, token_text};
use crate::types::{self as ty, TypeId, TypeVarId};

pub(crate) struct MethodExtraction {
    pub edits: Vec<(usize, usize, String)>,
    pub name: String,
}

fn trim_selection(text: &str, start: usize, end: usize) -> Option<(usize, usize)> {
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
    Some((start + leading, start + leading + trimmed.len()))
}

fn skip_ws(text: &str, mut pos: usize) -> usize {
    pos = pos.min(text.len());
    while let Some(ch) = text[pos..].chars().next() {
        if !ch.is_whitespace() {
            break;
        }
        pos += ch.len_utf8();
    }
    pos
}

fn assignment_follows(text: &str, pos: usize) -> bool {
    let rest = &text[skip_ws(text, pos)..];
    if rest.starts_with("==") || rest.starts_with("=>") || rest.starts_with("->") {
        return false;
    }
    [
        "=", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "<<=", ">>=", ">>>=", "++", "--",
    ]
    .iter()
    .any(|operator| rest.starts_with(operator))
}

fn inc_dec_before(text: &str, pos: usize) -> bool {
    let before = text[..pos.min(text.len())].trim_end();
    before.ends_with("++") || before.ends_with("--")
}

fn is_assignment_target(text: &str, start: usize, end: usize) -> bool {
    assignment_follows(text, end) || inc_dec_before(text, start)
}

fn inside_annotation(text: &str, tokens: &[Token], start: usize) -> bool {
    let mut open: Vec<usize> = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        if token.start >= start {
            break;
        }
        match token.kind {
            TokKind::LParen => open.push(index),
            TokKind::RParen => {
                open.pop();
            }
            _ => {}
        }
    }
    for open_index in open.into_iter().rev() {
        let mut cursor = open_index;
        let mut saw_ident = false;
        while cursor > 0 {
            let previous = tokens[cursor - 1];
            if previous.kind == TokKind::Ident {
                saw_ident = true;
                cursor -= 1;
            } else if previous.kind == TokKind::Dot {
                cursor -= 1;
            } else {
                break;
            }
        }
        if !saw_ident || cursor == 0 || tokens[cursor - 1].kind != TokKind::At {
            continue;
        }
        if tokens.get(cursor).is_some_and(|token| {
            token.kind == TokKind::Ident && token_text(text, token) == "interface"
        }) {
            continue;
        }
        return true;
    }
    false
}

fn inside_case_label(text: &str, tokens: &[Token], start: usize) -> bool {
    let mut paren = 0i32;
    for token in tokens.iter().rev() {
        if token.start >= start {
            continue;
        }
        match token.kind {
            TokKind::RParen => paren += 1,
            TokKind::LParen if paren > 0 => paren -= 1,
            _ => {}
        }
        if paren > 0 {
            continue;
        }
        if token.kind == TokKind::Ident {
            let word = token_text(text, token);
            if word == "when" {
                return false;
            }
            if word == "case" {
                return true;
            }
            if word == "default" {
                return false;
            }
        }
        if matches!(
            token.kind,
            TokKind::Colon | TokKind::Semicolon | TokKind::LBrace | TokKind::RBrace
        ) {
            return false;
        }
    }
    false
}

fn modified_local_in(
    text: &str,
    tokens: &[Token],
    model: &SemanticModel,
    start: usize,
    end: usize,
) -> Option<String> {
    for (index, token) in tokens.iter().enumerate() {
        if token.kind != TokKind::Ident || token.start < start || token.end > end {
            continue;
        }
        if index > 0 && tokens[index - 1].kind == TokKind::Dot {
            continue;
        }
        let word = token_text(text, token);
        let Some(local) = model.resolve_local(word, token.start) else {
            continue;
        };
        if local.name_start >= start && local.name_end <= end {
            continue;
        }
        if assignment_follows(text, token.end) || inc_dec_before(text, token.start) {
            return Some(local.name.clone());
        }
    }
    None
}

fn exact_expression_record(
    model: &SemanticModel,
    start: usize,
    end: usize,
) -> Option<&crate::typeinfer::ExprTypeRecord> {
    let analysis = model.analysis.as_ref()?;
    let mut found: Option<&crate::typeinfer::ExprTypeRecord> = None;
    for record in &analysis.exprs {
        if record.is_type || record.start != start || record.end != end {
            continue;
        }
        if found.is_none_or(|current| ty::is_unknown(current.ty) && !ty::is_unknown(record.ty)) {
            found = Some(record);
        }
    }
    found
}

pub(crate) fn has_expression_record(model: &SemanticModel, start: usize, end: usize) -> bool {
    exact_expression_record(model, start, end).is_some()
}

fn enclosing_owner(
    model: &SemanticModel,
    start: usize,
    end: usize,
) -> Option<&crate::model::TypeInfo> {
    model
        .types
        .iter()
        .filter(|ty| {
            ty.kind.is_type()
                && (!ty.name.starts_with('<') || ty.name == "<compact>")
                && ty.span_start <= start
                && end <= ty.span_end
        })
        .min_by_key(|ty| ty.span_end.saturating_sub(ty.span_start))
}

fn enclosing_signature(
    model: &SemanticModel,
    start: usize,
    end: usize,
) -> Option<&crate::model::SignatureInfo> {
    model
        .signatures
        .iter()
        .filter(|signature| {
            signature
                .body_span
                .is_some_and(|(body_start, body_end)| body_start <= start && end <= body_end)
        })
        .min_by_key(|signature| {
            signature
                .body_span
                .map(|(start, end)| end.saturating_sub(start))
                .unwrap_or(usize::MAX)
        })
}

fn static_context_at(
    text: &str,
    model: &SemanticModel,
    tokens: &[Token],
    start: usize,
    end: usize,
    record: Option<&crate::typeinfer::ExprTypeRecord>,
    owner: Option<&crate::model::TypeInfo>,
) -> bool {
    if let Some(record) = record {
        return record.static_context;
    }
    if let Some(analysis) = &model.analysis {
        if let Some(covering) = analysis
            .exprs
            .iter()
            .filter(|expr| expr.start <= start && end <= expr.end)
            .min_by_key(|expr| expr.end.saturating_sub(expr.start))
        {
            return covering.static_context;
        }
        if let Some(inner) = analysis
            .exprs
            .iter()
            .find(|expr| start <= expr.start && expr.end <= end)
        {
            return inner.static_context;
        }
    }
    if let Some(signature) = enclosing_signature(model, start, end) {
        return signature.is_static;
    }
    if let Some(owner) = owner {
        for decl in &model.var_decls {
            if decl.is_field
                && decl
                    .init_span
                    .is_some_and(|(init_start, init_end)| init_start <= start && end <= init_end)
                && let Some(member) = owner.members.iter().find(|member| {
                    member.name == decl.name
                        && matches!(member.kind, SymbolKind::Field | SymbolKind::Enum)
                })
            {
                return member.is_static;
            }
        }
    }
    let mut open: Vec<usize> = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        if token.start >= start {
            break;
        }
        match token.kind {
            TokKind::LBrace => open.push(index),
            TokKind::RBrace => {
                open.pop();
            }
            _ => {}
        }
    }
    if let Some(&open_index) = open.last() {
        if open_index > 0 {
            let previous = tokens[open_index - 1];
            if previous.kind == TokKind::Ident && token_text(text, &previous) == "static" {
                return true;
            }
        }
    }
    false
}

fn local_type_id(model: &SemanticModel, local: &crate::model::LocalSymbol) -> Option<TypeId> {
    let analysis = model.analysis.as_ref()?;
    if let Some(analyzed) = analysis.locals.iter().find(|analyzed| {
        analyzed.name == local.name
            && analyzed.name_start == local.name_start
            && analyzed.name_end == local.name_end
    }) {
        if !ty::is_unknown(analyzed.ty) {
            return Some(analyzed.ty);
        }
    }
    analysis
        .locals
        .iter()
        .find(|analyzed| {
            analyzed.name == local.name
                && analyzed.scope_start == local.scope_start
                && analyzed.scope_end == local.scope_end
        })
        .map(|analyzed| analyzed.ty)
        .filter(|ty_id| !ty::is_unknown(*ty_id))
}

fn is_local_use_token(
    text: &str,
    tokens: &[Token],
    index: usize,
    start: usize,
    end: usize,
) -> bool {
    let token = tokens[index];
    if token.kind != TokKind::Ident || token.start < start || token.end > end {
        return false;
    }
    if index > 0 && tokens[index - 1].kind == TokKind::Dot {
        return false;
    }
    let before = text[..token.start].trim_end();
    if before.ends_with("::") {
        return false;
    }
    let after = &text[skip_ws(text, token.end)..];
    if after.starts_with('(') {
        return false;
    }
    if after.starts_with(".class") || after.starts_with(".this") || after.starts_with(".super") {
        return false;
    }
    true
}

fn used_locals(
    text: &str,
    tokens: &[Token],
    model: &SemanticModel,
    start: usize,
    end: usize,
) -> Vec<crate::model::LocalSymbol> {
    let mut locals: Vec<crate::model::LocalSymbol> = Vec::new();
    for (index, _) in tokens.iter().enumerate() {
        if !is_local_use_token(text, tokens, index, start, end) {
            continue;
        }
        let token = tokens[index];
        let word = token_text(text, &token);
        let Some(local) = model.resolve_local(word, token.start) else {
            continue;
        };
        if (local.name_start >= start && local.name_end <= end)
            || (local.scope_start >= start && local.scope_end <= end)
        {
            continue;
        }
        if locals.iter().any(|existing| {
            existing.name_start == local.name_start && existing.name_end == local.name_end
        }) {
            continue;
        }
        // A type reference is not a value even if a local shadows its name.
        if model
            .type_refs
            .iter()
            .any(|type_ref| type_ref.start <= token.start && token.end <= type_ref.end)
        {
            continue;
        }
        locals.push(local.clone());
    }
    locals.sort_by_key(|local| local.name_start);
    locals
}

fn checked_throws_in(model: &SemanticModel, start: usize, end: usize) -> Vec<TypeId> {
    let Some(analysis) = &model.analysis else {
        return Vec::new();
    };
    let mut calls: Vec<&crate::typeinfer::CallRecord> = analysis
        .calls
        .iter()
        .filter(|call| {
            let call_end = call.paren_end.max(call.name_end);
            call.name_start >= start && call_end <= end
        })
        .collect();
    calls.sort_by_key(|call| call.name_start);
    let mut throws: Vec<TypeId> = Vec::new();
    for call in calls {
        if call
            .enclosing_lambda
            .is_some_and(|(lambda_start, lambda_end)| lambda_start >= start && lambda_end <= end)
        {
            continue;
        }
        let call_end = call.paren_end.max(call.name_end);
        if model.types.iter().any(|ty| {
            ty.kind.is_type()
                && ty.span_start >= start
                && ty.span_end <= end
                && ty.span_start <= call.name_start
                && call_end <= ty.span_end
        }) {
            continue;
        }
        for &exception in &call.checked_throws {
            if !throws.contains(&exception) {
                throws.push(exception);
            }
        }
    }
    throws
}

struct ImportPlan<'a> {
    model: &'a SemanticModel,
    planned: HashMap<String, String>,
    imports: Vec<String>,
}

impl<'a> ImportPlan<'a> {
    fn new(model: &'a SemanticModel) -> Self {
        Self {
            model,
            planned: HashMap::new(),
            imports: Vec::new(),
        }
    }

    fn writable_error() -> String {
        "The type of the selected expression cannot be written in source".to_owned()
    }

    fn class_text(&mut self, key: &str) -> Result<String, String> {
        let key = key.trim();
        if key.is_empty() || key.starts_with('<') || key.contains('$') || key.contains('@') {
            return Err(Self::writable_error());
        }
        if !key.contains('.') {
            return Ok(key.to_owned());
        }
        let simple = key.rsplit('.').next().unwrap_or(key);
        if simple.is_empty()
            || !simple
                .chars()
                .next()
                .is_some_and(crate::java::is_ident_start)
        {
            return Err(Self::writable_error());
        }
        let package = key.rsplit_once('.').map_or("", |(package, _)| package);
        if self.model.package.is_empty()
            && key
                .split('.')
                .next()
                .is_some_and(|first| first.chars().next().is_some_and(char::is_uppercase))
        {
            return Ok(key.to_owned());
        }
        if package == "java.lang" && simple.chars().next().is_some_and(char::is_uppercase) {
            return Ok(simple.to_owned());
        }
        if package == self.model.package {
            return Ok(simple.to_owned());
        }
        if self.model.types.iter().any(|ty| {
            ty.kind.is_type()
                && ty
                    .name
                    .rsplit('.')
                    .next()
                    .is_some_and(|name| name == simple)
        }) {
            return Ok(simple.to_owned());
        }
        for import in &self.model.import_decls {
            if import.is_static || import.is_wildcard {
                continue;
            }
            if import.simple_name == simple {
                if import.path == key {
                    return Ok(simple.to_owned());
                }
                return Ok(key.to_owned());
            }
        }
        for import in &self.model.import_decls {
            if !import.is_static && import.is_wildcard {
                if let Some(prefix) = import.path.strip_suffix(".*")
                    && key
                        .strip_prefix(&format!("{prefix}."))
                        .is_some_and(|rest| !rest.contains('.'))
                {
                    return Ok(simple.to_owned());
                }
            }
        }
        if let Some(existing) = self.planned.get(simple) {
            if existing == key {
                return Ok(simple.to_owned());
            }
            return Ok(key.to_owned());
        }
        self.planned.insert(simple.to_owned(), key.to_owned());
        if !self.imports.iter().any(|existing| existing == key) {
            self.imports.push(key.to_owned());
        }
        Ok(simple.to_owned())
    }

    fn render(&mut self, id: TypeId, depth: usize) -> Result<String, String> {
        if depth > 24 {
            return Err(Self::writable_error());
        }
        match ty::get(id) {
            ty::Ty::Unknown => Err(Self::writable_error()),
            ty::Ty::Void => Ok("void".to_owned()),
            ty::Ty::Null => Ok("Object".to_owned()),
            ty::Ty::Prim(prim) => Ok(prim.name().to_owned()),
            ty::Ty::Class(class_ty) => {
                let base = if let Some(enclosing) = class_ty.enclosing
                    && matches!(ty::get(enclosing), ty::Ty::Class(ref outer) if !outer.args.is_empty())
                {
                    format!(
                        "{}.{}",
                        self.render(enclosing, depth + 1)?,
                        self.class_text(&class_ty.name)?
                    )
                } else {
                    self.class_text(&class_ty.name)?
                };
                if class_ty.args.is_empty() {
                    Ok(base)
                } else {
                    let mut args = Vec::with_capacity(class_ty.args.len());
                    for &arg in &class_ty.args {
                        args.push(self.render(arg, depth + 1)?);
                    }
                    Ok(format!("{base}<{}>", args.join(", ")))
                }
            }
            ty::Ty::Array(element) => {
                let inner = self.render(element, depth + 1)?;
                Ok(format!("{inner}[]"))
            }
            ty::Ty::Var(var) => {
                let data = ty::var_data(var);
                if data.is_inference
                    || data.capture_origin.is_some()
                    || data.name.starts_with("capture")
                {
                    return Err(Self::writable_error());
                }
                Ok(data.name.to_string())
            }
            ty::Ty::Wildcard { kind, bound } => match (kind, bound) {
                (ty::WildKind::Unbounded, _) => Ok("?".to_owned()),
                (ty::WildKind::Extends, Some(bound)) => {
                    Ok(format!("? extends {}", self.render(bound, depth + 1)?))
                }
                (ty::WildKind::Super, Some(bound)) => {
                    Ok(format!("? super {}", self.render(bound, depth + 1)?))
                }
                (_, None) => Ok("?".to_owned()),
            },
            ty::Ty::Intersection(_) => Err(Self::writable_error()),
        }
    }
}

fn collect_type_vars(
    id: TypeId,
    out: &mut Vec<TypeVarId>,
    seen: &mut HashSet<TypeVarId>,
    depth: usize,
) {
    if depth > 24 {
        return;
    }
    match ty::get(id) {
        ty::Ty::Var(var) => {
            if !seen.insert(var) {
                return;
            }
            out.push(var);
            for bound in ty::var_bounds(var) {
                collect_type_vars(bound, out, seen, depth + 1);
            }
        }
        ty::Ty::Class(class_ty) => {
            if let Some(enclosing) = class_ty.enclosing {
                collect_type_vars(enclosing, out, seen, depth + 1);
            }
            for &arg in &class_ty.args {
                collect_type_vars(arg, out, seen, depth + 1);
            }
        }
        ty::Ty::Array(element) => collect_type_vars(element, out, seen, depth + 1),
        ty::Ty::Wildcard {
            bound: Some(bound), ..
        } => collect_type_vars(bound, out, seen, depth + 1),
        ty::Ty::Intersection(parts) => {
            for part in parts {
                collect_type_vars(part, out, seen, depth + 1);
            }
        }
        _ => {}
    }
}

fn method_type_param_names(
    model: &SemanticModel,
    start: usize,
    end: usize,
    owner: Option<&crate::model::TypeInfo>,
) -> HashSet<String> {
    let Some(signature) = enclosing_signature(model, start, end) else {
        return HashSet::new();
    };
    let member = owner
        .and_then(|ty| {
            ty.members.iter().find(|member| {
                member.name_start == signature.name_start
                    && member.name_end == signature.name_end
                    && matches!(member.kind, SymbolKind::Method | SymbolKind::Constructor)
            })
        })
        .or_else(|| {
            model
                .types
                .iter()
                .flat_map(|ty| &ty.members)
                .find(|member| {
                    member.name_start == signature.name_start
                        && member.name_end == signature.name_end
                        && matches!(member.kind, SymbolKind::Method | SymbolKind::Constructor)
                })
        });
    member
        .map(|member| member.type_params.iter().cloned().collect())
        .unwrap_or_default()
}

fn annotation_type_owner(text: &str, owner: &crate::model::TypeInfo) -> bool {
    let before = text[..owner.name_start.min(text.len())].trim_end();
    before.ends_with("@interface")
}

fn unique_method_name(text: &str) -> String {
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
    if !contains("extracted") {
        return "extracted".to_owned();
    }
    let mut index = 2;
    loop {
        let candidate = format!("extracted{index}");
        if !contains(&candidate) {
            return candidate;
        }
        index += 1;
    }
}

fn import_edits(
    text: &str,
    model: &SemanticModel,
    imports: &[String],
) -> Vec<(usize, usize, String)> {
    if imports.is_empty() {
        return Vec::new();
    }
    let line_ending = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let lines: String = imports
        .iter()
        .map(|fqn| format!("{line_ending}import {fqn};"))
        .collect();
    if let Some(last) = model
        .import_decls
        .iter()
        .max_by_key(|import| import.span_end)
    {
        vec![(last.span_end, last.span_end, lines)]
    } else if let Some((_, end)) = model.package_span {
        vec![(end, end, lines)]
    } else {
        vec![(
            0,
            0,
            format!(
                "import {};{line_ending}{line_ending}",
                imports.join(&format!(";{line_ending}import "))
            ),
        )]
    }
}

struct MethodHeader {
    name: String,
    params_text: String,
    args_text: String,
    return_text: String,
    is_void: bool,
    is_static: bool,
    type_params_text: String,
    throws_text: String,
    imports: Vec<String>,
}

#[allow(clippy::too_many_arguments)]
fn build_header(
    text: &str,
    model: &SemanticModel,
    tokens: &[Token],
    start: usize,
    end: usize,
    record: Option<&crate::typeinfer::ExprTypeRecord>,
    return_type: Option<TypeId>,
    params: &[crate::model::LocalSymbol],
    owner: Option<&crate::model::TypeInfo>,
) -> Result<MethodHeader, String> {
    let mut param_types: Vec<TypeId> = Vec::with_capacity(params.len());
    for param in params {
        let Some(ty_id) = local_type_id(model, param) else {
            return Err(format!(
                "Cannot infer the type of local variable '{}'",
                param.name
            ));
        };
        if ty::is_void(ty_id) || ty::is_unknown(ty_id) {
            return Err(format!(
                "Cannot infer the type of local variable '{}'",
                param.name
            ));
        }
        param_types.push(ty_id);
    }
    let throws = checked_throws_in(model, start, end);
    let mut is_static = static_context_at(text, model, tokens, start, end, record, owner);
    if !is_static
        && owner.is_some_and(|ty| ty.kind == SymbolKind::Interface)
        && owner.is_some_and(|ty| {
            model.var_decls.iter().any(|decl| {
                decl.is_field
                    && decl.owner_type == ty.name
                    && decl.init_span.is_some_and(|(init_start, init_end)| {
                        init_start <= start && end <= init_end
                    })
            })
        })
    {
        is_static = true;
    }
    let method_params = method_type_param_names(model, start, end, owner);
    let class_params: HashSet<String> = owner
        .map(|ty| ty.type_params.iter().cloned().collect())
        .unwrap_or_default();
    let mut type_vars: Vec<TypeVarId> = Vec::new();
    let mut seen_vars: HashSet<TypeVarId> = HashSet::new();
    if let Some(return_ty) = return_type {
        collect_type_vars(return_ty, &mut type_vars, &mut seen_vars, 0);
    }
    for &param_ty in &param_types {
        collect_type_vars(param_ty, &mut type_vars, &mut seen_vars, 0);
    }
    for &exception in &throws {
        collect_type_vars(exception, &mut type_vars, &mut seen_vars, 0);
    }
    let mut declared_names: Vec<String> = Vec::new();
    let mut declared_vars: Vec<(String, TypeVarId)> = Vec::new();
    for &var in &type_vars {
        let data = ty::var_data(var);
        let name = data.name.to_string();
        if data.is_inference || data.capture_origin.is_some() || name.starts_with("capture") {
            return Err(
                "The type of the selected expression cannot be written in source".to_owned(),
            );
        }
        let declare = method_params.contains(&name)
            || (is_static && class_params.contains(&name))
            || !class_params.contains(&name);
        if declare && !declared_names.contains(&name) {
            declared_names.push(name.clone());
            declared_vars.push((name, var));
        }
    }
    let mut plan = ImportPlan::new(model);
    let mut type_param_parts = Vec::new();
    for (name, var) in &declared_vars {
        let bounds = ty::var_bounds(*var);
        let mut rendered_bounds = Vec::new();
        for bound in bounds {
            if let ty::Ty::Class(ref class_ty) = ty::get(bound)
                && &*class_ty.name == "java.lang.Object"
            {
                continue;
            }
            rendered_bounds.push(plan.render(bound, 0)?);
        }
        if rendered_bounds.is_empty() {
            type_param_parts.push(name.clone());
        } else {
            type_param_parts.push(format!("{name} extends {}", rendered_bounds.join(" & ")));
        }
    }
    let type_params_text = if type_param_parts.is_empty() {
        String::new()
    } else {
        format!("<{}> ", type_param_parts.join(", "))
    };
    let (return_text, is_void) = match return_type {
        None => ("void".to_owned(), true),
        Some(ty_id) if ty::is_void(ty_id) => ("void".to_owned(), true),
        Some(ty_id) if ty::is_null(ty_id) => ("Object".to_owned(), false),
        Some(ty_id) => {
            if matches!(
                ty::get(ty_id),
                ty::Ty::Wildcard { .. } | ty::Ty::Intersection(_)
            ) {
                return Err(
                    "The type of the selected expression cannot be written in source".to_owned(),
                );
            }
            let rendered = plan.render(ty_id, 0)?;
            let is_void = rendered == "void";
            (rendered, is_void)
        }
    };
    let mut rendered_params = Vec::with_capacity(params.len());
    let mut rendered_param_types = Vec::with_capacity(params.len());
    for (param, &ty_id) in params.iter().zip(param_types.iter()) {
        let rendered = plan.render(ty_id, 0)?;
        rendered_param_types.push(rendered.clone());
        rendered_params.push(format!("{rendered} {}", param.name));
    }
    let mut rendered_throws = Vec::new();
    for &exception in &throws {
        let rendered = plan.render(exception, 0)?;
        if rendered.is_empty() || rendered == "unknown" || rendered == "?" {
            continue;
        }
        if !rendered_throws.iter().any(|existing| existing == &rendered) {
            rendered_throws.push(rendered);
        }
    }
    let throws_text = if rendered_throws.is_empty() {
        String::new()
    } else {
        format!(" throws {}", rendered_throws.join(", "))
    };
    let args_text = params
        .iter()
        .map(|param| param.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    Ok(MethodHeader {
        name: unique_method_name(text),
        params_text: rendered_params.join(", "),
        args_text,
        return_text,
        is_void,
        is_static,
        type_params_text,
        throws_text,
        imports: plan.imports,
    })
}

fn insert_method_body(
    text: &str,
    owner: &crate::model::TypeInfo,
    method: &str,
) -> Option<(usize, usize, String)> {
    let close_brace = text[..owner.span_end.min(text.len())].rfind('}')?;
    let close_line_start = text[..close_brace].rfind('\n').map_or(0, |index| index + 1);
    if text[close_line_start..close_brace].trim().is_empty() {
        Some((close_line_start, close_line_start, method.to_owned()))
    } else {
        Some((close_brace, close_brace, format!("\n{method}")))
    }
}

fn indentation_for(text: &str, offset: usize) -> String {
    let line_start = text[..offset.min(text.len())]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    text[line_start..offset.min(text.len())]
        .chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .collect()
}

fn body_lines(
    text: &str,
    start: usize,
    trimmed: &str,
    body_indent: &str,
    prefix: &str,
) -> Vec<String> {
    let base_indent = indentation_for(text, start);
    let mut lines = Vec::new();
    for (index, line) in trimmed.lines().enumerate() {
        if index == 0 {
            lines.push(format!("{body_indent}{prefix}{line}"));
        } else if line.trim().is_empty() {
            lines.push(String::new());
        } else {
            let rest = line.strip_prefix(base_indent.as_str()).unwrap_or(line);
            lines.push(format!("{body_indent}{rest}"));
        }
    }
    lines
}

fn owner_body_depth(tokens: &[Token], owner: &crate::model::TypeInfo, start: usize) -> i32 {
    let mut depth = 0i32;
    for token in tokens {
        if token.start < owner.span_start {
            continue;
        }
        if token.start >= start {
            break;
        }
        match token.kind {
            TokKind::LBrace => depth += 1,
            TokKind::RBrace => depth -= 1,
            _ => {}
        }
    }
    depth
}

fn statement_boundary_before(text: &str, start: usize) -> bool {
    let line_start = text[..start.min(text.len())]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    if text[line_start..start.min(text.len())].trim().is_empty() {
        return true;
    }
    let before = text[..start.min(text.len())].trim_end();
    if let Some(ch) = before.chars().next_back()
        && matches!(ch, ';' | '{' | '}' | ')' | ':' | '>')
    {
        return true;
    }
    ["do", "else", "try", "finally"].iter().any(|keyword| {
        before.strip_suffix(keyword).is_some_and(|prefix| {
            prefix
                .chars()
                .next_back()
                .is_none_or(|ch| !(ch.is_alphanumeric() || ch == '_' || ch == '$'))
        })
    })
}

fn local_declaration_initializer(
    text: &str,
    model: &SemanticModel,
    start: usize,
    end: usize,
) -> Option<(usize, usize)> {
    if !text.get(start..end)?.trim_end().ends_with(';') {
        return None;
    }
    let mut found: Option<(usize, usize)> = None;
    for decl in &model.var_decls {
        if decl.is_field || decl.name.is_empty() {
            continue;
        }
        let Some((init_start, init_end)) = decl.init_span else {
            continue;
        };
        if init_start >= init_end
            || !(start <= decl.type_start
                && decl.type_start <= decl.name_start
                && decl.name_end <= init_start
                && init_end <= end)
        {
            continue;
        }
        if text.get(init_end..end).map(str::trim) != Some(";") {
            continue;
        }
        if found.is_some() {
            return None;
        }
        found = Some((init_start, init_end));
    }
    found
}

pub(crate) fn extract_method(
    text: &str,
    model: &SemanticModel,
    tokens: &[Token],
    start: usize,
    end: usize,
) -> Result<MethodExtraction, String> {
    let Some((start, end)) = trim_selection(text, start, end) else {
        return Err("Select an expression or statements to extract".to_owned());
    };
    if start > text.len() || end > text.len() {
        return Err("Invalid selection".to_owned());
    }
    let trimmed = &text[start..end];
    if is_assignment_target(text, start, end) {
        return Err("Cannot extract an assignment target".to_owned());
    }
    if inside_annotation(text, tokens, start) {
        return Err("Cannot extract an annotation constant".to_owned());
    }
    if inside_case_label(text, tokens, start) {
        return Err("Cannot extract a case label".to_owned());
    }
    let mut expression_record = exact_expression_record(model, start, end);
    let mut target_start = start;
    let mut target_end = end;
    if expression_record.is_none()
        && trimmed.ends_with(';')
        && let Some((init_start, init_end)) = local_declaration_initializer(text, model, start, end)
        && let Some(record) = exact_expression_record(model, init_start, init_end)
    {
        expression_record = Some(record);
        target_start = init_start;
        target_end = init_end;
    }
    let is_expression = expression_record.is_some();
    if !is_expression && !(trimmed.ends_with(';') || trimmed.ends_with('}')) {
        return Err("The selection is not an expression".to_owned());
    }
    if is_expression {
        let target_text = text[target_start..target_end].trim();
        if target_text.starts_with('{') && target_text.ends_with('}') {
            return Err("An array initializer cannot be extracted".to_owned());
        }
        if target_text == "super" {
            return Err("Cannot extract 'super'".to_owned());
        }
    }
    let owner = enclosing_owner(model, start, end);
    let Some(owner) = owner else {
        return Err("No enclosing type".to_owned());
    };
    if annotation_type_owner(text, owner) {
        return Err("Cannot extract a method in an annotation type".to_owned());
    }
    if let Some(local) = modified_local_in(text, tokens, model, start, end) {
        if is_expression {
            return Err(format!(
                "The selected expression assigns to local variable '{local}'"
            ));
        }
        return Err(format!(
            "The selected statements modify local variable '{local}'"
        ));
    }
    let locals = used_locals(text, tokens, model, target_start, target_end);
    let header = build_header(
        text,
        model,
        tokens,
        target_start,
        target_end,
        expression_record,
        if is_expression {
            expression_record.map(|record| record.ty)
        } else {
            None
        },
        &locals,
        Some(owner),
    )?;
    if is_expression {
        let is_void = header.is_void;
        if is_void {
            let after = &text[skip_ws(text, target_end)..];
            let before = text[..target_start].trim_end();
            let statement_boundary = before
                .chars()
                .next_back()
                .is_none_or(|ch| matches!(ch, ';' | '{' | '}' | ')' | ':' | '>'));
            if !after.starts_with(';') || !statement_boundary {
                return Err("A void expression can only be extracted as a statement".to_owned());
            }
        }
    } else {
        let required_depth = if owner.name == "<compact>" { 1 } else { 2 };
        if owner_body_depth(tokens, owner, start) < required_depth {
            return Err("Select statements inside a method or initializer".to_owned());
        }
        if !statement_boundary_before(text, start) {
            return Err("The selection is not a statement".to_owned());
        }
        for token in tokens {
            if token.kind != TokKind::Ident || token.start < start || token.end > end {
                continue;
            }
            let word = token_text(text, token);
            if matches!(word, "return" | "throw" | "break" | "continue" | "yield") {
                return Err(
                    "Statements with return, throw, break, continue or yield cannot be extracted"
                        .to_owned(),
                );
            }
        }
        for decl in &model.var_decls {
            if decl.is_field
                || decl.name.is_empty()
                || !(start <= decl.name_start && decl.name_end <= end)
            {
                continue;
            }
            for (index, token) in tokens.iter().enumerate() {
                if token.kind != TokKind::Ident
                    || token.start < end
                    || token.end > owner.span_end
                    || token_text(text, token) != decl.name
                {
                    continue;
                }
                if index > 0 && tokens[index - 1].kind == TokKind::Dot {
                    continue;
                }
                if let Some(local) = model.resolve_local(&decl.name, token.start)
                    && local.name_start == decl.name_start
                    && local.name_end == decl.name_end
                {
                    return Err(format!(
                        "The extracted statements declare '{}', which is used afterwards",
                        decl.name
                    ));
                }
            }
        }
    }
    let close_brace = text[..owner.span_end.min(text.len())]
        .rfind('}')
        .ok_or_else(|| "No enclosing type".to_owned())?;
    let close_line_start = text[..close_brace].rfind('\n').map_or(0, |index| index + 1);
    let close_indent: String = text[close_line_start..close_brace]
        .chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .collect();
    let member_indent = format!("{close_indent}    ");
    let body_indent = format!("{member_indent}    ");
    let static_kw = if header.is_static { "static " } else { "" };
    let header_line = format!(
        "{member_indent}private {static_kw}{}{} {}({}){} {{",
        header.type_params_text,
        header.return_text,
        header.name,
        header.params_text,
        header.throws_text
    );
    let expression_text = &text[target_start..target_end];
    let lines = if is_expression {
        let prefix = if header.is_void { "" } else { "return " };
        let mut body = body_lines(text, target_start, expression_text, &body_indent, prefix);
        if let Some(last) = body.last_mut() {
            last.push(';');
        }
        body
    } else {
        body_lines(text, start, trimmed, &body_indent, "")
    };
    let method_body = format!("{header_line}\n{}\n{member_indent}}}\n", lines.join("\n"));
    let insertion = insert_method_body(text, owner, &method_body)
        .ok_or_else(|| "No enclosing type".to_owned())?;
    let replacement = if is_expression {
        format!("{}({})", header.name, header.args_text)
    } else {
        format!("{}({});", header.name, header.args_text)
    };
    let replace_start = if is_expression { target_start } else { start };
    let replace_end = if is_expression { target_end } else { end };
    let mut edits = vec![insertion, (replace_start, replace_end, replacement)];
    edits.extend(import_edits(text, model, &header.imports));
    Ok(MethodExtraction {
        edits,
        name: header.name,
    })
}

/// Enclosing expressions around a caret, innermost first.
pub(crate) fn infer_expression_spans(
    text: &str,
    model: &SemanticModel,
    offset: usize,
    command: &str,
) -> Vec<(usize, usize)> {
    let include_void = command == "extractMethod";
    let mut spans: Vec<(usize, usize)> = Vec::new();
    if let Some(analysis) = &model.analysis {
        for record in &analysis.exprs {
            if record.is_type
                || record.start >= record.end
                || record.end > text.len()
                || !(record.start <= offset && offset <= record.end)
            {
                continue;
            }
            if !include_void && ty::is_void(record.ty) {
                continue;
            }
            spans.push((record.start, record.end));
        }
    }
    spans.sort_by_key(|(start, end)| (end.saturating_sub(*start), *start));
    spans.dedup();
    spans
}

/// The expression or trimmed statement span nearest to a caret for codeAction.
pub(crate) fn caret_selection(
    text: &str,
    model: &SemanticModel,
    offset: usize,
) -> Option<(usize, usize)> {
    let spans = infer_expression_spans(text, model, offset, "extractMethod");
    if let Some((start, end)) = spans
        .iter()
        .copied()
        .find(|(_start, end)| offset < *end)
        .or_else(|| spans.first().copied())
    {
        return trim_selection(text, start, end);
    }
    let line_start = text[..offset.min(text.len())]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let line_end = text[offset.min(text.len())..]
        .find('\n')
        .map_or(text.len(), |index| offset.min(text.len()) + index);
    trim_selection(text, line_start, line_end)
}
