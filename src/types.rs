//! Structured, interned Java types.
//!
//! Types are immutable and interned in a process-wide arena. A `TypeId` is a
//! small copyable handle; equal types always have the same id, which makes
//! caching and comparisons cheap. This module is independent of the source
//! model: name resolution and hierarchy queries live in `typeenv`.
#![allow(dead_code, clippy::match_like_matches_macro, clippy::collapsible_if)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, OnceLock};

pub type TypeId = u32;
pub type TypeVarId = u32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Prim {
    Boolean,
    Byte,
    Short,
    Char,
    Int,
    Long,
    Float,
    Double,
}

impl Prim {
    pub fn name(self) -> &'static str {
        match self {
            Prim::Boolean => "boolean",
            Prim::Byte => "byte",
            Prim::Short => "short",
            Prim::Char => "char",
            Prim::Int => "int",
            Prim::Long => "long",
            Prim::Float => "float",
            Prim::Double => "double",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "boolean" => Prim::Boolean,
            "byte" => Prim::Byte,
            "short" => Prim::Short,
            "char" => Prim::Char,
            "int" => Prim::Int,
            "long" => Prim::Long,
            "float" => Prim::Float,
            "double" => Prim::Double,
            _ => return None,
        })
    }

    pub fn is_numeric(self) -> bool {
        !matches!(self, Prim::Boolean)
    }

    pub fn is_integral(self) -> bool {
        matches!(
            self,
            Prim::Byte | Prim::Short | Prim::Char | Prim::Int | Prim::Long
        )
    }

    /// Primitive widening conversion (JLS 5.1.2).
    pub fn widens_to(self, target: Prim) -> bool {
        if self == target {
            return true;
        }
        match self {
            Prim::Byte => matches!(
                target,
                Prim::Short | Prim::Int | Prim::Long | Prim::Float | Prim::Double
            ),
            Prim::Short => matches!(target, Prim::Int | Prim::Long | Prim::Float | Prim::Double),
            Prim::Char => matches!(target, Prim::Int | Prim::Long | Prim::Float | Prim::Double),
            Prim::Int => matches!(target, Prim::Long | Prim::Float | Prim::Double),
            Prim::Long => matches!(target, Prim::Float | Prim::Double),
            Prim::Float => matches!(target, Prim::Double),
            Prim::Double | Prim::Boolean => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ClassTy {
    /// Canonical name when resolved (package.Outer.Inner), otherwise the
    /// written dotted name. Display uses the last segment.
    pub name: Arc<str>,
    pub args: Vec<TypeId>,
    /// The parameterized enclosing type of an inner class, e.g. the
    /// `Outer<String>` part of `Outer<String>.Inner<Integer>`.
    pub enclosing: Option<TypeId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WildKind {
    Unbounded,
    Extends,
    Super,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Ty {
    Unknown,
    Void,
    Null,
    Prim(Prim),
    Class(Arc<ClassTy>),
    Array(TypeId),
    Var(TypeVarId),
    Wildcard {
        kind: WildKind,
        bound: Option<TypeId>,
    },
    Intersection(Vec<TypeId>),
}

#[derive(Clone, Debug)]
pub struct TypeVarData {
    pub name: Arc<str>,
    pub bounds: Vec<TypeId>,
    pub lower: Vec<TypeId>,
    pub is_inference: bool,
    /// True for type variables imported from an enclosing class into a nested
    /// closed-file class whose owner type arguments are not tracked here.
    pub from_enclosing: bool,
    /// For capture variables: the original wildcard type that was captured.
    pub capture_origin: Option<TypeId>,
}

struct TypeStore {
    types: Vec<Ty>,
    map: HashMap<Ty, TypeId>,
    vars: Vec<TypeVarData>,
}

impl TypeStore {
    fn new() -> Self {
        let mut store = Self {
            types: Vec::with_capacity(1024),
            map: HashMap::with_capacity(1024),
            vars: Vec::with_capacity(128),
        };
        let class_ty = |name: &str| {
            Ty::Class(Arc::new(ClassTy {
                name: Arc::from(name),
                args: Vec::new(),
                enclosing: None,
            }))
        };
        for ty in [
            Ty::Unknown,
            Ty::Void,
            Ty::Null,
            Ty::Prim(Prim::Boolean),
            Ty::Prim(Prim::Byte),
            Ty::Prim(Prim::Short),
            Ty::Prim(Prim::Char),
            Ty::Prim(Prim::Int),
            Ty::Prim(Prim::Long),
            Ty::Prim(Prim::Float),
            Ty::Prim(Prim::Double),
            class_ty("java.lang.Object"),
            class_ty("java.lang.String"),
        ] {
            store.intern(ty);
        }
        store
    }

    fn intern(&mut self, ty: Ty) -> TypeId {
        if let Some(&id) = self.map.get(&ty) {
            return id;
        }
        let id = self.types.len() as TypeId;
        self.types.push(ty.clone());
        self.map.insert(ty, id);
        id
    }
}

thread_local! {
    static STORE: std::cell::RefCell<TypeStore> = std::cell::RefCell::new(TypeStore::new());
}

fn with_store<R>(f: impl FnOnce(&TypeStore) -> R) -> R {
    STORE.with(|store| f(&store.borrow()))
}

fn with_store_mut<R>(f: impl FnOnce(&mut TypeStore) -> R) -> R {
    STORE.with(|store| f(&mut store.borrow_mut()))
}

thread_local! {
    /// Exact raw-type erasure is enabled only while the debugger computes
    /// static expression types; regular analysis treats empty type arguments
    /// as unknown to avoid false diagnostics.
    static RAW_ERASURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn raw_erasure_enabled() -> bool {
    RAW_ERASURE.with(|flag| flag.get())
}

pub fn with_raw_erasure<R>(f: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            RAW_ERASURE.with(|flag| flag.set(self.0));
        }
    }
    let previous = RAW_ERASURE.with(|flag| flag.replace(true));
    let _restore = Restore(previous);
    f()
}

/// Recreates the type arena with only the fixed prelude types. Callers must
/// ensure no live model, cache or analysis still refers to other TypeIds.
pub fn maybe_reset_store() {
    let reset = with_store(|guard| guard.types.len() > 80_000 || guard.vars.len() > 40_000);
    if reset {
        crate::typeenv::clear_workspace_classes();
        reset_store();
    }
}

static STORE_GENERATION: AtomicU64 = AtomicU64::new(0);

pub fn reset_store() {
    STORE.with(|store| *store.borrow_mut() = TypeStore::new());
    STORE_GENERATION.fetch_add(1, AtomicOrdering::Relaxed);
}

/// Monotonic identifier of the current type arena contents.
pub fn store_generation() -> u64 {
    STORE_GENERATION.load(AtomicOrdering::Relaxed)
}

pub fn intern(ty: Ty) -> TypeId {
    let existing = with_store(|guard| guard.map.get(&ty).copied());
    if let Some(id) = existing {
        return id;
    }
    with_store_mut(|guard| guard.intern(ty))
}

pub fn get(id: TypeId) -> Ty {
    with_store(|guard| guard.types.get(id as usize).cloned()).unwrap_or(Ty::Unknown)
}

#[derive(Clone, Copy)]
struct Common {
    unknown: TypeId,
    void: TypeId,
    null: TypeId,
    prims: [TypeId; 8],
}

fn prim_index(prim: Prim) -> usize {
    prim as usize
}

fn common() -> Common {
    static COMMON: OnceLock<Common> = OnceLock::new();
    *COMMON.get_or_init(|| Common {
        unknown: intern(Ty::Unknown),
        void: intern(Ty::Void),
        null: intern(Ty::Null),
        prims: [
            intern(Ty::Prim(Prim::Boolean)),
            intern(Ty::Prim(Prim::Byte)),
            intern(Ty::Prim(Prim::Short)),
            intern(Ty::Prim(Prim::Char)),
            intern(Ty::Prim(Prim::Int)),
            intern(Ty::Prim(Prim::Long)),
            intern(Ty::Prim(Prim::Float)),
            intern(Ty::Prim(Prim::Double)),
        ],
    })
}

pub fn unknown() -> TypeId {
    common().unknown
}

pub fn void_type() -> TypeId {
    common().void
}

pub fn null_type() -> TypeId {
    common().null
}

pub fn prim(p: Prim) -> TypeId {
    common().prims[prim_index(p)]
}

pub fn prim_of(id: TypeId) -> Option<Prim> {
    match get(id) {
        Ty::Prim(p) => Some(p),
        _ => None,
    }
}

pub fn is_unknown(id: TypeId) -> bool {
    matches!(get(id), Ty::Unknown)
}

pub fn is_null(id: TypeId) -> bool {
    matches!(get(id), Ty::Null)
}

pub fn is_void(id: TypeId) -> bool {
    matches!(get(id), Ty::Void)
}

pub fn is_primitive(id: TypeId) -> bool {
    matches!(get(id), Ty::Prim(_))
}

pub fn is_reference(id: TypeId) -> bool {
    match get(id) {
        Ty::Class(_) | Ty::Array(_) | Ty::Var(_) | Ty::Null | Ty::Wildcard { .. } => true,
        _ => false,
    }
}

pub fn class(name: &str, args: Vec<TypeId>) -> TypeId {
    intern(Ty::Class(Arc::new(ClassTy {
        name: Arc::from(name),
        args,
        enclosing: None,
    })))
}

pub fn class_with_enclosing(name: &str, args: Vec<TypeId>, enclosing: Option<TypeId>) -> TypeId {
    intern(Ty::Class(Arc::new(ClassTy {
        name: Arc::from(name),
        args,
        enclosing,
    })))
}

pub fn array(element: TypeId) -> TypeId {
    intern(Ty::Array(element))
}

pub fn wildcard(kind: WildKind, bound: Option<TypeId>) -> TypeId {
    intern(Ty::Wildcard { kind, bound })
}

pub fn intersection(types: Vec<TypeId>) -> TypeId {
    let mut flat = Vec::new();
    for ty in types {
        if ty == unknown() {
            continue;
        }
        match get(ty) {
            Ty::Intersection(parts) => {
                for part in parts {
                    if !flat.contains(&part) {
                        flat.push(part);
                    }
                }
            }
            _ => {
                if !flat.contains(&ty) {
                    flat.push(ty);
                }
            }
        }
    }
    if flat.len() == 1 {
        return flat[0];
    }
    if flat.is_empty() {
        return unknown();
    }
    intern(Ty::Intersection(flat))
}

pub fn type_var(name: &str, bounds: Vec<TypeId>) -> (TypeVarId, TypeId) {
    with_store_mut(|guard| {
        let id = guard.vars.len() as TypeVarId;
        guard.vars.push(TypeVarData {
            name: Arc::from(name),
            bounds: bounds.clone(),
            lower: Vec::new(),
            is_inference: false,
            from_enclosing: false,
            capture_origin: None,
        });
        let ty = guard.intern(Ty::Var(id));
        (id, ty)
    })
}

/// Allocates a type variable whose bounds can reference the variable itself.
/// Returns the variable id; call `set_var_bounds` once the bounds are parsed.
pub fn alloc_var(name: &str) -> TypeVarId {
    with_store_mut(|guard| {
        let id = guard.vars.len() as TypeVarId;
        guard.vars.push(TypeVarData {
            name: Arc::from(name),
            bounds: Vec::new(),
            lower: Vec::new(),
            is_inference: false,
            from_enclosing: false,
            capture_origin: None,
        });
        id
    })
}

/// Allocates a type variable that represents an enclosing class type
/// parameter inside a nested closed-file class. Such variables keep their
/// bounds for erasure but are never treated as a concrete type for call or
/// assignment checks because the owner's type arguments are not attached.
pub fn alloc_enclosing_var(name: &str) -> TypeVarId {
    with_store_mut(|guard| {
        let id = guard.vars.len() as TypeVarId;
        guard.vars.push(TypeVarData {
            name: Arc::from(name),
            bounds: Vec::new(),
            lower: Vec::new(),
            is_inference: false,
            from_enclosing: true,
            capture_origin: None,
        });
        id
    })
}

pub fn var_type(id: TypeVarId) -> TypeId {
    intern(Ty::Var(id))
}

pub fn set_var_bounds(id: TypeVarId, bounds: Vec<TypeId>) {
    with_store_mut(|guard| {
        if let Some(data) = guard.vars.get_mut(id as usize) {
            data.bounds = bounds;
        }
    });
}

pub fn set_var_lower(id: TypeVarId, lower: Vec<TypeId>) {
    with_store_mut(|guard| {
        if let Some(data) = guard.vars.get_mut(id as usize) {
            data.lower = lower;
        }
    });
}

pub fn var_data(id: TypeVarId) -> TypeVarData {
    with_store(|guard| guard.vars.get(id as usize).cloned()).unwrap_or(TypeVarData {
        name: Arc::from("?"),
        bounds: Vec::new(),
        lower: Vec::new(),
        is_inference: false,
        from_enclosing: false,
        capture_origin: None,
    })
}

pub fn var_name(id: TypeVarId) -> Arc<str> {
    var_data(id).name
}

pub fn var_bounds(id: TypeVarId) -> Vec<TypeId> {
    var_data(id).bounds
}

pub fn var_lower(id: TypeVarId) -> Vec<TypeId> {
    var_data(id).lower
}

pub fn set_var_capture_origin(id: TypeVarId, origin: TypeId) {
    with_store_mut(|guard| {
        if let Some(data) = guard.vars.get_mut(id as usize) {
            data.capture_origin = Some(origin);
        }
    });
}

pub fn var_capture_origin(id: TypeVarId) -> Option<TypeId> {
    var_data(id).capture_origin
}

pub fn is_inference_var(id: TypeVarId) -> bool {
    var_data(id).is_inference
}

pub fn is_enclosing_var(id: TypeVarId) -> bool {
    var_data(id).from_enclosing
}

/// Creates a fresh inference variable with initial upper bounds (declared
/// type parameter bounds, with class type arguments substituted).
pub fn new_inference_var(name: &str, upper_bounds: Vec<TypeId>) -> TypeVarId {
    with_store_mut(|guard| {
        let id = guard.vars.len() as TypeVarId;
        guard.vars.push(TypeVarData {
            name: Arc::from(name),
            bounds: upper_bounds,
            lower: Vec::new(),
            is_inference: true,
            from_enclosing: false,
            capture_origin: None,
        });
        id
    })
}

pub fn add_lower_bound(id: TypeVarId, ty: TypeId) {
    if !is_inference_var(id) {
        return;
    }
    with_store_mut(|guard| {
        if let Some(data) = guard.vars.get_mut(id as usize)
            && !data.lower.contains(&ty)
            && data.lower.len() < 32
        {
            data.lower.push(ty);
        }
    });
}

pub fn add_upper_bound(id: TypeVarId, ty: TypeId) {
    if !is_inference_var(id) {
        return;
    }
    with_store_mut(|guard| {
        if let Some(data) = guard.vars.get_mut(id as usize)
            && !data.bounds.contains(&ty)
            && data.bounds.len() < 32
        {
            data.bounds.push(ty);
        }
    });
}

/// Substitutes `subst` into the upper and lower bounds of the listed
/// inference variables. Used when an inner inference step resolves fresh
/// variables that appear in outer bounds.
pub fn rewrite_var_bounds(ids: &[TypeVarId], subst: &Subst) {
    if subst.is_empty() || ids.is_empty() {
        return;
    }
    let updates: Vec<(TypeVarId, Vec<TypeId>, Vec<TypeId>)> = ids
        .iter()
        .filter_map(|&id| {
            let data = var_data(id);
            if !data.is_inference {
                return None;
            }
            let self_ty = var_type(id);
            let bounds = data
                .bounds
                .iter()
                .map(|&bound| substitute(bound, subst))
                .filter(|&bound| bound != self_ty)
                .collect();
            let lower = data
                .lower
                .iter()
                .map(|&bound| substitute(bound, subst))
                .filter(|&bound| bound != self_ty)
                .collect();
            Some((id, bounds, lower))
        })
        .collect();
    with_store_mut(|guard| {
        for (id, bounds, lower) in updates {
            if let Some(data) = guard.vars.get_mut(id as usize) {
                data.bounds = bounds;
                data.lower = lower;
            }
        }
    });
}

pub fn replace_var_bounds(id: TypeVarId, upper: Vec<TypeId>) {
    with_store_mut(|guard| {
        if let Some(data) = guard.vars.get_mut(id as usize) {
            data.bounds = upper;
        }
    });
}

pub fn capture_type(id: TypeId) -> TypeId {
    match get(id) {
        Ty::Class(class_ty) => {
            let args = class_ty
                .args
                .iter()
                .map(|&arg| capture_argument(arg))
                .collect();
            let enclosing = class_ty.enclosing.map(capture_type);
            class_with_enclosing(&class_ty.name, args, enclosing)
        }
        Ty::Array(element) => array(capture_type(element)),
        _ => id,
    }
}

fn capture_argument(arg: TypeId) -> TypeId {
    match get(arg) {
        Ty::Wildcard { kind, bound } => {
            let upper = match kind {
                WildKind::Extends => bound.unwrap_or_else(root_object),
                WildKind::Unbounded | WildKind::Super => root_object(),
            };
            let var = alloc_var("capture");
            set_var_bounds(var, vec![upper]);
            set_var_capture_origin(var, arg);
            if kind == WildKind::Super
                && let Some(lower) = bound
            {
                set_var_lower(var, vec![lower]);
            }
            var_type(var)
        }
        _ => capture_type(arg),
    }
}

pub fn root_object() -> TypeId {
    static OBJECT: OnceLock<TypeId> = OnceLock::new();
    *OBJECT.get_or_init(|| class("java.lang.Object", Vec::new()))
}

pub fn string_type() -> TypeId {
    static STRING: OnceLock<TypeId> = OnceLock::new();
    *STRING.get_or_init(|| class("java.lang.String", Vec::new()))
}

pub fn class_of(id: TypeId) -> Option<Arc<ClassTy>> {
    match get(id) {
        Ty::Class(inner) => Some(inner),
        _ => None,
    }
}

pub fn class_name(id: TypeId) -> Option<Arc<str>> {
    class_of(id).map(|inner| inner.name.clone())
}

pub fn array_element(id: TypeId) -> Option<TypeId> {
    match get(id) {
        Ty::Array(element) => Some(element),
        _ => None,
    }
}

pub fn boxed_type(id: TypeId) -> Option<TypeId> {
    let prim = prim_of(id)?;
    let name = match prim {
        Prim::Boolean => "java.lang.Boolean",
        Prim::Byte => "java.lang.Byte",
        Prim::Short => "java.lang.Short",
        Prim::Char => "java.lang.Character",
        Prim::Int => "java.lang.Integer",
        Prim::Long => "java.lang.Long",
        Prim::Float => "java.lang.Float",
        Prim::Double => "java.lang.Double",
    };
    Some(class(name, Vec::new()))
}

pub fn unboxed_type(id: TypeId) -> Option<TypeId> {
    let class_ty = class_of(id)?;
    let simple = class_ty.name.rsplit('.').next().unwrap_or(&class_ty.name);
    let primitive = match simple {
        "Boolean" => Prim::Boolean,
        "Byte" => Prim::Byte,
        "Short" => Prim::Short,
        "Character" => Prim::Char,
        "Integer" => Prim::Int,
        "Long" => Prim::Long,
        "Float" => Prim::Float,
        "Double" => Prim::Double,
        _ => return None,
    };
    Some(prim(primitive))
}

pub type Subst = HashMap<TypeVarId, TypeId>;

pub fn substitute(id: TypeId, subst: &Subst) -> TypeId {
    if subst.is_empty() {
        return id;
    }
    let (result, changed) = substitute_inner(id, subst);
    if changed { result } else { id }
}

fn substitute_inner(id: TypeId, subst: &Subst) -> (TypeId, bool) {
    match get(id) {
        Ty::Var(var) => match subst.get(&var) {
            Some(&replacement) => (replacement, replacement != id),
            None => (id, false),
        },
        Ty::Class(class_ty) => {
            let mut changed = false;
            let mut args: Option<Vec<TypeId>> = None;
            for (index, &arg) in class_ty.args.iter().enumerate() {
                let (resolved, arg_changed) = substitute_inner(arg, subst);
                if arg_changed {
                    changed = true;
                    let target = args.get_or_insert_with(|| {
                        let mut values = Vec::with_capacity(class_ty.args.len());
                        values.extend_from_slice(&class_ty.args[..index]);
                        values
                    });
                    target.push(resolved);
                } else if let Some(target) = &mut args {
                    target.push(arg);
                }
            }
            let mut enclosing = class_ty.enclosing;
            if let Some(current) = enclosing {
                let (resolved, enclosing_changed) = substitute_inner(current, subst);
                if enclosing_changed {
                    changed = true;
                    enclosing = Some(resolved);
                }
            }
            if changed {
                let args = args.unwrap_or_else(|| class_ty.args.clone());
                (class_with_enclosing(&class_ty.name, args, enclosing), true)
            } else {
                (id, false)
            }
        }
        Ty::Array(element) => {
            let (inner, changed) = substitute_inner(element, subst);
            if changed {
                (array(inner), true)
            } else {
                (id, false)
            }
        }
        Ty::Wildcard { kind, bound } => {
            if let Some(bound) = bound {
                let (resolved, changed) = substitute_inner(bound, subst);
                if changed {
                    (wildcard(kind, Some(resolved)), true)
                } else {
                    (id, false)
                }
            } else {
                (id, false)
            }
        }
        Ty::Intersection(parts) => {
            let mut changed = false;
            let mut resolved_parts = Vec::with_capacity(parts.len());
            for &part in &parts {
                let (resolved, part_changed) = substitute_inner(part, subst);
                changed |= part_changed;
                resolved_parts.push(resolved);
            }
            if changed {
                (intersection(resolved_parts), true)
            } else {
                (id, false)
            }
        }
        _ => (id, false),
    }
}

pub fn contains_var(id: TypeId, var: TypeVarId) -> bool {
    match get(id) {
        Ty::Var(v) => v == var,
        Ty::Class(class_ty) => {
            class_ty.args.iter().any(|&arg| contains_var(arg, var))
                || class_ty
                    .enclosing
                    .is_some_and(|enclosing| contains_var(enclosing, var))
        }
        Ty::Array(element) => contains_var(element, var),
        Ty::Wildcard { bound, .. } => bound.is_some_and(|bound| contains_var(bound, var)),
        Ty::Intersection(parts) => parts.iter().any(|&part| contains_var(part, var)),
        _ => false,
    }
}

pub fn has_inference_var(id: TypeId) -> bool {
    has_inference_var_depth(id, 0)
}

/// A type that can be compared directly with a lambda body type after
/// inference: concrete (or parameterized by concrete types), without type
/// variables, wildcards, intersections or anonymous classes.
pub fn is_proper_type(id: TypeId) -> bool {
    is_proper_type_depth(id, 0)
}

fn is_proper_type_depth(id: TypeId, depth: usize) -> bool {
    if depth > 24 {
        return false;
    }
    match get(id) {
        Ty::Unknown | Ty::Var(_) | Ty::Wildcard { .. } | Ty::Intersection(_) => false,
        Ty::Prim(_) | Ty::Void | Ty::Null => true,
        Ty::Array(element) => is_proper_type_depth(element, depth + 1),
        Ty::Class(class_ty) => {
            !class_ty.name.contains("$anon")
                && class_ty
                    .args
                    .iter()
                    .all(|&arg| is_proper_type_depth(arg, depth + 1))
        }
    }
}

fn has_inference_var_depth(id: TypeId, depth: usize) -> bool {
    if depth > 6 {
        return true;
    }
    match get(id) {
        Ty::Var(var) => {
            if is_inference_var(var) {
                true
            } else {
                var_bounds(var)
                    .iter()
                    .any(|&bound| has_inference_var_depth(bound, depth + 1))
            }
        }
        Ty::Class(class_ty) => {
            class_ty
                .args
                .iter()
                .any(|&arg| has_inference_var_depth(arg, depth + 1))
                || class_ty
                    .enclosing
                    .is_some_and(|enc| has_inference_var_depth(enc, depth + 1))
        }
        Ty::Array(element) => has_inference_var_depth(element, depth + 1),
        Ty::Wildcard { bound, .. } => {
            bound.is_some_and(|bound| has_inference_var_depth(bound, depth + 1))
        }
        Ty::Intersection(parts) => parts
            .iter()
            .any(|&part| has_inference_var_depth(part, depth + 1)),
        _ => false,
    }
}

/// Erasure (JLS 4.6). Type variables erase to their first bound, wildcards to
/// their upper bound, and parameterized types to their raw type.
/// Erases a type as seen through a raw receiver: generic class type
/// arguments are dropped (the resulting class type is raw).
pub fn raw_erase(id: TypeId) -> TypeId {
    match get(id) {
        Ty::Class(class_ty) => {
            let enclosing = class_ty.enclosing.map(raw_erase);
            if class_ty.args.is_empty() && enclosing == class_ty.enclosing {
                id
            } else {
                class_with_enclosing(&class_ty.name, Vec::new(), enclosing)
            }
        }
        Ty::Array(element) => array(raw_erase(element)),
        _ => id,
    }
}

pub fn erase(id: TypeId) -> TypeId {
    erase_depth(id, 0)
}

fn erase_depth(id: TypeId, depth: usize) -> TypeId {
    if depth > 32 {
        return unknown();
    }
    match get(id) {
        Ty::Class(class_ty) => {
            let enclosing = class_ty.enclosing.map(|ty| erase_depth(ty, depth + 1));
            class_with_enclosing(&class_ty.name, Vec::new(), enclosing)
        }
        Ty::Array(element) => array(erase_depth(element, depth + 1)),
        Ty::Var(var) => {
            let bounds = var_bounds(var);
            /* For a captured wildcard, use the wildcard upper bound; ordinary
            variables use their erased first bound or Object. */
            if let Some(&first) = bounds.first() {
                erase_depth(first, depth + 1)
            } else {
                root_object()
            }
        }
        Ty::Wildcard { kind, bound } => match kind {
            WildKind::Extends => bound
                .map(|b| erase_depth(b, depth + 1))
                .unwrap_or_else(root_object),
            WildKind::Unbounded | WildKind::Super => root_object(),
        },
        Ty::Intersection(parts) => parts
            .first()
            .map(|&first| erase_depth(first, depth + 1))
            .unwrap_or_else(root_object),
        Ty::Unknown => unknown(),
        other => intern(other),
    }
}

/// Simple source-like rendering used by hover, completion and signatures.
pub fn render(id: TypeId) -> String {
    render_class_with_args(id, usize::MAX, 0)
}

/// Renders a type but limits recursively nested arguments to avoid unbounded
/// output for recursive capture bounds.
pub fn render_type(id: TypeId) -> String {
    render_class_with_args(id, 6, 0)
}

fn render_class_with_args(id: TypeId, depth: usize, level: usize) -> String {
    match get(id) {
        Ty::Unknown => "unknown".to_owned(),
        Ty::Void => "void".to_owned(),
        Ty::Null => "null".to_owned(),
        Ty::Prim(prim) => prim.name().to_owned(),
        Ty::Class(class_ty) => {
            let simple = class_ty.name.rsplit('.').next().unwrap_or(&class_ty.name);
            let base = if let Some(enclosing) = class_ty.enclosing
                && matches!(
                    get(enclosing),
                    Ty::Class(ref outer) if !outer.args.is_empty()
                ) {
                format!(
                    "{}.{}",
                    render_class_with_args(enclosing, depth, level + 1),
                    simple
                )
            } else {
                simple.to_owned()
            };
            if class_ty.args.is_empty() || level > depth {
                base
            } else {
                let args = class_ty
                    .args
                    .iter()
                    .map(|&arg| render_class_with_args(arg, depth, level + 1))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{base}<{args}>")
            }
        }
        Ty::Array(element) => {
            let inner = render_class_with_args(element, depth, level + 1);
            format!("{inner}[]")
        }
        Ty::Var(var) => {
            let data = var_data(var);
            if let Some(origin) = data.capture_origin {
                match get(origin) {
                    Ty::Wildcard {
                        kind: WildKind::Extends,
                        bound: Some(bound),
                    } => render_class_with_args(bound, depth, level + 1),
                    Ty::Wildcard {
                        kind: WildKind::Extends,
                        bound: None,
                    } => "?".to_owned(),
                    Ty::Wildcard {
                        kind: WildKind::Super,
                        bound: Some(bound),
                    } => format!(
                        "? super {}",
                        render_class_with_args(bound, depth, level + 1)
                    ),
                    Ty::Wildcard {
                        kind: WildKind::Super,
                        bound: None,
                    } => "?".to_owned(),
                    Ty::Wildcard {
                        kind: WildKind::Unbounded,
                        ..
                    } => "?".to_owned(),
                    _ => "?".to_owned(),
                }
            } else if data.name.starts_with("capture") {
                if let Some(&first) = data.bounds.first() {
                    if !matches!(get(first), Ty::Class(ref c) if &*c.name == "java.lang.Object") {
                        format!(
                            "? extends {}",
                            render_class_with_args(first, depth, level + 1)
                        )
                    } else {
                        "?".to_owned()
                    }
                } else {
                    "?".to_owned()
                }
            } else {
                data.name.to_string()
            }
        }
        Ty::Wildcard { kind, bound } => match (kind, bound) {
            (WildKind::Unbounded, _) => "?".to_owned(),
            (WildKind::Extends, Some(bound)) => {
                format!(
                    "? extends {}",
                    render_class_with_args(bound, depth, level + 1)
                )
            }
            (WildKind::Super, Some(bound)) => {
                format!(
                    "? super {}",
                    render_class_with_args(bound, depth, level + 1)
                )
            }
            (_, None) => "?".to_owned(),
        },
        Ty::Intersection(parts) => parts
            .iter()
            .map(|&part| render_class_with_args(part, depth, level + 1))
            .collect::<Vec<_>>()
            .join(" & "),
    }
}

/// Structural equality matching the rendered form, used to accept equivalent
/// types that differ only by interning identity or wildcard spelling.
pub fn same_structure(a: TypeId, b: TypeId, depth: usize) -> bool {
    if a == b {
        return true;
    }
    if depth > 24 {
        return true;
    }
    match (get(a), get(b)) {
        (Ty::Unknown, Ty::Unknown) | (Ty::Void, Ty::Void) | (Ty::Null, Ty::Null) => true,
        (Ty::Prim(x), Ty::Prim(y)) => x == y,
        (Ty::Class(ca), Ty::Class(cb)) => {
            let simple_a = ca.name.rsplit('.').next().unwrap_or(&ca.name);
            let simple_b = cb.name.rsplit('.').next().unwrap_or(&cb.name);
            if simple_a != simple_b || ca.args.len() != cb.args.len() {
                return false;
            }
            if !ca
                .args
                .iter()
                .zip(cb.args.iter())
                .all(|(&x, &y)| same_structure(x, y, depth + 1))
            {
                return false;
            }
            match (ca.enclosing, cb.enclosing) {
                (Some(x), Some(y)) => same_structure(x, y, depth + 1),
                (None, None) => true,
                (Some(x), None) | (None, Some(x)) => match get(x) {
                    Ty::Class(outer) => outer.args.is_empty(),
                    _ => false,
                },
            }
        }
        (Ty::Array(x), Ty::Array(y)) => same_structure(x, y, depth + 1),
        (
            Ty::Wildcard {
                kind: ka,
                bound: ba,
            },
            Ty::Wildcard {
                kind: kb,
                bound: bb,
            },
        ) => {
            if ka != kb {
                return false;
            }
            match (ba, bb) {
                (Some(x), Some(y)) => same_structure(x, y, depth + 1),
                (None, None) => true,
                _ => false,
            }
        }
        (Ty::Intersection(x), Ty::Intersection(y)) => {
            x.len() == y.len()
                && x.iter()
                    .zip(y.iter())
                    .all(|(&p, &q)| same_structure(p, q, depth + 1))
        }
        (Ty::Var(va), Ty::Var(vb)) => {
            if va == vb {
                return true;
            }
            let da = var_data(va);
            let db = var_data(vb);
            if let (Some(oa), Some(ob)) = (da.capture_origin, db.capture_origin) {
                return same_structure(oa, ob, depth + 1);
            }
            match (
                get(da.capture_origin.unwrap_or(a)),
                get(db.capture_origin.unwrap_or(b)),
            ) {
                (Ty::Wildcard { .. }, Ty::Wildcard { .. }) => {
                    da.capture_origin.is_some() && db.capture_origin.is_some()
                }
                _ => da.name == db.name && da.is_inference == db.is_inference,
            }
        }
        _ => false,
    }
}

/// Short erased signature component used for symbol identity.
pub fn erased_name(id: TypeId) -> String {
    let erased = erase(id);
    match get(erased) {
        Ty::Prim(prim) => prim.name().to_owned(),
        Ty::Void => "void".to_owned(),
        Ty::Class(class_ty) => class_ty.name.to_string(),
        Ty::Array(element) => format!("{}[]", erased_name(element)),
        Ty::Unknown => "unknown".to_owned(),
        _ => "Object".to_owned(),
    }
}

pub fn erased_signature(name: &str, params: &[TypeId]) -> String {
    let params = params
        .iter()
        .map(|&param| erased_name(param))
        .collect::<Vec<_>>()
        .join(",");
    format!("{name}({params})")
}

/// Parses a rendered Java type string produced by the source model, class
/// files or builtins. `resolve` receives a dotted class name and returns the
/// resolved type; `resolve_var` receives an identifier and returns a type
/// variable type when it is in scope.
pub fn parse_type(
    text: &str,
    resolve_var: &mut dyn FnMut(&str) -> Option<TypeId>,
    resolve_class: &mut dyn FnMut(&str, bool) -> TypeId,
) -> TypeId {
    let mut parser = TypeTextParser {
        text,
        pos: 0,
        resolve_var,
        resolve_class,
    };
    let ty = parser.parse_type_expr();
    parser.skip_ws();
    if parser.pos < parser.text.len() {
        // Unparsed trailing tokens (for example a parameter name) are ignored;
        // callers pass type-only text here.
    }
    ty
}

struct TypeTextParser<'a> {
    text: &'a str,
    pos: usize,
    resolve_var: &'a mut dyn FnMut(&str) -> Option<TypeId>,
    resolve_class: &'a mut dyn FnMut(&str, bool) -> TypeId,
}

impl TypeTextParser<'_> {
    fn bytes(&self) -> &[u8] {
        self.text.as_bytes()
    }

    fn skip_ws(&mut self) {
        while let Some(ch) = self.peek() {
            if ch.is_whitespace() {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<char> {
        self.text[self.pos..].chars().next()
    }

    fn parse_type_expr(&mut self) -> TypeId {
        self.skip_ws();
        let first = self.parse_single_type();
        let saved = self.pos;
        self.skip_ws();
        if self.peek() == Some('&') {
            let mut parts = vec![first];
            while self.peek() == Some('&') {
                self.pos += 1;
                self.skip_ws();
                parts.push(self.parse_single_type());
                self.skip_ws();
            }
            intersection(parts)
        } else {
            self.pos = saved;
            first
        }
    }

    fn parse_single_type(&mut self) -> TypeId {
        self.skip_ws();
        let Some(ch) = self.peek() else {
            return unknown();
        };
        if ch == '?' {
            self.pos += 1;
            self.skip_ws();
            let rest = &self.text[self.pos..];
            if rest.starts_with("extends") && keyword_boundary(rest, "extends".len()) {
                self.pos += "extends".len();
                self.skip_ws();
                let bound = self.parse_type_expr();
                return wildcard(WildKind::Extends, Some(bound));
            }
            if rest.starts_with("super") && keyword_boundary(rest, "super".len()) {
                self.pos += "super".len();
                self.skip_ws();
                let bound = self.parse_type_expr();
                return wildcard(WildKind::Super, Some(bound));
            }
            return wildcard(WildKind::Unbounded, None);
        }
        if ch == '(' {
            self.pos += 1;
            let inner = self.parse_type_expr();
            self.skip_ws();
            if self.peek() == Some(')') {
                self.pos += 1;
            }
            return inner;
        }
        let ident = self.parse_ident();
        if ident.is_empty() {
            self.pos += ch.len_utf8();
            return unknown();
        }
        if let Some(primitive) = Prim::from_name(&ident) {
            return self.parse_array_suffix(prim(primitive));
        }
        if ident == "void" {
            return self.parse_array_suffix(void_type());
        }
        if ident == "var" {
            return unknown();
        }
        if ident == "null" {
            return null_type();
        }
        if let Some(var) = (self.resolve_var)(&ident) {
            return self.parse_array_suffix(var);
        }
        // Qualified name, optionally with a type argument list on any segment.
        let mut display = ident;
        let mut segment_args: Vec<Vec<TypeId>> = vec![Vec::new()];
        loop {
            self.skip_ws();
            if self.peek() == Some('<') {
                let parsed = self.parse_type_arguments();
                if let Some(slot) = segment_args.last_mut() {
                    *slot = parsed;
                }
            }
            if self.peek() == Some('.') && !self.text[self.pos..].starts_with("...") {
                self.pos += 1;
                self.skip_ws();
                let next = self.parse_ident();
                if next.is_empty() {
                    break;
                }
                display.push('.');
                display.push_str(&next);
                segment_args.push(Vec::new());
                continue;
            }
            break;
        }
        if let Some(var) = (self.resolve_var)(&display) {
            return self.parse_array_suffix(var);
        }
        let ty = (self.resolve_class)(&display, false);
        let any_args = segment_args.iter().any(|args| !args.is_empty());
        if any_args && !segment_args.is_empty() {
            if let Some(class_ty) = class_of(ty) {
                let final_args = segment_args.last().cloned().unwrap_or_default();
                let mut enclosing = None;
                if segment_args.len() > 1 {
                    let outer_name = display
                        .rsplit_once('.')
                        .map(|(outer, _)| outer)
                        .unwrap_or(&display);
                    let outer = (self.resolve_class)(outer_name, true);
                    if let Some(outer_class) = class_of(outer) {
                        let outer_args = segment_args[segment_args.len() - 2].clone();
                        enclosing = Some(class_with_enclosing(
                            &outer_class.name,
                            outer_args,
                            outer_class.enclosing,
                        ));
                    }
                }
                if class_ty.args.is_empty() {
                    let base = class_with_enclosing(&class_ty.name, final_args, enclosing);
                    return self.parse_array_suffix(base);
                }
            }
        }
        self.parse_array_suffix(ty)
    }

    fn parse_array_suffix(&mut self, mut ty: TypeId) -> TypeId {
        loop {
            let saved = self.pos;
            self.skip_ws();
            if self.text[self.pos..].starts_with("[]") {
                self.pos += 2;
                ty = array(ty);
                continue;
            }
            if self.text[self.pos..].starts_with("...") {
                self.pos += 3;
                ty = array(ty);
                continue;
            }
            self.pos = saved;
            break;
        }
        ty
    }

    fn parse_ident(&mut self) -> String {
        self.skip_ws();
        let start = self.pos;
        let mut chars = self.text[self.pos..].chars().peekable();
        let Some(&first) = chars.peek() else {
            return String::new();
        };
        if !(first.is_alphabetic() || first == '_' || first == '$') {
            return String::new();
        }
        self.pos += first.len_utf8();
        chars.next();
        while let Some(&ch) = chars.peek() {
            if ch.is_alphanumeric() || ch == '_' || ch == '$' {
                self.pos += ch.len_utf8();
                chars.next();
            } else {
                break;
            }
        }
        self.text[start..self.pos].to_owned()
    }

    fn parse_type_arguments(&mut self) -> Vec<TypeId> {
        if self.peek() != Some('<') {
            return Vec::new();
        }
        self.pos += 1;
        let mut args = Vec::new();
        loop {
            self.skip_ws();
            if self.peek() == Some('>') {
                self.pos += 1;
                break;
            }
            if self.pos >= self.text.len() {
                break;
            }
            let arg = self.parse_type_expr();
            args.push(arg);
            self.skip_ws();
            if self.peek() == Some(',') {
                self.pos += 1;
                continue;
            }
            if self.peek() == Some('>') {
                self.pos += 1;
                break;
            }
            if self.peek() == Some('&') {
                // Intersection inside arguments is handled by parse_type_expr.
                continue;
            }
            // Unexpected token: skip one char to make progress.
            self.pos += self.peek().map(char::len_utf8).unwrap_or(1);
        }
        args
    }
}

fn keyword_boundary(text: &str, len: usize) -> bool {
    text.as_bytes().get(len).is_none_or(|byte| {
        !(*byte as char).is_ascii_alphanumeric() && *byte != b'_' && *byte != b'$'
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> TypeId {
        parse_type(
            text,
            &mut |name| (name == "T").then(|| var_type(alloc_var(name))),
            &mut |name, _outer| class(name, Vec::new()),
        )
    }

    #[test]
    fn interns_equal_types() {
        let a = class("java.util.List", vec![string_type()]);
        let b = class(
            "java.util.List",
            vec![class("java.lang.String", Vec::new())],
        );
        assert_eq!(a, b);
        assert_eq!(render(a), "List<String>");
    }

    #[test]
    fn parses_and_renders_generic_types() {
        let ty = parse("Map<String, List<? extends Number>>[]");
        assert_eq!(render(ty), "Map<String, List<? extends Number>>[]");
        assert_eq!(render(erase(ty)), "Map[]");
    }

    #[test]
    fn parses_nested_type_with_outer_arguments() {
        let ty = parse("Outer<T>.Inner");
        assert_eq!(render(ty), "Outer<T>.Inner");
    }

    #[test]
    fn substitution_replaces_variables() {
        let (var, var_ty) = type_var("T", Vec::new());
        let list = class("List", vec![var_ty]);
        let mut subst = Subst::new();
        subst.insert(var, string_type());
        assert_eq!(render(substitute(list, &subst)), "List<String>");
    }

    #[test]
    fn primitive_widening() {
        assert!(Prim::Int.widens_to(Prim::Long));
        assert!(!Prim::Long.widens_to(Prim::Int));
        assert!(Prim::Char.widens_to(Prim::Int));
    }

    #[test]
    fn worker_type_store_is_isolated_and_resettable() {
        let main_type = class("MainStoreOnly", vec![string_type()]);
        assert_eq!(render(main_type), "MainStoreOnly<String>");
        let handle = std::thread::spawn(|| {
            let worker_type = class("WorkerStoreOnly", vec![string_type()]);
            assert_eq!(render(worker_type), "WorkerStoreOnly<String>");
            assert!(get(worker_type) != Ty::Unknown);
            reset_store();
            assert_eq!(get(worker_type), Ty::Unknown);
        });
        handle.join().unwrap();
        assert_eq!(render(main_type), "MainStoreOnly<String>");
    }
}
