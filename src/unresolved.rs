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
    // Any wildcard import can supply a type from a package we do not index
    // completely; skip unresolved-type diagnostics to avoid false positives.
    if model.import_decls.iter().any(|import| import.is_wildcard) {
        return issues;
    }
    let mut type_params: HashSet<&str> = HashSet::new();
    for ty in &model.types {
        for param in &ty.type_params {
            type_params.insert(param.as_str());
        }
        for member in &ty.members {
            for param in &member.type_params {
                type_params.insert(param.as_str());
            }
        }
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
        // Qualified paths are conservatively skipped: a leading segment can
        // name either a package or an enclosing type.
        if site.full_path.contains('.') {
            continue;
        }
        let name = site.name.as_str();
        if name.is_empty()
            || matches!(name, "var" | "void")
            || (model.has_lombok && name == "val")
            || type_params.contains(name)
            || local_types.contains(name)
            || followed_by_method_reference(tokens, site.start)
        {
            continue;
        }
        let explicit_import = model
            .import_decls
            .iter()
            .find(|import| !import.is_wildcard && !import.is_static && import.simple_name == name);
        if explicit_import.is_some() {
            // Resolved imports cover the name; unresolved imports already have
            // their own diagnostic on the import statement.
            continue;
        }
        let static_import = model
            .import_decls
            .iter()
            .any(|import| !import.is_wildcard && import.is_static && import.simple_name == name);
        if static_import {
            continue;
        }
        // A misparsed cast or a local name is not a type reference.
        if model.resolve_local(name, site.start).is_some() {
            continue;
        }
        if index.find_fqn(&format!("java.lang.{name}")).is_some()
            || semantic::has_type_fqn(&format!("java.lang.{name}"))
        {
            continue;
        }
        let fqn = if model.package.is_empty() {
            name.to_owned()
        } else {
            format!("{}.{}", model.package, name)
        };
        if semantic::has_type_fqn(&fqn) || index.find_fqn(&fqn).is_some() {
            continue;
        }
        if may_inherit_nested_types(model, site.start) || semantic::nested_type_exists(name) {
            continue;
        }
        if crate::project::type_may_be_generated(
            &model.package,
            name,
            crate::project::text_has_generator_annotation(text),
        ) {
            continue;
        }
        issues.push(UnresolvedIssue {
            start: site.start,
            end: site.end,
            message: format!("cannot find symbol: class {name}"),
            code: "unresolved-type",
            name: name.to_owned(),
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
            || member_resolution(model, call.name_start, &call.name)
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
            if ident_followed_by_dot(tokens, site.start) {
                continue;
            }
            if model.resolve_local(&site.name, site.start).is_some()
                || model.find_type(&site.name).is_some()
                || has_static_import(model, &site.name)
                || member_resolution(model, site.start, &site.name)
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

/// Returns true when `name` resolves to a member of an enclosing closed-world
/// type, or when any enclosing type is open-world (so absence is unknown).
fn member_resolution(model: &SemanticModel, offset: usize, name: &str) -> bool {
    let mut any_type = false;
    for ty in model
        .types
        .iter()
        .filter(|ty| ty.span_start <= offset && offset <= ty.span_end)
    {
        any_type = true;
        if ty
            .supertypes_full
            .iter()
            .any(|supertype| supertype.contains('.'))
            || ty
                .supertypes
                .iter()
                .any(|supertype| supertype.contains('.'))
        {
            return true;
        }
        match model.closed_world_has_member_at(&ty.name, offset, name) {
            Some(true) => return true,
            Some(false) => {}
            None => return true,
        }
    }
    !any_type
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
/// superinterface (`Entry` inside a class implementing `Map`, for one). When a
/// hierarchy reaches a type whose nested types are not indexed, stay silent.
fn may_inherit_nested_types(model: &SemanticModel, offset: usize) -> bool {
    let index = builtins();
    let mut stack: Vec<String> = Vec::new();
    for ty in &model.types {
        if ty.span_start <= offset && offset <= ty.span_end && !ty.name.starts_with('<') {
            if ty
                .supertypes_full
                .iter()
                .any(|full| crate::model::qualified_nested_supertype(full))
            {
                return true;
            }
            stack.extend(ty.supertypes.clone());
        }
    }
    let mut seen = HashSet::new();
    while let Some(name) = stack.pop() {
        if !seen.insert(name.clone()) {
            continue;
        }
        if let Some(local) = model.find_type(&name) {
            if local
                .supertypes_full
                .iter()
                .any(|full| crate::model::qualified_nested_supertype(full))
            {
                return true;
            }
            stack.extend(local.supertypes.clone());
            continue;
        }
        if let Some((simple, full)) = semantic::supertypes_for_model(model, &name) {
            if full
                .iter()
                .any(|supertype| crate::model::qualified_nested_supertype(supertype))
            {
                return true;
            }
            stack.extend(simple);
            continue;
        }
        if crate::foreign::resolve_type_in_scope(&model.package, &model.import_decls, &name)
            .is_some()
            || crate::foreign::has_type_fqn(&name)
        {
            // A foreign source type is opaque; nested types may be inherited.
            return true;
        }
        if index.find_type(&name).is_some() {
            return true;
        }
    }
    false
}

/// `name::method`: the identifier before `::` is an expression, not a type.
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
