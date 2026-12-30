//! Conservative unresolved import/type diagnostics for open documents.
//!
//! Checks only run once the workspace index is available, skip files with
//! wildcard imports, and never report unresolved member accesses on external
//! hierarchies. Explicit imports are validated against workspace models plus
//! the embedded/external JDK index.

use std::collections::HashSet;

use crate::builtins::{BuiltinIndex, builtins};
use crate::java::{TokKind, Token};
use crate::model::{ImportInfo, SemanticModel};
use crate::semantic;

#[derive(Clone, Debug)]
pub struct UnresolvedIssue {
    pub start: usize,
    pub end: usize,
    pub message: String,
    pub code: &'static str,
    pub name: String,
}

pub fn analyze(
    model: &SemanticModel,
    tokens: &[Token],
    text: &str,
    workspace_known: bool,
) -> Vec<UnresolvedIssue> {
    if !workspace_known {
        return Vec::new();
    }
    let index = builtins();
    let mut issues = Vec::new();
    let mut seen_imports: HashSet<(String, bool)> = HashSet::new();
    for import in &model.import_decls {
        if import.is_wildcard || import.is_module {
            continue;
        }
        if !seen_imports.insert((import.path.clone(), import.is_static)) {
            continue;
        }
        let internal_platform_import =
            import.path.starts_with("sun.") || import.path.starts_with("jdk.internal.");
        if !internal_platform_import
            && !import_exists(index, import)
            && !crate::project::import_may_be_generated(&import.path)
        {
            issues.push(UnresolvedIssue {
                start: import.span_start,
                end: import.span_end,
                message: format!("cannot resolve import '{}'", import.path),
                code: "unresolved-import",
                name: import.simple_name.clone(),
            });
        }
    }
    // Any package wildcard import can supply a type from a package we do not
    // index completely; skip unresolved-type diagnostics to avoid false positives.
    if model
        .import_decls
        .iter()
        .any(|import| import.is_wildcard && !import.is_static)
    {
        return issues;
    }
    let local_types: HashSet<&str> = model
        .types
        .iter()
        .map(|ty| ty.name.as_str())
        .filter(|name| !name.starts_with('<'))
        .collect();
    let mut seen_refs: HashSet<(usize, usize, &str)> = HashSet::new();
    for site in &model.type_refs {
        if !seen_refs.insert((site.start, site.end, site.name.as_str())) {
            continue;
        }
        let name = site.name.as_str();
        if name.is_empty()
            || matches!(name, "var" | "void")
            || (model.has_lombok && name == "val")
            || followed_by_method_reference(tokens, site.start)
            || preceded_by_qualified_new(text, tokens, site.start)
        {
            continue;
        }
        // A qualified path can start with a package or an enclosing type.
        // Check the leading type name for qualified type references.
        let (check_name, qualified) = if site.full_path.contains('.') {
            let leading = site.full_path.split('.').next().unwrap_or(name);
            if leading
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_lowercase())
            {
                continue;
            }
            (leading, true)
        } else {
            (name, false)
        };
        if visible_type_param_at(model, tokens, text, site.start, check_name)
            || local_types.contains(check_name)
            || model.resolve_local(check_name, site.start).is_some()
        {
            continue;
        }
        let explicit_import = model.import_decls.iter().find(|import| {
            !import.is_wildcard && !import.is_static && import.simple_name == check_name
        });
        if explicit_import.is_some() {
            // Resolved imports cover the name; unresolved imports already have
            // their own diagnostic on the import statement.
            continue;
        }
        let static_import = model.import_decls.iter().any(|import| {
            !import.is_wildcard && import.is_static && import.simple_name == check_name
        });
        if static_import {
            continue;
        }
        if index.find_fqn(&format!("java.lang.{check_name}")).is_some()
            || semantic::has_type_fqn(&format!("java.lang.{check_name}"))
        {
            continue;
        }
        let fqn = if model.package.is_empty() {
            check_name.to_owned()
        } else {
            format!("{}.{}", model.package, check_name)
        };
        if semantic::has_type_fqn(&fqn) || index.find_fqn(&fqn).is_some() {
            continue;
        }
        if qualified && simple_type_in_scope(model, index, tokens, text, site.start, check_name) {
            continue;
        }
        if nested_type_visible(model, site.start, check_name) {
            continue;
        }
        if wildcard_import_provides_type(model, index, check_name) {
            continue;
        }
        if crate::project::type_may_be_generated(
            &model.package,
            check_name,
            crate::project::text_has_generator_annotation(text),
        ) {
            continue;
        }
        issues.push(UnresolvedIssue {
            start: site.start,
            end: site.end,
            message: format!("cannot find symbol: class {check_name}"),
            code: "unresolved-type",
            name: check_name.to_owned(),
        });
    }
    // Unqualified method calls in closed local hierarchies (skipped when any
    // wildcard/static import could supply the member).
    for call in &model.calls {
        if call.is_constructor
            || call.receiver_chain.is_some()
            || preceded_by_dot(tokens, call.name_start)
        {
            continue;
        }
        if has_static_import(model, &call.name)
            || static_wildcard_provides_member(model, index, &call.name)
            || member_resolution(model, index, call.name_start, &call.name)
        {
            continue;
        }
        let owner = call
            .target_display
            .as_deref()
            .or(call.target_type.as_deref())
            .unwrap_or("");
        let (base, _) = crate::model::split_type_display(owner);
        if base.is_empty() {
            continue;
        }
        issues.push(UnresolvedIssue {
            start: call.name_start,
            end: call.paren_end.max(call.name_end),
            message: format!("cannot find symbol: method {}", call.name),
            code: "unresolved-method",
            name: call.name.clone(),
        });
    }
    if !model.has_pattern_locals {
        let mut seen_idents: HashSet<(usize, usize, &str)> = HashSet::new();
        for site in &model.ident_sites {
            if !seen_idents.insert((site.start, site.end, site.name.as_str())) {
                continue;
            }
            if matches!(
                site.name.as_str(),
                "true" | "false" | "null" | "this" | "super"
            ) {
                continue;
            }
            if model.resolve_local(&site.name, site.start).is_some()
                || model.find_type(&site.name).is_some()
                || has_static_import(model, &site.name)
                || static_wildcard_provides_member(model, index, &site.name)
                || member_resolution(model, index, site.start, &site.name)
                || index
                    .find_fqn(&format!("java.lang.{}", site.name))
                    .is_some()
                || semantic::has_type_fqn(&format!("java.lang.{}", site.name))
            {
                continue;
            }
            if model.import_decls.iter().any(|import| {
                !import.is_static && !import.is_wildcard && import.simple_name == site.name
            }) {
                continue;
            }
            if !visible_type_param_at(model, tokens, text, site.start, &site.name)
                && simple_type_in_scope(model, index, tokens, text, site.start, &site.name)
            {
                continue;
            }
            if ident_followed_by_dot(tokens, site.start)
                && site
                    .name
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_lowercase())
            {
                continue;
            }
            issues.push(UnresolvedIssue {
                start: site.start,
                end: site.end,
                message: format!("cannot find symbol: variable {}", site.name),
                code: "unresolved-name",
                name: site.name.clone(),
            });
        }
    }
    issues
}

fn type_supertypes(model: &SemanticModel, name: &str) -> Vec<String> {
    if let Some(ty) = model.find_type(name) {
        return ty.supertypes.clone();
    }
    let simple = name.rsplit('.').next().unwrap_or(name);
    builtins()
        .types()
        .find(|ty| ty.name == name || ty.name == simple)
        .map(|ty| ty.supertypes.clone())
        .unwrap_or_default()
}

fn is_subtype_of(model: &SemanticModel, name: &str, target: &str) -> bool {
    if name == target {
        return true;
    }
    let mut visited = HashSet::new();
    let mut stack = vec![name.to_owned()];
    while let Some(current) = stack.pop() {
        if !visited.insert(current.clone()) {
            continue;
        }
        if current == target {
            return true;
        }
        for parent in type_supertypes(model, &current) {
            stack.push(parent);
        }
    }
    false
}

fn is_checked_exception(model: &SemanticModel, name: &str) -> Option<bool> {
    if !is_subtype_of(model, name, "Throwable") && !is_subtype_of(model, name, "Exception") {
        return None;
    }
    if is_subtype_of(model, name, "RuntimeException") || is_subtype_of(model, name, "Error") {
        return Some(false);
    }
    Some(true)
}

/// Reports explicit `throw new CheckedException()` statements in a method or
/// constructor body that neither declare nor catch the checked exception.
pub fn checked_exception_issues(model: &SemanticModel) -> Vec<UnresolvedIssue> {
    let mut issues = Vec::new();
    for site in &model.throw_sites {
        if site.in_catching_try || model.is_sneaky_throws_at(site.start) {
            continue;
        }
        let Some(exception) = site.exception_type.as_deref() else {
            continue;
        };
        let exception = exception.rsplit('.').next().unwrap_or(exception);
        if is_checked_exception(model, exception) != Some(true) {
            continue;
        }
        let Some(signature) = model
            .signatures
            .iter()
            .filter(|signature| {
                signature
                    .body_span
                    .is_some_and(|(start, end)| site.start >= start && site.start <= end)
            })
            .min_by_key(|signature| {
                signature
                    .body_span
                    .map(|(start, end)| end.saturating_sub(start))
                    .unwrap_or(usize::MAX)
            })
        else {
            continue;
        };
        let declared = signature.throws.iter().any(|declared| {
            declared.rsplit('.').next().unwrap_or(declared) == exception
                || is_subtype_of(model, exception, declared)
        });
        if !declared {
            issues.push(UnresolvedIssue {
                start: site.start,
                end: site.end.min(site.start.max(site.end)),
                message: format!(
                    "unreported exception {exception}; must be caught or declared to be thrown"
                ),
                code: "checked-exception",
                name: exception.to_owned(),
            });
        }
    }
    for call in &model.calls {
        if call.in_catching_try {
            continue;
        }
        let Some(target) = call
            .target_display
            .as_deref()
            .or(call.target_type.as_deref())
        else {
            continue;
        };
        let (owner, _) = crate::model::split_type_display(target);
        if owner.is_empty() {
            continue;
        }
        let candidates: Vec<_> = model
            .signatures
            .iter()
            .filter(|signature| {
                signature.owner == owner
                    && signature.name == call.name
                    && signature.is_constructor == call.is_constructor
                    && signature.body_span.is_some()
                    && {
                        let params = signature.params.len();
                        let varargs = signature.params.last().is_some_and(|param| param.varargs);
                        if varargs {
                            call.args.len() >= params.saturating_sub(1)
                        } else {
                            call.args.len() == params
                        }
                    }
            })
            .collect();
        if candidates.len() != 1 || candidates[0].throws.is_empty() {
            continue;
        }
        let signature = candidates[0];
        let Some(enclosing) = model
            .signatures
            .iter()
            .filter(|enclosing| {
                enclosing
                    .body_span
                    .is_some_and(|(start, end)| call.name_start >= start && call.name_start <= end)
            })
            .min_by_key(|enclosing| {
                enclosing
                    .body_span
                    .map(|(start, end)| end.saturating_sub(start))
                    .unwrap_or(usize::MAX)
            })
        else {
            continue;
        };
        for thrown in &signature.throws {
            let exception = thrown.rsplit('.').next().unwrap_or(thrown);
            if is_checked_exception(model, exception) != Some(true) {
                continue;
            }
            let declared = enclosing.throws.iter().any(|declared| {
                declared.rsplit('.').next().unwrap_or(declared) == exception
                    || is_subtype_of(model, exception, declared)
            });
            if !declared {
                issues.push(UnresolvedIssue {
                    start: call.name_start,
                    end: call.paren_end.max(call.name_end),
                    message: format!(
                        "unreported exception {exception}; must be caught or declared to be thrown"
                    ),
                    code: "checked-exception",
                    name: exception.to_owned(),
                });
            }
        }
    }
    let mut seen_overrides = HashSet::new();
    for signature in &model.signatures {
        if signature.is_constructor
            || signature.is_private
            || signature.is_static
            || signature.throws.is_empty()
        {
            continue;
        }
        let mut ancestors: Vec<String> = model
            .find_type(&signature.owner)
            .map(|ty| ty.supertypes.clone())
            .unwrap_or_default();
        let mut visited = HashSet::new();
        while let Some(parent) = ancestors.pop() {
            if !visited.insert(parent.clone()) {
                continue;
            }
            let Some(parent_type) = model.find_type(&parent) else {
                continue;
            };
            ancestors.extend(parent_type.supertypes.clone());
            for base in &model.signatures {
                if base.is_constructor
                    || base.is_private
                    || base.is_static
                    || base.owner != parent
                    || base.name != signature.name
                    || base.params.len() != signature.params.len()
                    || !base
                        .params
                        .iter()
                        .zip(&signature.params)
                        .all(|(base_param, param)| base_param.type_name == param.type_name)
                {
                    continue;
                }
                for thrown in &signature.throws {
                    let exception = thrown.rsplit('.').next().unwrap_or(thrown);
                    if is_checked_exception(model, exception) != Some(true) {
                        continue;
                    }
                    let allowed = base.throws.iter().any(|declared| {
                        declared.rsplit('.').next().unwrap_or(declared) == exception
                            || is_subtype_of(model, exception, declared)
                    });
                    if !allowed
                        && seen_overrides.insert((signature.name_start, exception.to_owned()))
                    {
                        issues.push(UnresolvedIssue {
                            start: signature.name_start,
                            end: signature.name_end,
                            message: format!("overridden method does not throw {exception}"),
                            code: "override-throws",
                            name: exception.to_owned(),
                        });
                    }
                }
            }
        }
    }
    issues
}

/// Conservative definite-assignment check for explicit local variables
/// without initializer: reports a use that appears before any simple textual
/// assignment in the variable's scope. Branch-sensitive cases are skipped
/// rather than risking false positives.
pub fn definite_assignment_issues(
    model: &SemanticModel,
    _text: &str,
    _tokens: &[Token],
) -> Vec<UnresolvedIssue> {
    model
        .flow_issues
        .iter()
        .map(|issue| UnresolvedIssue {
            start: issue.start,
            end: issue.end,
            message: issue.message.clone(),
            code: issue.code,
            name: issue.name.clone(),
        })
        .collect()
}

fn ident_followed_by_dot(tokens: &[Token], start: usize) -> bool {
    let Ok(index) = tokens.binary_search_by_key(&start, |token| token.start) else {
        return false;
    };
    tokens
        .get(index + 1)
        .is_some_and(|token| token.kind == TokKind::Dot)
}

fn preceded_by_qualified_new(text: &str, tokens: &[Token], start: usize) -> bool {
    let Ok(index) = tokens.binary_search_by_key(&start, |token| token.start) else {
        return false;
    };
    if index < 2 {
        return false;
    }
    let keyword = tokens[index - 1];
    let dot = tokens[index - 2];
    keyword.kind == TokKind::Ident
        && &text[keyword.start..keyword.end] == "new"
        && dot.kind == TokKind::Dot
}

fn preceded_by_dot(tokens: &[Token], start: usize) -> bool {
    let Ok(index) = tokens.binary_search_by_key(&start, |token| token.start) else {
        return false;
    };
    let mut i = index;
    let mut angle = 0i32;
    while i > 0 {
        i -= 1;
        match tokens[i].kind {
            TokKind::Gt => angle += 1,
            TokKind::Lt => {
                if angle > 0 {
                    angle -= 1;
                } else {
                    return false;
                }
            }
            TokKind::Dot if angle == 0 => return true,
            _ if angle > 0 => {}
            _ => return false,
        }
    }
    false
}

fn has_static_import(model: &SemanticModel, name: &str) -> bool {
    model
        .import_decls
        .iter()
        .any(|import| import.is_static && !import.is_wildcard && import.simple_name == name)
}

fn visible_type_param_at(
    model: &SemanticModel,
    tokens: &[Token],
    _text: &str,
    offset: usize,
    name: &str,
) -> bool {
    for ty in &model.types {
        if ty.name.starts_with('<') || ty.span_start > offset || offset > ty.span_end {
            continue;
        }
        if ty
            .type_params
            .iter()
            .any(|param| param.split_whitespace().next() == Some(name))
        {
            return true;
        }
        for member in &ty.members {
            if member.type_params.is_empty() {
                continue;
            }
            let Some((start, end)) = member_decl_range(member, tokens) else {
                continue;
            };
            if start <= offset
                && offset <= end
                && member
                    .type_params
                    .iter()
                    .any(|param| param.split_whitespace().next() == Some(name))
            {
                return true;
            }
        }
    }
    false
}

fn member_decl_range(
    member: &crate::model::MemberType,
    tokens: &[Token],
) -> Option<(usize, usize)> {
    if tokens.is_empty() {
        return None;
    }
    let idx = tokens.partition_point(|token| token.start < member.name_start);
    if idx >= tokens.len() {
        return None;
    }
    let mut start_idx = idx;
    while start_idx > 0 {
        match tokens[start_idx - 1].kind {
            TokKind::LBrace | TokKind::RBrace | TokKind::Semicolon => break,
            _ => start_idx -= 1,
        }
    }
    let start = tokens[start_idx].start;
    let mut depth = 0i32;
    let mut k = idx;
    while k < tokens.len() {
        match tokens[k].kind {
            TokKind::LParen => depth += 1,
            TokKind::RParen => depth -= 1,
            TokKind::LBrace if depth <= 0 => {
                let mut braces = 0i32;
                let mut j = k;
                while j < tokens.len() {
                    match tokens[j].kind {
                        TokKind::LBrace => braces += 1,
                        TokKind::RBrace => {
                            braces -= 1;
                            if braces == 0 {
                                return Some((start, tokens[j].end));
                            }
                        }
                        _ => {}
                    }
                    j += 1;
                }
                return Some((start, tokens[tokens.len() - 1].end));
            }
            TokKind::Semicolon if depth <= 0 => {
                return Some((start, tokens[k].end));
            }
            _ => {}
        }
        k += 1;
    }
    Some((start, tokens[tokens.len() - 1].end))
}

fn wildcard_import_provides_type(model: &SemanticModel, index: &BuiltinIndex, name: &str) -> bool {
    for import in &model.import_decls {
        if !import.is_wildcard {
            continue;
        }
        let Some(prefix) = import.path.strip_suffix(".*") else {
            continue;
        };
        if import.is_static {
            let owner_known = index.find_fqn(prefix).is_some()
                || semantic::resolve_fqn_type(prefix).is_some()
                || crate::foreign::has_type_fqn(prefix);
            if !owner_known {
                return true;
            }
            if crate::foreign::has_type_fqn(prefix) {
                return true;
            }
            if hierarchy_contains_owner(index, prefix, name, true) {
                return true;
            }
        } else {
            let candidate = format!("{prefix}.{name}");
            if index.find_fqn(&candidate).is_some()
                || semantic::has_type_fqn(&candidate)
                || crate::foreign::has_type_fqn(&candidate)
            {
                return true;
            }
            if !index.package_exists(prefix) && !semantic::package_exists(prefix) {
                // The wildcard package itself is not indexed; stay silent.
                return true;
            }
        }
    }
    false
}

fn static_wildcard_provides_member(
    model: &SemanticModel,
    index: &BuiltinIndex,
    name: &str,
) -> bool {
    for import in &model.import_decls {
        if !(import.is_wildcard && import.is_static) {
            continue;
        }
        let Some(owner) = import.path.strip_suffix(".*") else {
            continue;
        };
        let owner_known = index.find_fqn(owner).is_some()
            || semantic::resolve_fqn_type(owner).is_some()
            || crate::foreign::has_type_fqn(owner);
        if !owner_known || crate::foreign::has_type_fqn(owner) {
            return true;
        }
        if hierarchy_contains_owner(index, owner, name, false) {
            return true;
        }
    }
    false
}

fn simple_type_in_scope(
    model: &SemanticModel,
    index: &BuiltinIndex,
    tokens: &[Token],
    text: &str,
    offset: usize,
    name: &str,
) -> bool {
    if model.find_type(name).is_some()
        || visible_type_param_at(model, tokens, text, offset, name)
        || nested_type_visible(model, offset, name)
    {
        return true;
    }
    if model.import_decls.iter().any(|import| {
        !import.is_wildcard
            && import.simple_name == name
            && (!import.is_static || import.simple_name == name)
    }) {
        return true;
    }
    if index.find_fqn(&format!("java.lang.{name}")).is_some()
        || semantic::has_type_fqn(&format!("java.lang.{name}"))
    {
        return true;
    }
    let fqn = if model.package.is_empty() {
        name.to_owned()
    } else {
        format!("{}.{}", model.package, name)
    };
    if semantic::has_type_fqn(&fqn) || index.find_fqn(&fqn).is_some() {
        return true;
    }
    wildcard_import_provides_type(model, index, name)
}

#[derive(Clone)]
enum HierarchyWork {
    Current(usize),
    Workspace(std::sync::Arc<SemanticModel>, usize),
    External(String, std::sync::Arc<crate::builtins::BuiltinType>),
}

fn hierarchy_simple(name: &str) -> &str {
    let name = name.rsplit('.').next().unwrap_or(name);
    name.rsplit('$').next().unwrap_or(name)
}

fn hierarchy_base_name(display: &str) -> &str {
    let trimmed = display.trim();
    let head = trimmed.split('<').next().unwrap_or(trimmed).trim();
    let head = head.split_whitespace().last().unwrap_or(head);
    head.trim_end_matches("[]").trim_end_matches("...").trim()
}

fn hierarchy_local_type_index(
    context: &SemanticModel,
    name: &str,
    scope_offset: usize,
) -> Option<usize> {
    if let Some((outer, inner)) = name.rsplit_once('.') {
        let outer_index = hierarchy_local_type_index(context, outer, scope_offset)?;
        let outer_ty = context.types.get(outer_index)?;
        let mut best: Option<(usize, usize)> = None;
        for (type_index, ty) in context.types.iter().enumerate() {
            if ty.name.starts_with('<')
                || hierarchy_simple(&ty.name) != inner
                || !(ty.span_start >= outer_ty.span_start
                    && ty.span_end <= outer_ty.span_end
                    && (ty.span_start > outer_ty.span_start || ty.span_end < outer_ty.span_end))
            {
                continue;
            }
            let intermediate = context.types.iter().enumerate().any(|(index, mid)| {
                index != type_index
                    && index != outer_index
                    && !mid.name.starts_with('<')
                    && mid.span_start <= ty.span_start
                    && ty.span_end <= mid.span_end
                    && outer_ty.span_start <= mid.span_start
                    && mid.span_end <= outer_ty.span_end
                    && (mid.span_start > outer_ty.span_start || mid.span_end < outer_ty.span_end)
                    && (mid.span_start < ty.span_start || ty.span_end < mid.span_end)
            });
            if !intermediate {
                let span = ty.span_end.saturating_sub(ty.span_start);
                if best.is_none_or(|(_, best_span)| span < best_span) {
                    best = Some((type_index, span));
                }
            }
        }
        return best.map(|(index, _)| index);
    }
    let found = context.find_type_at(name, scope_offset)?;
    context
        .types
        .iter()
        .position(|candidate| std::ptr::eq(candidate, found))
}

fn hierarchy_external_name(
    index: &BuiltinIndex,
    package: &str,
    imports: &[ImportInfo],
    name: &str,
) -> Option<(String, std::sync::Arc<crate::builtins::BuiltinType>)> {
    if name.contains('.') {
        if let Some(found) = index.find_fqn(name) {
            return Some((name.to_owned(), found));
        }
        let java_lang = format!("java.lang.{name}");
        if let Some(found) = index.find_fqn(&java_lang) {
            return Some((java_lang, found));
        }
        if let Some((first, rest)) = name.split_once('.') {
            for import in imports {
                if !import.is_wildcard && !import.is_static && import.simple_name == first {
                    let candidate = format!("{}.{}", import.path, rest);
                    if let Some(found) = index.find_fqn(&candidate) {
                        return Some((candidate, found));
                    }
                }
            }
            if !package.is_empty() {
                let candidate = format!("{package}.{name}");
                if let Some(found) = index.find_fqn(&candidate) {
                    return Some((candidate, found));
                }
            }
        }
        return None;
    }
    let java_lang = format!("java.lang.{name}");
    if let Some(found) = index.find_fqn(&java_lang) {
        return Some((java_lang, found));
    }
    if !package.is_empty() {
        let candidate = format!("{package}.{name}");
        if let Some(found) = index.find_fqn(&candidate) {
            return Some((candidate, found));
        }
    }
    for import in imports {
        if !import.is_wildcard
            && !import.is_static
            && import.simple_name == name
            && let Some(found) = index.find_fqn(&import.path)
        {
            return Some((import.path.clone(), found));
        }
    }
    for import in imports {
        if import.is_wildcard
            && !import.is_static
            && let Some(prefix) = import.path.strip_suffix(".*")
        {
            let candidate = format!("{prefix}.{name}");
            if let Some(found) = index.find_fqn(&candidate) {
                return Some((candidate, found));
            }
        }
    }
    None
}

fn hierarchy_resolve_super(
    index: &BuiltinIndex,
    context: &SemanticModel,
    owner: Option<&std::sync::Arc<SemanticModel>>,
    name: &str,
    scope_offset: usize,
) -> Option<HierarchyWork> {
    if let Some(type_index) = hierarchy_local_type_index(context, name, scope_offset) {
        return Some(match owner {
            Some(arc) => HierarchyWork::Workspace(arc.clone(), type_index),
            None => HierarchyWork::Current(type_index),
        });
    }
    if let Some((_, workspace, type_index, _)) =
        semantic::resolve_type_in_scope(&context.package, &context.import_decls, name)
    {
        return Some(HierarchyWork::Workspace(workspace, type_index));
    }
    if crate::foreign::resolve_type_in_scope(&context.package, &context.import_decls, name)
        .is_some()
    {
        return None;
    }
    hierarchy_external_name(index, &context.package, &context.import_decls, name)
        .map(|(fqn, ty)| HierarchyWork::External(fqn, ty))
}

fn hierarchy_external_nested_exists(index: &BuiltinIndex, owner_fqn: &str, name: &str) -> bool {
    index.find_fqn(&format!("{owner_fqn}.{name}")).is_some()
        || index.find_fqn(&format!("{owner_fqn}${name}")).is_some()
}

fn hierarchy_external_super(
    index: &BuiltinIndex,
    owner_fqn: &str,
    ty: &crate::builtins::BuiltinType,
    name: &str,
) -> Option<HierarchyWork> {
    let mut candidates = Vec::new();
    if name.contains('.') {
        candidates.push(name.to_owned());
    } else {
        if !ty.package.is_empty() {
            candidates.push(format!("{}.{}", ty.package, name));
        }
        candidates.push(format!("java.lang.{name}"));
        if let Some((prefix, _)) = owner_fqn.rsplit_once('$') {
            candidates.push(format!("{prefix}.{name}"));
        }
        candidates.push(name.to_owned());
    }
    for candidate in candidates {
        if let Some(found) = index.find_fqn(&candidate) {
            return Some(HierarchyWork::External(candidate, found));
        }
    }
    None
}

fn hierarchy_external_supertypes(ty: &crate::builtins::BuiltinType) -> Vec<String> {
    let mut supertypes = ty.supertypes_qualified.clone();
    if supertypes.is_empty() {
        supertypes = ty.supertypes.clone();
    }
    if supertypes.is_empty() && ty.name != "Object" {
        supertypes.push("java.lang.Object".to_owned());
    }
    supertypes
}

/// Looks a member (or nested type) up along the full ancestor chain of a type
/// named by FQN. Returns true when found or when the chain is not fully known.
fn hierarchy_contains_owner(
    index: &BuiltinIndex,
    owner_fqn: &str,
    name: &str,
    want_type: bool,
) -> bool {
    let seed = if let Some((_, model, type_index)) = semantic::resolve_fqn_type(owner_fqn) {
        HierarchyWork::Workspace(model, type_index)
    } else if let Some(ty) = index.find_fqn(owner_fqn) {
        HierarchyWork::External(owner_fqn.to_owned(), ty)
    } else {
        return true;
    };
    let mut queue = vec![seed];
    let mut visited_models: HashSet<(usize, usize, usize)> = HashSet::new();
    let mut visited_external: HashSet<String> = HashSet::new();
    let mut found = false;
    let mut unknown = false;
    while let Some(work) = queue.pop() {
        match work {
            HierarchyWork::Current(_) => {}
            HierarchyWork::Workspace(model, type_index) => {
                let ty = &model.types[type_index];
                let key = (
                    std::sync::Arc::as_ptr(&model) as usize,
                    ty.span_start,
                    ty.span_end,
                );
                if !visited_models.insert(key) {
                    continue;
                }
                if want_type {
                    if model.types.iter().any(|other| {
                        !other.name.starts_with('<')
                            && hierarchy_simple(&other.name) == name
                            && other.span_start >= ty.span_start
                            && other.span_end <= ty.span_end
                            && (other.span_start > ty.span_start || other.span_end < ty.span_end)
                    }) {
                        found = true;
                        break;
                    }
                } else if ty.members.iter().any(|member| member.name == name) {
                    found = true;
                    break;
                }
                let mut supertypes = ty.supertypes_full.clone();
                for supertype in &ty.supertypes {
                    if !supertypes.iter().any(|existing| existing == supertype) {
                        supertypes.push(supertype.clone());
                    }
                }
                for supertype in supertypes {
                    let base = hierarchy_base_name(&supertype);
                    if base.is_empty() || base == name {
                        continue;
                    }
                    match hierarchy_resolve_super(index, &model, Some(&model), base, ty.span_start)
                    {
                        Some(next) => queue.push(next),
                        None => unknown = true,
                    }
                }
            }
            HierarchyWork::External(fqn, ty) => {
                if !visited_external.insert(fqn.clone()) {
                    continue;
                }
                if want_type {
                    if hierarchy_external_nested_exists(index, &fqn, name) {
                        found = true;
                        break;
                    }
                } else if index
                    .all_members_of_loaded(&ty)
                    .iter()
                    .any(|member| member.name == name)
                {
                    found = true;
                    break;
                }
                for supertype in hierarchy_external_supertypes(&ty) {
                    let base = hierarchy_base_name(&supertype);
                    if base.is_empty() || base == name {
                        continue;
                    }
                    match hierarchy_external_super(index, &fqn, &ty, base) {
                        Some(next) => queue.push(next),
                        None => unknown = true,
                    }
                }
            }
        }
    }
    found || unknown
}

fn member_resolution(
    model: &SemanticModel,
    index: &BuiltinIndex,
    offset: usize,
    name: &str,
) -> bool {
    let mut queue: Vec<HierarchyWork> = Vec::new();
    for (type_index, ty) in model.types.iter().enumerate() {
        if ty.span_start <= offset && offset <= ty.span_end && !ty.name.starts_with('<') {
            queue.push(HierarchyWork::Current(type_index));
        }
    }
    if queue.is_empty() || is_object_member(name) {
        return true;
    }
    let mut visited: HashSet<(usize, usize, usize)> = HashSet::new();
    let mut visited_external: HashSet<String> = HashSet::new();
    let mut found = false;
    let mut unknown = false;
    while let Some(work) = queue.pop() {
        let (context, type_index, owner): (
            &SemanticModel,
            usize,
            Option<std::sync::Arc<SemanticModel>>,
        ) = match &work {
            HierarchyWork::Current(type_index) => (model, *type_index, None),
            HierarchyWork::Workspace(arc, type_index) => {
                (arc.as_ref(), *type_index, Some(arc.clone()))
            }
            HierarchyWork::External(fqn, ty) => {
                if !visited_external.insert(fqn.clone()) {
                    continue;
                }
                if index
                    .all_members_of_loaded(ty)
                    .iter()
                    .any(|member| member.name == name)
                {
                    found = true;
                    break;
                }
                if hierarchy_external_nested_exists(index, fqn, name) {
                    found = true;
                    break;
                }
                for supertype in hierarchy_external_supertypes(ty) {
                    let base = hierarchy_base_name(&supertype);
                    if base.is_empty() {
                        continue;
                    }
                    match hierarchy_external_super(index, fqn, ty, base) {
                        Some(next) => queue.push(next),
                        None => unknown = true,
                    }
                }
                continue;
            }
        };
        let ty = &context.types[type_index];
        let key = (
            context as *const SemanticModel as usize,
            ty.span_start,
            ty.span_end,
        );
        if !visited.insert(key) {
            continue;
        }
        if ty
            .supertypes_full
            .iter()
            .any(|supertype| supertype.contains('.'))
            || ty
                .supertypes
                .iter()
                .any(|supertype| supertype.contains('.'))
        {
            unknown = true;
            continue;
        }
        if ty.members.iter().any(|member| member.name == name) {
            found = true;
            break;
        }
        if matches!(ty.kind, crate::java::SymbolKind::Enum) && matches!(name, "values" | "valueOf")
        {
            found = true;
            break;
        }
        if context.types.iter().any(|other| {
            !other.name.starts_with('<')
                && hierarchy_simple(&other.name) == name
                && other.span_start >= ty.span_start
                && other.span_end <= ty.span_end
                && (other.span_start > ty.span_start || other.span_end < ty.span_end)
        }) {
            found = true;
            break;
        }
        let mut supertypes: Vec<String> = ty.supertypes_full.clone();
        for supertype in &ty.supertypes {
            if !supertypes.iter().any(|existing| existing == supertype) {
                supertypes.push(supertype.clone());
            }
        }
        let has_object = supertypes
            .iter()
            .any(|supertype| hierarchy_base_name(supertype) == "java.lang.Object");
        for supertype in supertypes {
            let base = hierarchy_base_name(&supertype);
            if base.is_empty() {
                continue;
            }
            match hierarchy_resolve_super(index, context, owner.as_ref(), base, ty.span_start) {
                Some(next) => queue.push(next),
                None => unknown = true,
            }
        }
        if !has_object
            && let Some(next) = hierarchy_resolve_super(
                index,
                context,
                owner.as_ref(),
                "java.lang.Object",
                ty.span_start,
            )
        {
            queue.push(next);
        }
    }
    found || unknown
}

fn is_object_member(name: &str) -> bool {
    matches!(
        name,
        "equals"
            | "hashCode"
            | "toString"
            | "getClass"
            | "notify"
            | "notifyAll"
            | "wait"
            | "clone"
            | "finalize"
    )
}

fn import_exists(index: &BuiltinIndex, import: &ImportInfo) -> bool {
    if import.is_static {
        let Some((owner, member)) = import.path.rsplit_once('.') else {
            return false;
        };
        // A source-only Kotlin/Groovy/Scala type is opaque: its static
        // members are unknown, so a static import from it cannot be proven
        // wrong. A compiled class of the same name takes precedence and is
        // checked below.
        if crate::foreign::has_type_fqn(owner) && index.find_fqn(owner).is_none() {
            return true;
        }
        let mut members: Option<Vec<crate::model::MemberType>> = None;
        if let Some(ty) = index.find_fqn(owner) {
            members = Some(index.all_members_of_loaded(&ty));
        }
        // An embedded stub of `java.util.Collections` lists only a few methods;
        // the real class of the JDK on the classpath has the rest.
        if let Some(ty) = index.find_external_fqn(owner) {
            let list = members.get_or_insert_with(Vec::new);
            for candidate in index.all_members_of_loaded(&ty) {
                if !list.iter().any(|known| known.name == candidate.name) {
                    list.push(candidate);
                }
            }
        }
        // Closed workspace models retain package-private members that the
        // class-file reader omits; always consult them for static imports.
        if let Some(workspace_members) = semantic::all_members_for_fqn(owner) {
            let list = members.get_or_insert_with(Vec::new);
            for candidate in workspace_members {
                if !list.iter().any(|known| known.name == candidate.name) {
                    list.push(candidate);
                }
            }
        }
        let Some(members) = members else {
            if type_exists(index, owner) {
                // Nested owner type resolved via a prefix; member metadata may not
                // be available, so stay conservative.
                return true;
            }
            return false;
        };
        if members.iter().any(|candidate| candidate.name == member) {
            return true;
        }
        // Nested types imported statically are not represented as members.
        return member
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_uppercase());
    }
    type_exists(index, &import.path)
}

/// A simple type name can be a member type inherited from a superclass or
/// superinterface (`Entry` inside a class implementing `Map`, for one). Walk
/// the actual ancestor chain and look for that member type; only an ancestor
/// whose nested types cannot be inspected keeps the answer conservative.
fn nested_type_visible(model: &SemanticModel, offset: usize, searched: &str) -> bool {
    let mut queue: Vec<HierarchyWork> = Vec::new();
    for (type_index, ty) in model.types.iter().enumerate() {
        if ty.span_start <= offset && offset <= ty.span_end && !ty.name.starts_with('<') {
            queue.push(HierarchyWork::Current(type_index));
        }
    }
    let mut visited: HashSet<(usize, usize, usize)> = HashSet::new();
    let mut visited_external: HashSet<String> = HashSet::new();
    let mut found = false;
    let mut unknown = false;
    while let Some(work) = queue.pop() {
        let (context, type_index, owner): (
            &SemanticModel,
            usize,
            Option<std::sync::Arc<SemanticModel>>,
        ) = match &work {
            HierarchyWork::Current(type_index) => (model, *type_index, None),
            HierarchyWork::Workspace(arc, type_index) => {
                (arc.as_ref(), *type_index, Some(arc.clone()))
            }
            HierarchyWork::External(fqn, ty) => {
                if !visited_external.insert(fqn.clone()) {
                    continue;
                }
                if hierarchy_external_nested_exists(builtins(), fqn, searched) {
                    found = true;
                    break;
                }
                for supertype in hierarchy_external_supertypes(ty) {
                    let base = hierarchy_base_name(&supertype);
                    if base.is_empty() || base == searched {
                        continue;
                    }
                    match hierarchy_external_super(builtins(), fqn, ty, base) {
                        Some(next) => queue.push(next),
                        None => unknown = true,
                    }
                }
                continue;
            }
        };
        let ty = &context.types[type_index];
        let key = (
            context as *const SemanticModel as usize,
            ty.span_start,
            ty.span_end,
        );
        if !visited.insert(key) {
            continue;
        }
        if context.types.iter().any(|other| {
            !other.name.starts_with('<')
                && hierarchy_simple(&other.name) == searched
                && other.span_start >= ty.span_start
                && other.span_end <= ty.span_end
                && (other.span_start > ty.span_start || other.span_end < ty.span_end)
        }) {
            found = true;
            break;
        }
        let mut supertypes: Vec<String> = ty.supertypes_full.clone();
        for supertype in &ty.supertypes {
            if !supertypes.iter().any(|existing| existing == supertype) {
                supertypes.push(supertype.clone());
            }
        }
        for supertype in supertypes {
            let base = hierarchy_base_name(&supertype);
            if base.is_empty() || base == searched {
                continue;
            }
            match hierarchy_resolve_super(builtins(), context, owner.as_ref(), base, ty.span_start)
            {
                Some(next) => queue.push(next),
                None => unknown = true,
            }
        }
    }
    found || unknown
}

fn followed_by_method_reference(tokens: &[Token], start: usize) -> bool {
    let Ok(index) = tokens.binary_search_by_key(&start, |token| token.start) else {
        return false;
    };
    tokens
        .get(index + 1)
        .is_some_and(|token| token.kind == TokKind::Colon)
        && tokens
            .get(index + 2)
            .is_some_and(|token| token.kind == TokKind::Colon)
}

fn type_exists(index: &BuiltinIndex, path: &str) -> bool {
    if index.find_fqn(path).is_some()
        || semantic::has_type_fqn(path)
        || crate::foreign::has_type_fqn(path)
    {
        return true;
    }
    nested_type_exists(index, path)
}

fn nested_type_exists(index: &BuiltinIndex, path: &str) -> bool {
    let parts: Vec<&str> = path.split('.').collect();
    if parts.len() < 2 {
        return false;
    }
    for split in (1..parts.len()).rev() {
        let trailing = &parts[split..];
        if !trailing.iter().all(|segment| {
            segment
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_uppercase() || ch == '_')
        }) {
            continue;
        }
        let prefix = parts[..split].join(".");
        if index.find_fqn(&prefix).is_some() || semantic::has_type_fqn(&prefix) {
            return true;
        }
    }
    false
}
