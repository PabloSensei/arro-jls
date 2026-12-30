//! Project-wide semantic index for closed workspace files.
//!
//! Full AST models are parsed lazily when the workspace is scanned, stripped of
//! transient data and shared as `Arc<SemanticModel>`. The registry resolves
//! types across files using each file's package/imports and provides generic
//! member lookup with inheritance and builtin/external supertypes.
#![allow(unused_variables, clippy::needless_borrow, clippy::collapsible_if)]

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

use crate::builtins::builtins;
use crate::model::{ImportInfo, MemberType, SemanticModel, split_type_display, substitute_type};

#[derive(Default, Clone)]
struct Registry {
    files: HashMap<String, Arc<SemanticModel>>,
    by_fqn: HashMap<String, (Arc<SemanticModel>, usize)>,
    model_keys: HashMap<usize, String>,
    canonical: HashMap<(usize, usize), String>,
    nested_names: HashMap<String, usize>,
}

fn is_nested_type(model: &SemanticModel, index: usize) -> bool {
    let Some(ty) = model.types.get(index) else {
        return false;
    };
    model.types.iter().enumerate().any(|(other, outer)| {
        other != index
            && outer.span_start <= ty.span_start
            && ty.span_end <= outer.span_end
            && (outer.span_start < ty.span_start || ty.span_end < outer.span_end)
    })
}

fn simple_type_name(name: &str) -> &str {
    name.split_once('#').map(|(base, _)| base).unwrap_or(name)
}

fn registry() -> &'static RwLock<Arc<Registry>> {
    static REGISTRY: OnceLock<RwLock<Arc<Registry>>> = OnceLock::new();
    REGISTRY.get_or_init(|| RwLock::new(Arc::new(Registry::default())))
}

type FqnResolution = Option<(String, Arc<SemanticModel>, usize)>;
type FqnMap = HashMap<String, FqnResolution>;

thread_local! {
    /// A copy-on-write registry view used by the background worker for one
    /// file. Writers clone the registry under the write lock instead of waiting
    /// for a whole background analysis to finish.
    static REGISTRY_SNAPSHOT: std::cell::RefCell<Option<Arc<Registry>>> =
        const { std::cell::RefCell::new(None) };
    static SNAPSHOT_FQN_CACHE: std::cell::RefCell<FqnMap> =
        std::cell::RefCell::new(HashMap::new());
}

/// Captures a consistent registry view for the duration of one background
/// file analysis without holding any lock while the file is analysed.
pub(crate) struct AnalysisSnapshot;

pub(crate) fn analysis_snapshot() -> AnalysisSnapshot {
    let snapshot = match registry().read() {
        Ok(guard) => Arc::clone(&guard),
        Err(poison) => Arc::clone(&poison.into_inner()),
    };
    REGISTRY_SNAPSHOT.with(|cell| *cell.borrow_mut() = Some(snapshot));
    SNAPSHOT_FQN_CACHE.with(|cache| cache.borrow_mut().clear());
    AnalysisSnapshot
}

impl Drop for AnalysisSnapshot {
    fn drop(&mut self) {
        REGISTRY_SNAPSHOT.with(|cell| *cell.borrow_mut() = None);
        SNAPSHOT_FQN_CACHE.with(|cache| cache.borrow_mut().clear());
    }
}

fn with_registry<R>(f: impl FnOnce(&Registry) -> Option<R>) -> Option<R> {
    REGISTRY_SNAPSHOT.with(|cell| {
        if let Some(snapshot) = cell.borrow().as_ref() {
            return f(snapshot);
        }
        let guard = registry()
            .read()
            .unwrap_or_else(|poison| poison.into_inner());
        f(&guard)
    })
}

fn update_registry<R>(f: impl FnOnce(&mut Registry) -> R) -> R {
    let mut guard = registry()
        .write()
        .unwrap_or_else(|poison| poison.into_inner());
    f(Arc::make_mut(&mut guard))
}

fn registry_generation() -> &'static AtomicU64 {
    static GENERATION: AtomicU64 = AtomicU64::new(0);
    &GENERATION
}

type FqnCache = RwLock<(u64, FqnMap)>;

fn fqn_cache() -> &'static FqnCache {
    static CACHE: OnceLock<FqnCache> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new((0, HashMap::new())))
}

fn invalidate_resolution_cache() {
    registry_generation().fetch_add(1, Ordering::AcqRel);
}

fn type_fqn(package: &str, name: &str) -> String {
    if package.is_empty() {
        name.to_owned()
    } else {
        format!("{package}.{name}")
    }
}

/// Build outputs (`target`, `build`, `out`, ...) may contain a second copy of
/// sources that are also present in a generated/normal source root. Regular
/// source roots come first; among generated copies the build output copy is
/// preferred, matching the javac oracle for duplicate generated sources.
fn source_priority(key: &str) -> u8 {
    let normalized = key.replace('\\', "/").to_ascii_lowercase();
    let path = normalized.strip_prefix("file:///").unwrap_or(&normalized);
    let in_build = path.split('/').any(|segment| {
        matches!(
            segment,
            "target" | "build" | "out" | "dist" | "bin" | "classes"
        )
    });
    let generated = path.split('/').any(|segment| {
        segment == "generated"
            || segment.starts_with("generated-")
            || segment.starts_with("generated_")
    });
    if !in_build && !generated {
        0
    } else if in_build {
        1
    } else {
        2
    }
}

fn remove_index_entries(registry: &mut Registry, old: &Arc<SemanticModel>) {
    let old_ptr = Arc::as_ptr(old) as usize;
    for (index, ty) in old.types.iter().enumerate() {
        registry.canonical.remove(&(old_ptr, index));
        if ty.name.starts_with('<') {
            continue;
        }
        if is_nested_type(old, index) {
            let name = simple_type_name(&ty.name).to_owned();
            if let Some(count) = registry.nested_names.get_mut(&name) {
                if *count <= 1 {
                    registry.nested_names.remove(&name);
                } else {
                    *count -= 1;
                }
            }
            continue;
        }
        let fqn = type_fqn(&old.package, &ty.name);
        if registry
            .by_fqn
            .get(&fqn)
            .is_some_and(|(model, _)| Arc::ptr_eq(model, old))
        {
            registry.by_fqn.remove(&fqn);
            let mut fallback: Option<(u8, Arc<SemanticModel>, usize)> = None;
            for (other_key, other_model) in &registry.files {
                if Arc::ptr_eq(other_model, old) {
                    continue;
                }
                for (other_index, other_ty) in other_model.types.iter().enumerate() {
                    if other_ty.name.starts_with('<') || is_nested_type(other_model, other_index) {
                        continue;
                    }
                    if type_fqn(&other_model.package, &other_ty.name) == fqn {
                        let priority = source_priority(other_key);
                        if fallback.as_ref().is_none_or(|(best, ..)| priority < *best) {
                            fallback = Some((priority, other_model.clone(), other_index));
                        }
                    }
                }
            }
            if let Some((_, other_model, other_index)) = fallback {
                registry.by_fqn.insert(fqn, (other_model, other_index));
            }
        }
    }
    registry.model_keys.remove(&old_ptr);
}

fn insert_file(registry: &mut Registry, key: String, model: Arc<SemanticModel>) {
    crate::typeenv::invalidate_workspace_classes(&key);
    if let Some(old) = registry.files.remove(&key) {
        remove_index_entries(registry, &old);
    }
    let model_ptr = Arc::as_ptr(&model) as usize;
    for (index, ty) in model.types.iter().enumerate() {
        if ty.name.starts_with('<') {
            continue;
        }
        registry
            .canonical
            .insert((model_ptr, index), canonical_type_key(&model, index));
        // Nested types are resolved through their outer type; registering them
        // as package-level names would collide with unrelated classes that
        // share a simple name (a nested `Builder`, for example).
        if is_nested_type(&model, index) {
            *registry
                .nested_names
                .entry(simple_type_name(&ty.name).to_owned())
                .or_insert(0) += 1;
            continue;
        }
        let fqn = type_fqn(&model.package, &ty.name);
        let replace = match registry.by_fqn.get(&fqn) {
            Some((existing, _)) => {
                let existing_ptr = Arc::as_ptr(existing) as usize;
                let existing_key = registry
                    .model_keys
                    .get(&existing_ptr)
                    .map(String::as_str)
                    .unwrap_or("");
                source_priority(&key) <= source_priority(existing_key)
            }
            None => true,
        };
        if replace {
            registry.by_fqn.insert(fqn, (model.clone(), index));
        }
    }
    registry.model_keys.insert(model_ptr, key.clone());
    registry.files.insert(key, model);
    invalidate_resolution_cache();
}

/// Registers or replaces the semantic model for one workspace file.
pub fn register_file(key: &str, model: Arc<SemanticModel>) {
    update_registry(|registry| insert_file(registry, key.to_owned(), model));
}

/// Removes a file from the project index.
pub fn unregister_file(key: &str) {
    crate::typeenv::invalidate_workspace_classes(key);
    update_registry(|registry| {
        if let Some(old) = registry.files.remove(key) {
            remove_index_entries(registry, &old);
            invalidate_resolution_cache();
        }
    });
}

/// Clears all indexed files (used when a workspace is re-initialized).
pub fn clear() {
    crate::typeenv::clear_workspace_classes();
    update_registry(|registry| {
        registry.files.clear();
        registry.by_fqn.clear();
        registry.canonical.clear();
        registry.model_keys.clear();
        registry.nested_names.clear();
    });
    invalidate_resolution_cache();
}

/// Replaces the complete set of indexed files in one batch.
pub fn replace_all(entries: Vec<(String, Arc<SemanticModel>)>) {
    crate::typeenv::clear_workspace_classes();
    update_registry(|registry| {
        registry.files.clear();
        registry.by_fqn.clear();
        registry.canonical.clear();
        registry.model_keys.clear();
        registry.nested_names.clear();
        for (key, model) in entries {
            insert_file(registry, key, model);
        }
    });
    invalidate_resolution_cache();
}

/// Returns the preferred workspace file key for a (possibly nested) type FQN.
pub fn preferred_file_key_for_fqn(fqn: &str) -> Option<String> {
    with_registry(|registry| {
        let parts: Vec<&str> = fqn.split('.').collect();
        for split in (1..=parts.len()).rev() {
            let prefix = parts[..split].join(".");
            if let Some((model, _)) = registry.by_fqn.get(&prefix) {
                let pointer = Arc::as_ptr(model) as usize;
                if let Some(key) = registry.model_keys.get(&pointer) {
                    return Some(key.clone());
                }
            }
        }
        None
    })
}

/// Returns true when `fqn` names a type registered from the workspace.
pub fn has_type_fqn(fqn: &str) -> bool {
    with_registry(|registry| Some(registry.by_fqn.contains_key(fqn))).unwrap_or(false)
        || crate::foreign::has_type_fqn(fqn)
}

/// Computes the canonical package-qualified key for a type declared in a
/// semantic model, including the lexical chain of enclosing types.
pub fn canonical_type_key(model: &SemanticModel, index: usize) -> String {
    let Some(ty) = model.types.get(index) else {
        return String::new();
    };
    let mut chain: Vec<&str> = Vec::new();
    chain.push(simple_type_name(&ty.name));
    let mut outer = model
        .types
        .iter()
        .enumerate()
        .filter(|(other, candidate)| {
            *other != index
                && candidate.span_start <= ty.span_start
                && ty.span_end <= candidate.span_end
                && (candidate.span_start < ty.span_start || ty.span_end < candidate.span_end)
                && !candidate.name.starts_with('<')
        })
        .min_by_key(|(_, candidate)| candidate.span_end.saturating_sub(candidate.span_start));
    while let Some((other, candidate)) = outer {
        if candidate.span_start == ty.span_start && candidate.span_end == ty.span_end {
            break;
        }
        chain.push(simple_type_name(&candidate.name));
        let current = candidate;
        outer = model
            .types
            .iter()
            .enumerate()
            .filter(|(other, next)| {
                *other != index
                    && next.span_start <= current.span_start
                    && current.span_end <= next.span_end
                    && (next.span_start < current.span_start || current.span_end < next.span_end)
                    && !next.name.starts_with('<')
            })
            .min_by_key(|(_, next)| next.span_end.saturating_sub(next.span_start));
    }
    chain.reverse();
    let joined = chain.join(".");
    if model.package.is_empty() {
        joined
    } else {
        format!("{}.{}", model.package, joined)
    }
}

fn nested_index(model: &SemanticModel, outer: usize, simple: &str) -> Option<usize> {
    let outer_ty = model.types.get(outer)?;
    let simpler = |a: &str, b: &str| simple_type_name(a) == simple_type_name(b);
    let direct: Vec<(usize, &crate::model::TypeInfo)> = model
        .types
        .iter()
        .enumerate()
        .filter(|(index, ty)| {
            *index != outer
                && !ty.name.starts_with('<')
                && simple_type_name(&ty.name) == simple
                && ty.span_start >= outer_ty.span_start
                && ty.span_end <= outer_ty.span_end
                && (ty.span_start > outer_ty.span_start || ty.span_end < outer_ty.span_end)
                && !model.types.iter().enumerate().any(|(mid_index, mid)| {
                    mid_index != outer
                        && mid_index != *index
                        && !mid.name.starts_with('<')
                        && !simpler(&mid.name, &ty.name)
                        && mid.span_start <= ty.span_start
                        && ty.span_end <= mid.span_end
                        && (mid.span_start < ty.span_start || ty.span_end < mid.span_end)
                        && mid.span_start >= outer_ty.span_start
                        && mid.span_end <= outer_ty.span_end
                        && (mid.span_start > outer_ty.span_start
                            || mid.span_end < outer_ty.span_end)
                })
        })
        .collect();
    direct
        .into_iter()
        .min_by_key(|(_, ty)| ty.span_end.saturating_sub(ty.span_start))
        .map(|(index, _)| index)
}

/// Resolves a canonical FQN (including nested `Outer.Inner` paths) to the
/// workspace file key, model and type index.
pub fn resolve_fqn_type(fqn: &str) -> Option<(String, Arc<SemanticModel>, usize)> {
    if REGISTRY_SNAPSHOT.with(|cell| cell.borrow().is_some()) {
        return SNAPSHOT_FQN_CACHE.with(|cache| {
            if let Some(found) = cache.borrow().get(fqn).cloned() {
                return found;
            }
            let result = resolve_fqn_type_uncached(fqn);
            let mut cache = cache.borrow_mut();
            if cache.len() > 2048 {
                cache.clear();
            }
            cache.insert(fqn.to_owned(), result.clone());
            result
        });
    }
    let generation = registry_generation().load(Ordering::Acquire);
    {
        let cache = fqn_cache().read().unwrap_or_else(|e| e.into_inner());
        if cache.0 == generation {
            if let Some(found) = cache.1.get(fqn) {
                return found.clone();
            }
        }
    }
    let result = resolve_fqn_type_uncached(fqn);
    {
        let mut cache = fqn_cache().write().unwrap_or_else(|e| e.into_inner());
        if cache.0 != generation {
            cache.1.clear();
            cache.0 = generation;
        }
        if cache.1.len() > 16_384 {
            cache.1.clear();
        }
        cache.1.insert(fqn.to_owned(), result.clone());
    }
    result
}

fn resolve_fqn_type_uncached(fqn: &str) -> Option<(String, Arc<SemanticModel>, usize)> {
    with_registry(|registry| {
        let parts: Vec<&str> = fqn.split('.').collect();
        // Find the longest prefix that is a registered top-level type. Package
        // segments are lowercase; type segments start with an uppercase letter or
        // an unusual name, so walking from the right is safe and cheap.
        for split in (1..=parts.len()).rev() {
            let prefix = parts[..split].join(".");
            if let Some((model, index)) = registry.by_fqn.get(&prefix) {
                let mut current = *index;
                let mut ok = true;
                for segment in &parts[split..] {
                    if let Some(nested) = nested_index(model, current, segment) {
                        current = nested;
                    } else {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    let key = registry
                        .model_keys
                        .get(&(Arc::as_ptr(model) as usize))
                        .cloned()
                        .unwrap_or_default();
                    return Some((key, model.clone(), current));
                }
            }
        }
        None
    })
}

/// Resolves a type name as seen from a package/import scope in the workspace
/// registry, returning the file key, model, type index and canonical key.
pub fn resolve_type_in_scope(
    package: &str,
    imports: &[ImportInfo],
    name: &str,
) -> Option<(String, Arc<SemanticModel>, usize, String)> {
    with_registry(|registry| {
        let (model, index) = resolve_type_for_display(registry, package, imports, name)?;
        let key = registry
            .model_keys
            .get(&(Arc::as_ptr(&model) as usize))
            .cloned()
            .unwrap_or_default();
        let canonical = registry
            .canonical
            .get(&(Arc::as_ptr(&model) as usize, index))
            .cloned()
            .unwrap_or_else(|| canonical_type_key(&model, index));
        Some((key, model.clone(), index, canonical))
    })
}

/// All members (including inherited, with overloads) of a workspace type by FQN.
pub fn all_members_for_fqn(fqn: &str) -> Option<Vec<MemberType>> {
    let (_, model, index) = resolve_fqn_type(fqn)?;
    let mut out = Vec::new();
    let mut visited = Vec::new();
    let mut seen = HashSet::new();
    collect_from_type(model, index, fqn, &mut visited, &mut seen, &mut out, true);
    Some(out)
}

fn resolve_type_for_display(
    registry: &Registry,
    package: &str,
    imports: &[ImportInfo],
    type_display: &str,
) -> Option<(Arc<SemanticModel>, usize)> {
    let head = crate::model::qualified_type_head(type_display);
    if head.is_empty() {
        return None;
    }
    if let Some(found) = resolve_in_registry(registry, package, imports, head) {
        return Some(found);
    }
    if let Some((outer_display, inner)) = head.rsplit_once('.') {
        let (outer_model, outer_index) =
            resolve_type_for_display(registry, package, imports, outer_display)?;
        let nested_index = nested_index(&outer_model, outer_index, inner)?;
        return Some((outer_model, nested_index));
    }
    None
}

fn resolve_in_registry(
    registry: &Registry,
    package: &str,
    imports: &[ImportInfo],
    name: &str,
) -> Option<(Arc<SemanticModel>, usize)> {
    let simple = name.rsplit('.').next().unwrap_or(name);
    if name.contains('.') {
        return registry
            .by_fqn
            .get(name)
            .cloned()
            .or_else(|| resolve_dotted_nested(registry, name));
    }
    let mut explicit_import = false;
    for import in imports {
        if import.is_wildcard || import.is_module || import.simple_name != simple {
            continue;
        }
        if !import.is_static {
            explicit_import = true;
            if let Some(found) = registry.by_fqn.get(&import.path) {
                return Some(found.clone());
            }
            if import.path.contains('.') {
                if let Some(found) = resolve_type_for_display(registry, "", &[], &import.path) {
                    return Some(found);
                }
            }
            break;
        }
        // A single static import may name a nested type; if it names a field or
        // method instead it does not hide types from other scopes.
        if let Some(found) = registry
            .by_fqn
            .get(&import.path)
            .cloned()
            .or_else(|| resolve_dotted_nested(registry, &import.path))
        {
            return Some(found);
        }
    }
    if explicit_import {
        // The single import points to a JDK/classpath/unresolved type, not a
        // workspace type; do not fall back to same-package types.
        return None;
    }
    let same_package_fqn = type_fqn(package, simple);
    if let Some(found) = registry.by_fqn.get(&same_package_fqn) {
        return Some(found.clone());
    }
    let mut found: Option<(Arc<SemanticModel>, usize)> = None;
    for import in imports {
        if !import.is_wildcard || import.is_module {
            continue;
        }
        let Some(prefix) = import.path.strip_suffix(".*") else {
            continue;
        };
        let fqn = format!("{prefix}.{simple}");
        let candidate = registry
            .by_fqn
            .get(&fqn)
            .cloned()
            .or_else(|| resolve_dotted_nested(registry, &fqn));
        let candidate = candidate.filter(|(model, index)| type_accessible(model, *index, package));
        if let Some(candidate) = candidate {
            if let Some(existing) = &found {
                if Arc::as_ptr(&existing.0) != Arc::as_ptr(&candidate.0)
                    || existing.1 != candidate.1
                {
                    // Two on-demand imports provide different types with the
                    // same simple name: the reference is ambiguous.
                    return None;
                }
            } else {
                found = Some(candidate);
            }
        }
    }
    found
}

/// Resolves a package-qualified nested type (`pkg.Outer.Inner`) through its
/// outermost registered top-level type.
fn type_accessible(model: &SemanticModel, index: usize, from_package: &str) -> bool {
    let Some(ty) = model.types.get(index) else {
        return false;
    };
    if ty.is_private {
        return false;
    }
    if ty.is_public || ty.is_protected {
        return true;
    }
    model.package == from_package
}

fn resolve_dotted_nested(registry: &Registry, fqn: &str) -> Option<(Arc<SemanticModel>, usize)> {
    let mut parts: Vec<&str> = fqn.split('.').collect();
    if parts.len() < 2 {
        return None;
    }
    parts.pop();
    while !parts.is_empty() {
        let outer_name = parts.join(".");
        if let Some((model, index)) = registry.by_fqn.get(&outer_name) {
            let mut current = *index;
            let mut ok = true;
            for segment in fqn.strip_prefix(&outer_name)?.strip_prefix('.')?.split('.') {
                if let Some(nested) = nested_index(model, current, segment) {
                    current = nested;
                } else {
                    ok = false;
                    break;
                }
            }
            if ok {
                return Some((model.clone(), current));
            }
        }
        parts.pop();
    }
    None
}

fn push_member(
    seen: &mut HashSet<(String, crate::java::SymbolKind, String)>,
    out: &mut Vec<MemberType>,
    member: MemberType,
    keep_overloads: bool,
) {
    let key = if keep_overloads {
        (member.name.clone(), member.kind, member.detail.clone())
    } else {
        (member.name.clone(), member.kind, String::new())
    };
    if seen.insert(key) {
        out.push(member);
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_from_type(
    model: Arc<SemanticModel>,
    index: usize,
    type_display: &str,
    visited: &mut Vec<String>,
    seen: &mut HashSet<(String, crate::java::SymbolKind, String)>,
    out: &mut Vec<MemberType>,
    keep_overloads: bool,
) {
    let (base, args) = split_type_display(type_display);
    let base = base.to_owned();
    if base.is_empty() || visited.iter().any(|name| name == &base) {
        return;
    }
    visited.push(base.clone());
    let Some(ty) = model.types.get(index) else {
        return;
    };
    let mut substitutions = HashMap::new();
    for (param, arg) in ty.type_params.iter().zip(args.iter()) {
        substitutions.insert(param.clone(), arg.clone());
    }
    for member in &ty.members {
        let member = member.substituted(&substitutions);
        push_member(seen, out, member, keep_overloads);
    }
    let supertypes_full: Vec<String> = ty.supertypes_full.clone();
    for supertype_full in supertypes_full {
        let resolved = substitute_type(&supertype_full, &substitutions);
        let (super_base, _) = split_type_display(&resolved);
        if super_base.is_empty() {
            continue;
        }
        let parent = with_registry(|registry| {
            resolve_type_for_display(registry, &model.package, &model.import_decls, &resolved)
                .or_else(|| {
                    resolve_in_registry(registry, &model.package, &model.import_decls, super_base)
                })
        });
        if let Some((super_model, super_index)) = parent {
            collect_from_type(
                super_model,
                super_index,
                &resolved,
                visited,
                seen,
                out,
                keep_overloads,
            );
        } else {
            let members = if keep_overloads {
                builtins().all_members_with_inherited_for(&resolved)
            } else {
                builtins().members_with_inherited_for(&resolved)
            };
            for member in members {
                push_member(seen, out, member, keep_overloads);
            }
        }
    }
}

/// Project members (including inherited) for a rendered type in the given
/// package/import scope. Returns `None` when the base type is not a workspace
/// type, so callers can continue with builtin/external resolution.
pub fn members_for_scope(
    package: &str,
    imports: &[ImportInfo],
    type_display: &str,
    keep_overloads: bool,
) -> Option<Vec<MemberType>> {
    if crate::model::qualified_type_head(type_display).is_empty() {
        return None;
    }
    let (model, index) = with_registry(|registry| {
        resolve_type_for_display(registry, package, imports, type_display)
    })?;
    let mut out = Vec::new();
    let mut visited = Vec::new();
    let mut seen = HashSet::new();
    collect_from_type(
        model,
        index,
        type_display,
        &mut visited,
        &mut seen,
        &mut out,
        keep_overloads,
    );
    Some(out)
}

/// Project members for a type display resolved using the context model's
/// package/imports. Useful for semantic inference in open documents.
pub fn members_for_model(
    context: &SemanticModel,
    type_display: &str,
    keep_overloads: bool,
) -> Option<Vec<MemberType>> {
    members_for_scope(
        &context.package,
        &context.import_decls,
        type_display,
        keep_overloads,
    )
}

/// The declared supertypes (simple and rendered) of a workspace type resolved
/// from the context's package and imports.
pub fn supertypes_for_model(
    context: &SemanticModel,
    type_name: &str,
) -> Option<(Vec<String>, Vec<String>)> {
    if crate::model::qualified_type_head(type_name).is_empty() {
        return None;
    }
    let (model, index) = with_registry(|registry| {
        resolve_type_for_display(registry, &context.package, &context.import_decls, type_name)
    })?;
    let ty = model.types.get(index)?;
    Some((ty.supertypes.clone(), ty.supertypes_full.clone()))
}

/// Whether any workspace type declares a nested type with this simple name.
/// Such a nested type is also inherited by subclasses of its outer type, so an
/// unqualified reference cannot be reported as unresolved.
pub fn nested_type_exists(name: &str) -> bool {
    with_registry(|registry| Some(registry.nested_names.contains_key(simple_type_name(name))))
        .unwrap_or(false)
}

/// Whether a workspace file declares a type in this package.
pub fn package_exists(package: &str) -> bool {
    with_registry(|registry| {
        Some(
            registry
                .files
                .values()
                .any(|model| model.package == package),
        )
    })
    .unwrap_or(false)
}

/// Returns true when `name` resolves to a workspace type from the context.
pub fn has_type_for_model(context: &SemanticModel, name: &str) -> bool {
    if context
        .types
        .iter()
        .any(|ty| ty.name == name || ty.name == name.rsplit('.').next().unwrap_or(name))
    {
        return true;
    }
    with_registry(|registry| {
        Some(resolve_in_registry(registry, &context.package, &context.import_decls, name).is_some())
    })
    .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    #[test]
    fn resolves_generic_members_across_registered_files() {
        let _guard = registry_test_lock();
        let box_model = Arc::new(
            SemanticModel::parse(
                "package demo;
class RegBox<T> { T value; T get() { return value; } void set(T v) {} }",
            )
            .unwrap(),
        );
        register_file("reg-box", box_model);
        let concrete = Arc::new(
            SemanticModel::parse(
                "package demo;
class RegStringBox extends RegBox<String> {}",
            )
            .unwrap(),
        );
        register_file("reg-concrete", concrete.clone());
        let use_model = SemanticModel::parse(
            "package demo;
import demo.RegStringBox;
class RegUse { RegStringBox box; }",
        )
        .unwrap();
        let members = members_for_model(&use_model, "RegStringBox", false).unwrap();
        assert!(
            members
                .iter()
                .any(|member| member.name == "get" && member.detail == "String get()"),
            "{members:?}"
        );
        assert!(
            members
                .iter()
                .any(|member| member.name == "set" && member.detail == "void set(String v)")
        );
        clear();
    }

    #[test]
    fn snapshot_keeps_the_old_registry_while_main_updates() {
        let _guard = registry_test_lock();
        clear();
        let old_model = Arc::new(
            SemanticModel::parse(
                "package snap;
class SnapshotType { int oldValue; }",
            )
            .unwrap(),
        );
        let new_model = Arc::new(
            SemanticModel::parse(
                "package snap;
class SnapshotType { String newValue; }",
            )
            .unwrap(),
        );
        register_file("snap-old", old_model);
        let (snapshot_taken, snapshot_rx) = std::sync::mpsc::channel();
        let (updated, updated_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _snapshot = analysis_snapshot();
            snapshot_taken.send(()).unwrap();
            updated_rx.recv().unwrap();
            let context = SemanticModel::parse(
                "package snap;
class Use { SnapshotType t; }",
            )
            .unwrap();
            let members = members_for_model(&context, "SnapshotType", false).unwrap();
            let names: Vec<&str> = members.iter().map(|m| m.name.as_str()).collect();
            assert!(names.contains(&"oldValue"), "{names:?}");
            assert!(!names.contains(&"newValue"), "{names:?}");
        });
        snapshot_rx.recv().unwrap();
        register_file("snap-new", new_model);
        updated.send(()).unwrap();
        worker.join().unwrap();
        // The snapshot only covered the old registry; later reads see the update.
        let context = SemanticModel::parse(
            "package snap;
class Use { SnapshotType t; }",
        )
        .unwrap();
        let members = members_for_model(&context, "SnapshotType", false).unwrap();
        let names: Vec<&str> = members.iter().map(|m| m.name.as_str()).collect();
        assert!(names.contains(&"newValue"), "{names:?}");
        assert!(!names.contains(&"oldValue"), "{names:?}");
        clear();
    }
}
