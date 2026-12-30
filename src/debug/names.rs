//! Java name resolution (JLS 6.5) for debugger expressions: package, types,
//! nested and inherited nested types, fields are distinguished by the caller;
//! this module resolves type names including qualified chains and static imports.

use super::evaluate::EvalContext;
use super::session::Session;

pub(crate) fn resolve_type_id(
    session: &mut Session,
    ctx: &EvalContext,
    frame_class_id: u64,
    frame_class_name: &str,
    name: &str,
) -> Option<u64> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let cache_key = (frame_class_id, name.to_owned());
    if let Some(cached) = session.name_resolution_cache.get(&cache_key) {
        return *cached;
    }
    let frame_internal = if frame_class_name.contains('/') {
        frame_class_name.to_owned()
    } else {
        frame_class_name.replace('.', "/")
    };
    let resolved = if name.contains('.') || name.contains('$') {
        resolve_qualified(session, ctx, &frame_internal, frame_class_id, name)
    } else {
        resolve_simple(session, ctx, &frame_internal, frame_class_id, name)
    };
    if session.name_resolution_cache.len() >= 4096 {
        session.name_resolution_cache.clear();
    }
    session.name_resolution_cache.insert(cache_key, resolved);
    resolved
}

pub(crate) fn resolve_type_name_text(
    session: &mut Session,
    ctx: &EvalContext,
    frame_class_id: u64,
    frame_class_name: &str,
    name: &str,
) -> Option<String> {
    let id = resolve_type_id(session, ctx, frame_class_id, frame_class_name, name)?;
    session.class_signature(id)
}

fn resolve_simple(
    session: &mut Session,
    ctx: &EvalContext,
    frame_internal: &str,
    frame_class_id: u64,
    name: &str,
) -> Option<u64> {
    // 1. Nested types in the current class and lexically enclosing classes,
    // including inherited nested types.
    let mut current = frame_internal.to_owned();
    let mut owner_id = Some(frame_class_id);
    for _ in 0..8 {
        if let Some(id) = owner_id
            && let Some(found) = find_member_type(session, id, name)
        {
            return Some(found);
        }
        let Some((outer, _)) = current.rsplit_once('$') else {
            break;
        };
        current = outer.to_owned();
        let binary = binary_name_of_internal(&current);
        owner_id = session.resolve_class(&binary);
    }
    // Also a direct nested type of an enclosing class that has not been loaded.
    let mut candidate = frame_internal.to_owned();
    for _ in 0..8 {
        let binary = format!("{}${}", binary_name_of_internal(&candidate), name);
        if let Some(id) = session.resolve_class(&binary) {
            return Some(id);
        }
        let Some((outer, _)) = candidate.rsplit_once('$') else {
            break;
        };
        candidate = outer.to_owned();
    }

    // 2. Single-type-import declarations (including nested type imports).
    if let Some(imported) = ctx.single_imports.get(name)
        && let Some(id) =
            resolve_qualified_path(session, ctx, frame_internal, frame_class_id, imported)
    {
        return Some(id);
    }

    // 3. Static single-type-import declarations.
    for (owner_path, member) in &ctx.static_single {
        if member == name
            && let Some(owner) =
                resolve_qualified_path(session, ctx, frame_internal, frame_class_id, owner_path)
            && let Some(found) = find_member_type(session, owner, name)
        {
            return Some(found);
        }
    }

    // 4. Same package.
    let same_package = if ctx.package.is_empty() {
        name.to_owned()
    } else {
        format!("{}.{}", ctx.package, name)
    };
    if let Some(id) = session.resolve_class(&same_package) {
        return Some(id);
    }

    // 5. Other single imports via qualified path (handled above) and on-demand
    // imports: type-import-on-demand and static-import-on-demand of member types.
    for package in &ctx.wildcard_imports {
        if let Some(id) = session.resolve_class(&format!("{package}.{name}")) {
            return Some(id);
        }
    }
    for owner_path in &ctx.static_wildcards {
        if let Some(owner) =
            resolve_qualified_path(session, ctx, frame_internal, frame_class_id, owner_path)
            && let Some(found) = find_member_type(session, owner, name)
        {
            return Some(found);
        }
    }

    // 6. java.lang.
    session.resolve_class(&format!("java.lang.{name}"))
}

fn resolve_qualified(
    session: &mut Session,
    ctx: &EvalContext,
    frame_internal: &str,
    frame_class_id: u64,
    name: &str,
) -> Option<u64> {
    // JLS 6.5.2: if the first identifier is a type in scope, reclassify it and
    // resolve the rest as member types.
    let segments: Vec<&str> = name.split('.').collect();
    if segments.is_empty() {
        return None;
    }
    if let Some(mut owner) =
        resolve_simple(session, ctx, frame_internal, frame_class_id, segments[0])
    {
        let mut ok = true;
        for segment in &segments[1..] {
            if let Some(next) = find_member_type(session, owner, segment) {
                owner = next;
            } else {
                ok = false;
                break;
            }
        }
        if ok {
            return Some(owner);
        }
    }
    // Fully qualified name: try package/type/nested-type splits.
    for split in (0..=segments.len()).rev() {
        let candidate = if split == 0 {
            segments.join("$")
        } else if split == segments.len() {
            segments.join(".")
        } else {
            format!(
                "{}.{}",
                segments[..split].join("."),
                segments[split..].join("$")
            )
        };
        if let Some(id) = session.resolve_class(&candidate) {
            return Some(id);
        }
    }
    None
}

/// Resolves a dotted name from an import or a qualified path.
fn resolve_qualified_path(
    session: &mut Session,
    ctx: &EvalContext,
    frame_internal: &str,
    frame_class_id: u64,
    name: &str,
) -> Option<u64> {
    let segments: Vec<&str> = name.split('.').filter(|part| !part.is_empty()).collect();
    if segments.is_empty() {
        return None;
    }
    if let Some(mut owner) =
        resolve_simple(session, ctx, frame_internal, frame_class_id, segments[0])
    {
        let mut ok = true;
        for segment in &segments[1..] {
            if let Some(next) = find_member_type(session, owner, segment) {
                owner = next;
            } else {
                ok = false;
                break;
            }
        }
        if ok {
            return Some(owner);
        }
    }
    for split in (0..=segments.len()).rev() {
        let candidate = if split == 0 {
            segments.join("$")
        } else if split == segments.len() {
            segments.join(".")
        } else {
            format!(
                "{}.{}",
                segments[..split].join("."),
                segments[split..].join("$")
            )
        };
        if let Some(id) = session.resolve_class(&candidate) {
            return Some(id);
        }
    }
    None
}

fn find_member_type(session: &mut Session, owner_id: u64, simple: &str) -> Option<u64> {
    for id in session.type_hierarchy(owner_id) {
        let Some(signature) = session.class_signature(id) else {
            continue;
        };
        let internal = signature
            .strip_prefix('L')
            .and_then(|s| s.strip_suffix(';'))
            .unwrap_or(&signature);
        let binary = format!("{}${}", binary_name_of_internal(internal), simple);
        if let Some(found) = session.resolve_class(&binary) {
            return Some(found);
        }
    }
    None
}

pub(crate) fn binary_name_of_internal(internal: &str) -> String {
    internal
        .strip_prefix('L')
        .and_then(|s| s.strip_suffix(';'))
        .unwrap_or(internal)
        .replace('/', ".")
}
