//! Class metadata, member lookup, subtyping and least upper bounds for the
//! type engine. Classes are loaded lazily from the current document's AST,
//! the workspace semantic registry, embedded JDK stubs or external class
//! files; all hierarchy queries go through `Universe`.
#![allow(
    dead_code,
    clippy::type_complexity,
    clippy::too_many_arguments,
    clippy::collapsible_if,
    clippy::collapsible_match,
    clippy::needless_range_loop,
    clippy::map_entry,
    clippy::bool_comparison
)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use crate::builtins::builtins;
use crate::java::SymbolKind;
use crate::model::SemanticModel;
use crate::types::{self, Prim, Subst, TypeId, TypeVarId, WildKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Visibility {
    Public,
    Protected,
    Package,
    Private,
}

impl Visibility {
    pub fn is_private(self) -> bool {
        matches!(self, Visibility::Private)
    }
}

#[derive(Clone, Debug)]
pub struct TypeParam {
    pub var: TypeVarId,
    pub name: String,
    pub bounds: Vec<TypeId>,
}

#[derive(Clone, Debug)]
pub struct MemberInfo {
    pub name: String,
    pub kind: SymbolKind,
    pub is_static: bool,
    pub is_final: bool,
    pub visibility: Visibility,
    pub is_abstract: bool,
    pub is_default: bool,
    pub is_deprecated: bool,
    pub is_varargs: bool,
    pub type_params: Vec<TypeParam>,
    pub params: Vec<TypeId>,
    pub param_names: Vec<String>,
    pub return_type: TypeId,
    pub erased_sig: String,
    pub name_span: Option<(usize, usize)>,
    pub source_uri: String,
    pub origin: MemberOrigin,
    pub owner_key: String,
    pub throws: Vec<TypeId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberOrigin {
    Doc,
    Workspace,
    Builtin,
}

impl MemberInfo {
    pub fn is_field(&self) -> bool {
        matches!(self.kind, SymbolKind::Field | SymbolKind::Enum)
    }

    pub fn is_method(&self) -> bool {
        self.kind == SymbolKind::Method
    }

    pub fn is_constructor(&self) -> bool {
        self.kind == SymbolKind::Constructor
    }
}

#[derive(Clone, Debug)]
pub struct ClassInfo {
    pub key: String,
    pub name: String,
    pub package: String,
    pub kind: SymbolKind,
    pub type_params: Vec<TypeParam>,
    pub superclass: Option<TypeId>,
    pub interfaces: Vec<TypeId>,
    pub members: Vec<MemberInfo>,
    pub nested: HashMap<String, String>,
    pub inner_nested: HashSet<String>,
    pub source_uri: String,
    pub origin: MemberOrigin,
    pub name_span: Option<(usize, usize)>,
    pub is_final: bool,
    pub is_abstract: bool,
    pub is_sealed: bool,
    pub is_non_sealed: bool,
    pub permits: Vec<String>,
}

impl ClassInfo {
    pub fn type_vars_subst(&self, args: &[TypeId]) -> Subst {
        if self.type_params.is_empty() {
            return Subst::new();
        }
        let mut subst = Subst::new();
        // Missing arguments mean the type is either raw or not inferred yet.
        // General analysis stays conservative (unknown) so it never reports
        // false errors; the debugger enables exact erasure for real raw types.
        let raw = args.is_empty() && types::raw_erasure_enabled();
        for (index, param) in self.type_params.iter().enumerate() {
            let arg = if raw {
                param
                    .bounds
                    .first()
                    .map(|&bound| types::raw_erase(bound))
                    .unwrap_or_else(types::root_object)
            } else {
                args.get(index).copied().unwrap_or_else(types::unknown)
            };
            subst.insert(param.var, arg);
        }
        subst
    }
}

#[derive(Clone, Debug)]
pub struct ResolvedMember {
    pub member: Arc<MemberInfo>,
    pub owner_key: String,
    pub owner_package: String,
    pub owner_kind: SymbolKind,
    pub class_subst: Subst,
    resolved_params: Arc<[TypeId]>,
    resolved_return: TypeId,
    resolved_bounds: Arc<[(TypeVarId, Vec<TypeId>)]>,
}

impl ResolvedMember {
    pub fn new(
        member: MemberInfo,
        owner_key: String,
        owner_package: String,
        owner_kind: SymbolKind,
        class_subst: Subst,
    ) -> Self {
        let mut resolved = Self {
            member: Arc::new(member),
            owner_key,
            owner_package,
            owner_kind,
            class_subst,
            resolved_params: Arc::from([]),
            resolved_return: types::unknown(),
            resolved_bounds: Arc::from([]),
        };
        resolved.recompute_resolved();
        resolved
    }

    fn recompute_resolved(&mut self) {
        if self.class_subst.is_empty() {
            self.resolved_params = Arc::from(self.member.params.clone());
            self.resolved_return = self.member.return_type;
            self.resolved_bounds = Arc::from(
                self.member
                    .type_params
                    .iter()
                    .map(|param| (param.var, param.bounds.clone()))
                    .collect::<Vec<_>>(),
            );
            return;
        }
        self.resolved_params = Arc::from(
            self.member
                .params
                .iter()
                .map(|&param| types::substitute(param, &self.class_subst))
                .collect::<Vec<_>>(),
        );
        self.resolved_return = types::substitute(self.member.return_type, &self.class_subst);
        self.resolved_bounds = Arc::from(
            self.member
                .type_params
                .iter()
                .map(|param| {
                    (
                        param.var,
                        param
                            .bounds
                            .iter()
                            .map(|&bound| types::substitute(bound, &self.class_subst))
                            .collect(),
                    )
                })
                .collect::<Vec<_>>(),
        );
    }

    pub fn erase_raw(&mut self) {
        self.resolved_params = Arc::from(
            self.resolved_params
                .iter()
                .map(|&p| types::raw_erase(p))
                .collect::<Vec<_>>(),
        );
        self.resolved_return = types::raw_erase(self.resolved_return);
        self.resolved_bounds = Arc::from(
            self.resolved_bounds
                .iter()
                .map(|(var, bounds)| (*var, bounds.iter().map(|&b| types::raw_erase(b)).collect()))
                .collect::<Vec<_>>(),
        );
    }

    pub fn substitute_class(&mut self, extra: &Subst) {
        for value in self.class_subst.values_mut() {
            *value = types::substitute(*value, extra);
        }
        self.recompute_resolved();
    }

    pub fn param_types(&self) -> Vec<TypeId> {
        self.resolved_params.to_vec()
    }

    pub fn param_types_slice(&self) -> &[TypeId] {
        &self.resolved_params
    }

    pub fn return_type(&self) -> TypeId {
        self.resolved_return
    }

    pub fn field_type(&self) -> TypeId {
        self.resolved_return
    }

    pub fn type_param_bounds(&self) -> Vec<(TypeVarId, Vec<TypeId>)> {
        self.resolved_bounds.to_vec()
    }

    pub fn signature(&self) -> String {
        let name = self.member.name.clone();
        if self.member.is_constructor() {
            let params = self.render_params(&self.param_types());
            return format!("{name}({params})");
        }
        let mut prefix = String::new();
        if !self.member.type_params.is_empty() {
            let params = self
                .member
                .type_params
                .iter()
                .map(|param| {
                    if let Some(&first) = param.bounds.first() {
                        format!("{} extends {}", param.name, types::render(first))
                    } else {
                        param.name.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            prefix = format!("<{params}> ");
        }
        let ret = types::render_type(self.return_type());
        let params = self.render_params(&self.param_types());
        format!("{prefix}{ret} {name}({params})")
    }

    pub fn render_params(&self, params: &[TypeId]) -> String {
        let needs_source_names = !params.is_empty()
            && self.member.origin == MemberOrigin::Builtin
            && self
                .member
                .param_names
                .iter()
                .all(|name| name.starts_with("arg"));
        let source_names: Option<std::sync::Arc<Vec<String>>> = if needs_source_names {
            let mut hints = String::new();
            for &param in params {
                if !hints.is_empty() {
                    hints.push(',');
                }
                source_hint_into(param, &mut hints);
            }
            crate::sourceparams::parameter_names(
                &self.member.owner_key,
                &self.member.name,
                self.member.is_constructor(),
                params.len(),
                &hints,
            )
        } else {
            None
        };
        self.render_params_with_names(params, source_names.as_ref().map(|names| names.as_slice()))
    }

    /// Renders parameters using only the declaration's stored names. Used
    /// while building per-document analysis records; source parameter names
    /// are resolved lazily when a signature is actually shown to the user.
    pub fn render_params_stored(&self, params: &[TypeId]) -> String {
        self.render_params_with_names(params, None)
    }

    fn render_params_with_names(
        &self,
        params: &[TypeId],
        source_names: Option<&[String]>,
    ) -> String {
        params
            .iter()
            .enumerate()
            .map(|(index, &param)| {
                let ty = types::render_type(param);
                let name = source_names
                    .and_then(|names| names.get(index))
                    .map(String::as_str)
                    .or_else(|| self.member.param_names.get(index).map(String::as_str))
                    .unwrap_or("arg");
                if self.member.is_varargs && index + 1 == params.len() {
                    if let Some(element) = types::array_element(param) {
                        return format!("{}... {}", types::render_type(element), name);
                    }
                }
                format!("{ty} {name}")
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseOrigin {
    Doc,
    Workspace,
    Classpath,
}

#[derive(Clone, Debug)]
pub struct ParseContext {
    pub package: String,
    pub imports: Arc<Vec<crate::model::ImportInfo>>,
    pub origin: ParseOrigin,
    pub enclosing: Vec<String>,
    pub local_classes: Vec<(String, String)>,
}

impl ParseContext {
    pub fn new(package: &str, imports: &[crate::model::ImportInfo], origin: ParseOrigin) -> Self {
        Self {
            package: package.to_owned(),
            imports: Arc::new(imports.to_vec()),
            origin,
            enclosing: Vec::new(),
            local_classes: Vec::new(),
        }
    }
}

pub struct Universe {
    pub doc_classes: HashMap<String, Arc<ClassInfo>>,
    pub doc_top_level: HashMap<String, String>,
    pub doc_nested: HashMap<(String, String), String>,
    pub doc_private_nested: HashSet<(String, String)>,
    pub cache: HashMap<String, Arc<ClassInfo>>,
    closure_cache: HashMap<TypeId, Vec<TypeId>>,
    member_cache: HashMap<TypeId, HashMap<String, Vec<ResolvedMember>>>,
    all_members_cache: HashMap<TypeId, Vec<ResolvedMember>>,
    resolve_cache: HashMap<String, String>,
    nested_cache: HashMap<(String, String), Option<String>>,
    hierarchy_cache: HashMap<String, bool>,
    loading: HashSet<String>,
    pub doc_package: String,
}

impl Universe {
    pub fn new(package: &str) -> Self {
        Self {
            doc_classes: HashMap::new(),
            doc_top_level: HashMap::new(),
            doc_nested: HashMap::new(),
            doc_private_nested: HashSet::new(),
            cache: HashMap::new(),
            closure_cache: HashMap::new(),
            member_cache: HashMap::new(),
            all_members_cache: HashMap::new(),
            resolve_cache: HashMap::new(),
            nested_cache: HashMap::new(),
            hierarchy_cache: HashMap::new(),
            loading: HashSet::new(),
            doc_package: package.to_owned(),
        }
    }

    /// True when every class in the hierarchy of `key` is known from source,
    /// workspace, classpath or JDK. A foreign source type has no compile-time
    /// hierarchy here, so its hierarchy is unknown.
    pub fn hierarchy_complete(&mut self, key: &str) -> bool {
        if key.is_empty() {
            return false;
        }
        if let Some(&cached) = self.hierarchy_cache.get(key) {
            return cached;
        }
        let mut stack = vec![key.to_owned()];
        let mut seen: HashSet<String> = HashSet::new();
        let mut complete = true;
        while let Some(name) = stack.pop() {
            if !seen.insert(name.clone()) {
                continue;
            }
            let Some(info) = self.class_info(&name) else {
                complete = false;
                break;
            };
            if let Some(superclass) = info.superclass
                && let Some(super_name) = types::class_name(superclass)
            {
                stack.push(super_name.to_string());
            }
            for interface in &info.interfaces {
                if let Some(interface_name) = types::class_name(*interface) {
                    stack.push(interface_name.to_string());
                }
            }
        }
        self.hierarchy_cache.insert(key.to_owned(), complete);
        complete
    }

    pub fn add_doc_class(&mut self, info: ClassInfo) {
        self.resolve_cache.clear();
        self.nested_cache.clear();
        let key = info.key.clone();
        let simple = info.name.clone();
        let enclosing = info
            .key
            .rsplit_once('.')
            .map(|(outer, _)| outer.to_owned())
            .filter(|outer| self.doc_classes.contains_key(outer));
        if let Some(outer) = enclosing {
            self.doc_nested.insert((outer, simple), key.clone());
        } else if !self.doc_top_level.contains_key(&simple) {
            self.doc_top_level.insert(simple, key.clone());
        }
        self.doc_classes.insert(key, Arc::new(info));
    }

    pub fn resolve_class_type(
        &mut self,
        written: &str,
        args: Vec<TypeId>,
        ctx: &ParseContext,
    ) -> TypeId {
        let name = written.trim();
        if name.is_empty() {
            return types::unknown();
        }
        let key = self.resolve_class_key(name, ctx);
        types::class(&key, args)
    }

    pub fn resolve_class_key(&mut self, written: &str, ctx: &ParseContext) -> String {
        let written = written.trim();
        if written.is_empty() {
            return String::new();
        }
        let cache_key = if ctx.local_classes.is_empty()
            && ctx.origin == ParseOrigin::Doc
            && ctx.package == self.doc_package
        {
            let mut key = String::with_capacity(
                written.len() + ctx.enclosing.iter().map(|e| e.len() + 1).sum::<usize>() + 1,
            );
            key.push_str(written);
            key.push('|');
            for enclosing in &ctx.enclosing {
                key.push_str(enclosing);
                key.push('.');
            }
            Some(key)
        } else {
            None
        };
        if let Some(key) = &cache_key
            && let Some(cached) = self.resolve_cache.get(key)
        {
            return cached.clone();
        }
        let result = if written.contains('.') {
            match self.resolve_qualified(written, ctx) {
                Some(key) => key,
                None => written.to_owned(),
            }
        } else if let Some(key) = self.resolve_simple(written, ctx) {
            key
        } else if ctx.origin == ParseOrigin::Classpath
            && let Some(ty) = builtins().find_type(written)
        {
            builtin_type_key(&ty.package, &ty.name)
        } else {
            written.to_owned()
        };
        if let Some(key) = cache_key {
            self.resolve_cache.insert(key, result.clone());
        }
        result
    }

    fn resolve_qualified(&mut self, written: &str, ctx: &ParseContext) -> Option<String> {
        if self.doc_classes.contains_key(written) {
            return Some(written.to_owned());
        }
        if let Some((_, _, _, canonical)) =
            crate::semantic::resolve_type_in_scope(&ctx.package, &ctx.imports, written)
        {
            return Some(canonical);
        }
        if crate::foreign::has_type_fqn(written) {
            return Some(written.to_owned());
        }
        if let Some(key) = self.try_builtin_key(written) {
            return Some(key);
        }
        let (first, rest) = written.split_once('.')?;
        let outer = self.resolve_simple(first, ctx)?;
        let candidate = format!("{outer}.{rest}");
        if self.doc_classes.contains_key(&candidate) {
            return Some(candidate);
        }
        if let Some(key) = self.doc_nested_key(&outer, rest) {
            return Some(key);
        }
        if let Some((_, _, _, canonical)) =
            crate::semantic::resolve_type_in_scope(&ctx.package, &ctx.imports, &candidate)
        {
            return Some(canonical);
        }
        if crate::semantic::resolve_fqn_type(&candidate).is_some()
            || crate::foreign::has_type_fqn(&candidate)
        {
            return Some(candidate);
        }
        let mut nested = outer.clone();
        let mut nested_ok = true;
        for segment in rest.split('.') {
            if let Some(found) =
                self.find_nested_in_hierarchy(&nested, segment, 0, &mut HashSet::new())
            {
                nested = found;
            } else {
                nested_ok = false;
                break;
            }
        }
        if nested_ok {
            return Some(nested);
        }
        if !self.is_workspace_class(&outer)
            && let Some(key) = self.try_builtin_key(&candidate)
        {
            return Some(key);
        }
        let outer_short = outer.rsplit('.').next().unwrap_or(&outer);
        if builtins()
            .find_type(&format!("{outer_short}.{rest}"))
            .is_some()
        {
            return Some(candidate);
        }
        None
    }

    fn doc_nested_key(&self, outer: &str, rest: &str) -> Option<String> {
        let mut current = outer.to_owned();
        for segment in rest.split('.') {
            current = self
                .doc_nested
                .get(&(current.clone(), segment.to_owned()))?
                .clone();
        }
        Some(current)
    }

    fn enclosing_from_key(package: &str, key: &str) -> Vec<String> {
        let relative = if package.is_empty() {
            key
        } else {
            key.strip_prefix(&format!("{package}.")).unwrap_or(key)
        };
        let parts: Vec<&str> = relative.split('.').collect();
        let mut chain = Vec::new();
        for end in (1..=parts.len()).rev() {
            let joined = parts[..end].join(".");
            if package.is_empty() {
                chain.push(joined);
            } else {
                chain.push(format!("{package}.{joined}"));
            }
        }
        chain
    }

    fn find_nested_in_hierarchy(
        &mut self,
        class_key: &str,
        simple: &str,
        depth: usize,
        visited: &mut HashSet<String>,
    ) -> Option<String> {
        if depth == 0 {
            let key = (class_key.to_owned(), simple.to_owned());
            if let Some(cached) = self.nested_cache.get(&key) {
                return cached.clone();
            }
            let result = self.find_nested_in_hierarchy_inner(class_key, simple, depth, visited);
            self.nested_cache.insert(key, result.clone());
            return result;
        }
        self.find_nested_in_hierarchy_inner(class_key, simple, depth, visited)
    }

    fn find_nested_in_hierarchy_inner(
        &mut self,
        class_key: &str,
        simple: &str,
        depth: usize,
        visited: &mut HashSet<String>,
    ) -> Option<String> {
        if depth > 12 || !visited.insert(class_key.to_owned()) {
            return None;
        }
        if let Some(doc_info) = self.doc_classes.get(class_key) {
            if let Some(found) = doc_info.nested.get(simple) {
                if depth > 0
                    && (self
                        .doc_private_nested
                        .contains(&(class_key.to_owned(), simple.to_owned()))
                        || is_private_type_key(found))
                {
                    return None;
                }
                return Some(found.clone());
            }
        }
        if let Some(key) = self
            .doc_nested
            .get(&(class_key.to_owned(), simple.to_owned()))
        {
            if depth > 0
                && (self
                    .doc_private_nested
                    .contains(&(class_key.to_owned(), simple.to_owned()))
                    || is_private_type_key(key))
            {
                return None;
            }
            return Some(key.clone());
        }
        let candidate = format!("{class_key}.{simple}");
        let workspace_private = is_private_type_key(&candidate)
            || self
                .doc_private_nested
                .contains(&(class_key.to_owned(), simple.to_owned()));
        if workspace_private {
            // A private member type of a superclass is not inherited, and it
            // still hides same-named member types inherited from its own
            // supertypes.
            if depth > 0 {
                return None;
            }
        } else if self.doc_classes.contains_key(&candidate)
            || crate::semantic::resolve_fqn_type(&candidate).is_some()
            || (!self.is_workspace_class(class_key) && self.try_builtin_key(&candidate).is_some())
        {
            return Some(candidate);
        }
        let info = self.class_info(class_key)?;
        if let Some(found) = info.nested.get(simple) {
            return Some(found.clone());
        }
        let mut parents = Vec::new();
        if let Some(superclass) = info.superclass
            && let Some(name) = types::class_name(superclass)
        {
            parents.push(name.to_string());
        }
        for interface in &info.interfaces {
            if let Some(name) = types::class_name(*interface) {
                parents.push(name.to_string());
            }
        }
        for parent in parents {
            if let Some(found) = self.find_nested_in_hierarchy(&parent, simple, depth + 1, visited)
            {
                return Some(found);
            }
        }
        None
    }

    fn is_workspace_class(&self, key: &str) -> bool {
        self.doc_classes.contains_key(key) || crate::semantic::resolve_fqn_type(key).is_some()
    }

    fn find_declared_nested(&mut self, class_key: &str, simple: &str) -> Option<String> {
        if let Some(doc_info) = self.doc_classes.get(class_key)
            && let Some(found) = doc_info.nested.get(simple)
        {
            return Some(found.clone());
        }
        if let Some(found) = self
            .doc_nested
            .get(&(class_key.to_owned(), simple.to_owned()))
        {
            return Some(found.clone());
        }
        let candidate = format!("{class_key}.{simple}");
        let external_nested =
            !self.is_workspace_class(class_key) && self.try_builtin_key(&candidate).is_some();
        if self.doc_classes.contains_key(&candidate)
            || crate::semantic::resolve_fqn_type(&candidate).is_some()
            || external_nested
        {
            return Some(candidate);
        }
        None
    }

    fn resolve_simple(&mut self, written: &str, ctx: &ParseContext) -> Option<String> {
        if let Some((_, key)) = ctx
            .local_classes
            .iter()
            .rev()
            .find(|(name, _)| name == written)
        {
            return Some(key.clone());
        }
        // For each enclosing class, its own members (declared and inherited)
        // are in scope before any name from an enclosing class: a nested type
        // inherited by a class wins over a same-named type of its outer class.
        for enclosing in &ctx.enclosing {
            if enclosing == written || enclosing.rsplit('.').next() == Some(written) {
                return Some(enclosing.clone());
            }
            if let Some(key) = self.find_declared_nested(enclosing, written) {
                return Some(key);
            }
            if let Some(key) =
                self.find_nested_in_hierarchy(enclosing, written, 0, &mut HashSet::new())
            {
                return Some(key);
            }
            let candidate = format!("{enclosing}.{written}");
            if self.doc_classes.contains_key(&candidate) {
                return Some(candidate);
            }
            if let Some((_, _, _, canonical)) =
                crate::semantic::resolve_type_in_scope("", &[], &candidate)
            {
                return Some(canonical);
            }
            if crate::semantic::resolve_fqn_type(&candidate).is_some()
                || crate::foreign::has_type_fqn(&candidate)
            {
                return Some(candidate);
            }
            if !self.is_workspace_class(enclosing)
                && let Some(key) = self.try_builtin_key(&candidate)
            {
                return Some(key);
            }
        }
        if ctx.package == self.doc_package
            && let Some(key) = self.doc_top_level.get(written)
        {
            return Some(key.clone());
        }
        if let Some((_, _, _, canonical)) =
            crate::semantic::resolve_type_in_scope(&ctx.package, &ctx.imports, written)
        {
            return Some(canonical);
        }
        if let Some(key) =
            crate::foreign::resolve_type_in_scope(&ctx.package, &ctx.imports, written)
        {
            return Some(key);
        }
        if ctx.package != self.doc_package
            && let Some(key) = self.doc_top_level.get(written)
        {
            return Some(key.clone());
        }
        for import in ctx.imports.iter() {
            if !import.is_static && !import.is_wildcard && import.simple_name == written {
                if let Some(key) = self.try_builtin_key(&import.path) {
                    return Some(key);
                }
                return None;
            }
        }
        for import in ctx.imports.iter() {
            if import.is_static && !import.is_wildcard && import.simple_name == written {
                if let Some((owner, _)) = import.path.rsplit_once('.') {
                    let owner_key = self.resolve_class_key(owner, ctx);
                    if let Some(key) =
                        self.find_nested_in_hierarchy(&owner_key, written, 0, &mut HashSet::new())
                    {
                        return Some(key);
                    }
                }
                if let Some(key) = self.try_builtin_key(&import.path) {
                    return Some(key);
                }
                if let Some((_, _, _, canonical)) =
                    crate::semantic::resolve_type_in_scope("", &[], &import.path)
                {
                    return Some(canonical);
                }
                if crate::foreign::has_type_fqn(&import.path) {
                    return Some(import.path.clone());
                }
            }
        }
        let mut static_wildcard: Option<String> = None;
        let mut static_ambiguous = false;
        for import in ctx.imports.iter() {
            if !import.is_static || !import.is_wildcard || import.is_module {
                continue;
            }
            let Some(owner) = import.path.strip_suffix(".*") else {
                continue;
            };
            let candidate = format!("{owner}.{written}");
            let resolved = if self.doc_classes.contains_key(&candidate) {
                Some(candidate.clone())
            } else if let Some((_, _, _, canonical)) =
                crate::semantic::resolve_type_in_scope("", &[], &candidate)
            {
                Some(canonical)
            } else if crate::semantic::resolve_fqn_type(&candidate).is_some()
                || crate::foreign::has_type_fqn(&candidate)
            {
                Some(candidate)
            } else if let Some(key) = self.try_builtin_key(&candidate) {
                Some(key)
            } else {
                let owner_key = if let Some((_, _, _, canonical)) =
                    crate::semantic::resolve_type_in_scope("", &[], owner)
                {
                    Some(canonical)
                } else {
                    self.try_builtin_key(owner)
                };
                owner_key.and_then(|owner_key| {
                    self.find_nested_in_hierarchy(&owner_key, written, 0, &mut HashSet::new())
                })
            };
            if let Some(key) = resolved {
                if let Some(existing) = &static_wildcard {
                    if existing != &key {
                        static_ambiguous = true;
                    }
                } else {
                    static_wildcard = Some(key);
                }
            }
        }
        if let Some(key) = static_wildcard
            && !static_ambiguous
        {
            return Some(key);
        }
        for import in ctx.imports.iter() {
            if !import.is_static
                && import.is_wildcard
                && let Some(package) = import.path.strip_suffix(".*")
                && let Some(key) = self.try_builtin_key(&format!("{package}.{written}"))
            {
                return Some(key);
            }
        }
        if !ctx.package.is_empty()
            && let Some(key) = self.try_builtin_key(&format!("{}.{}", ctx.package, written))
        {
            return Some(key);
        }
        let java_lang = format!("java.lang.{written}");
        if crate::semantic::resolve_fqn_type(&java_lang).is_some() {
            return Some(java_lang);
        }
        if let Some(key) = self.try_builtin_key(&java_lang) {
            return Some(key);
        }
        if ctx.origin == ParseOrigin::Classpath
            && let Some(ty) = builtins().find_type(written)
        {
            return Some(builtin_type_key(&ty.package, &ty.name));
        }
        None
    }

    fn try_builtin_key(&self, candidate: &str) -> Option<String> {
        let index = builtins();
        if index.find_external_fqn(candidate).is_some() {
            return Some(candidate.to_owned());
        }
        if let Some(ty) = index.find_fqn(candidate) {
            let key = builtin_type_key(&ty.package, &ty.name);
            if candidate == key || !candidate.contains('.') || key.ends_with(candidate) {
                return Some(key);
            }
            return Some(candidate.to_owned());
        }
        None
    }

    pub fn lookup_builtin(&self, key: &str) -> Option<Arc<crate::builtins::BuiltinType>> {
        let index = builtins();
        if let Some(ty) = index.find_external_fqn(key) {
            return Some(ty);
        }
        if let Some(ty) = index.find_fqn(key) {
            return Some(ty);
        }
        if !key.contains('.')
            && let Some(ty) = index.find_embedded_type(key)
        {
            return Some(ty);
        }
        if !key.contains('.')
            && let Some(ty) = index.cached_external_simple(key)
        {
            return Some(ty);
        }
        None
    }

    pub fn class_info(&mut self, key: &str) -> Option<Arc<ClassInfo>> {
        if let Some(info) = self.doc_classes.get(key) {
            return Some(info.clone());
        }
        if let Some(info) = self.cache.get(key) {
            return Some(info.clone());
        }
        if self.loading.contains(key) {
            return None;
        }
        let workspace = crate::semantic::resolve_fqn_type(key);
        if let Some((uri, model, _)) = &workspace
            && let Some(info) = cached_workspace_class(uri, key, model)
        {
            self.cache.insert(key.to_owned(), info.clone());
            return Some(info);
        }
        if workspace.is_none()
            && let Some(info) = cached_builtin_class(key)
        {
            self.cache.insert(key.to_owned(), info.clone());
            return Some(info);
        }
        self.loading.insert(key.to_owned());
        let info = if let Some((uri, model, index)) = workspace {
            let built = self.build_workspace_class(key, &uri, &model, index);
            if let Some(info) = &built {
                store_workspace_class(&uri, key, Arc::new(info.clone()), model.clone());
            }
            built
        } else if let Some(ty) = self.lookup_builtin(key) {
            let built = self.build_builtin_class(key, &ty);
            if let Some(info) = &built {
                store_builtin_class(key, Arc::new(info.clone()));
            }
            built
        } else {
            None
        };
        self.loading.remove(key);
        let info = info?;
        let arc = Arc::new(info);
        self.cache.insert(key.to_owned(), arc.clone());
        Some(arc)
    }

    fn build_workspace_class(
        &mut self,
        key: &str,
        uri: &str,
        model: &Arc<SemanticModel>,
        index: usize,
    ) -> Option<ClassInfo> {
        let ty = model.types.get(index)?;
        let mut ctx =
            ParseContext::new(&model.package, &model.import_decls, ParseOrigin::Workspace);
        ctx.enclosing = Self::enclosing_from_key(&model.package, key);
        let mut vars_scope: HashMap<String, TypeId> = HashMap::new();
        // A non-static nested class inherits the type variables of its
        // enclosing classes, so supertype and member signatures in the closed
        // workspace model must resolve them instead of treating `R`/`C`/`V` as
        // class names. Keep fresh bounded variables marked as enclosing
        // context: their erasure is accurate, while call checks stay
        // conservative because the owner's type arguments are not attached to
        // the nested class here.
        if !ty.is_static_type {
            let mut outer_params: Vec<(String, TypeParam)> = Vec::new();
            for outer_key in Self::enclosing_from_key(&model.package, key)
                .into_iter()
                .skip(1)
            {
                let Some(outer_info) = self.class_info(&outer_key) else {
                    break;
                };
                for param in &outer_info.type_params {
                    outer_params.push((param.name.clone(), param.clone()));
                }
                let outer_is_static = crate::semantic::resolve_fqn_type(&outer_key)
                    .and_then(|(_, outer_model, outer_index)| {
                        outer_model
                            .types
                            .get(outer_index)
                            .map(|outer_ty| outer_ty.is_static_type)
                    })
                    .unwrap_or(true);
                if outer_is_static {
                    break;
                }
            }
            let mut outer_subst = Subst::new();
            let mut fresh_vars = Vec::with_capacity(outer_params.len());
            for (name, param) in outer_params {
                let var = types::alloc_enclosing_var(&name);
                outer_subst.insert(param.var, types::var_type(var));
                fresh_vars.push((name, param.bounds, var));
            }
            for (name, bounds, var) in fresh_vars {
                let resolved_bounds: Vec<TypeId> = bounds
                    .iter()
                    .map(|&bound| types::substitute(bound, &outer_subst))
                    .collect();
                types::set_var_bounds(var, resolved_bounds);
                vars_scope
                    .entry(name)
                    .or_insert_with(|| types::var_type(var));
            }
        }
        let mut type_params = Vec::new();
        for name in &ty.type_params {
            let var = types::alloc_var(name);
            vars_scope.insert(name.clone(), types::var_type(var));
            type_params.push(TypeParam {
                var,
                name: name.clone(),
                bounds: Vec::new(),
            });
        }
        for index in 0..type_params.len() {
            let bounds_text = ty.type_param_bounds.get(index).cloned().unwrap_or_default();
            let bounds: Vec<TypeId> = bounds_text
                .iter()
                .map(|text| self.parse_type_string(text, &ctx, &vars_scope))
                .collect();
            types::set_var_bounds(type_params[index].var, bounds.clone());
            type_params[index].bounds = bounds;
        }
        let class_self = types::class(
            key,
            type_params.iter().map(|p| types::var_type(p.var)).collect(),
        );
        let is_interface = matches!(ty.kind, SymbolKind::Interface);
        let mut superclass = None;
        let mut interfaces = Vec::new();
        for (index, super_text) in ty.supertypes_full.iter().enumerate() {
            let parsed = self.parse_type_string(super_text, &ctx, &vars_scope);
            if index == 0 && !is_interface {
                let is_super_interface = types::class_name(parsed)
                    .and_then(|name| self.class_info(&name))
                    .is_some_and(|info| info.kind == SymbolKind::Interface);
                if is_super_interface {
                    interfaces.push(parsed);
                } else {
                    superclass = Some(parsed);
                }
            } else {
                interfaces.push(parsed);
            }
        }
        if !is_interface && superclass.is_none() && key != "java.lang.Object" {
            superclass = Some(self.resolve_class_type("Object", Vec::new(), &ctx));
        }
        // Expose the supertypes while member signatures are being resolved so
        // inherited nested types (for example `Listener` from `Service`) resolve
        // in the same way as javac.
        let provisional = ClassInfo {
            key: key.to_owned(),
            name: ty.name.clone(),
            package: model.package.clone(),
            kind: ty.kind,
            type_params: type_params.clone(),
            superclass,
            interfaces: interfaces.clone(),
            members: Vec::new(),
            nested: HashMap::new(),
            inner_nested: HashSet::new(),
            source_uri: uri.to_owned(),
            origin: MemberOrigin::Workspace,
            name_span: Some((ty.name_start, ty.name_end)),
            is_final: ty.is_final,
            is_abstract: ty.is_abstract,
            is_sealed: ty.is_sealed,
            is_non_sealed: ty.is_non_sealed,
            permits: Vec::new(),
        };
        self.cache
            .insert(key.to_owned(), Arc::new(provisional.clone()));
        let mut members = Vec::new();
        for member in &ty.members {
            if let Some(mut info) =
                self.build_model_member(key, uri, member, class_self, &ctx, &type_params)
            {
                if is_interface && info.is_field() {
                    info.is_static = true;
                    info.is_final = true;
                    info.visibility = Visibility::Public;
                }
                members.push(info);
            }
        }
        if ty.kind == SymbolKind::Enum && !members.iter().any(|m| m.name == "values") {
            let array_self = types::array(class_self);
            members.push(MemberInfo {
                name: "values".to_owned(),
                kind: SymbolKind::Method,
                is_static: true,
                is_final: false,
                visibility: Visibility::Public,
                is_abstract: false,
                is_default: false,
                is_deprecated: false,
                is_varargs: false,
                type_params: Vec::new(),
                params: Vec::new(),
                param_names: Vec::new(),
                return_type: array_self,
                erased_sig: "values()".to_owned(),
                name_span: None,
                source_uri: String::new(),
                origin: MemberOrigin::Workspace,
                owner_key: key.to_owned(),
                throws: Vec::new(),
            });
            members.push(MemberInfo {
                name: "valueOf".to_owned(),
                kind: SymbolKind::Method,
                is_static: true,
                is_final: false,
                visibility: Visibility::Public,
                is_abstract: false,
                is_default: false,
                is_deprecated: false,
                is_varargs: false,
                type_params: Vec::new(),
                params: vec![types::string_type()],
                param_names: vec!["name".to_owned()],
                return_type: class_self,
                erased_sig: "valueOf(java.lang.String)".to_owned(),
                name_span: None,
                source_uri: String::new(),
                origin: MemberOrigin::Workspace,
                owner_key: key.to_owned(),
                throws: Vec::new(),
            });
        }
        if ty.kind == SymbolKind::Class && !members.iter().any(|member| member.is_constructor()) {
            let name = key.rsplit('.').next().unwrap_or(key).to_owned();
            members.push(MemberInfo {
                name: name.clone(),
                kind: SymbolKind::Constructor,
                is_static: false,
                is_final: false,
                visibility: Visibility::Public,
                is_abstract: false,
                is_default: false,
                is_deprecated: false,
                is_varargs: false,
                type_params: Vec::new(),
                params: Vec::new(),
                param_names: Vec::new(),
                return_type: class_self,
                erased_sig: format!("{name}()"),
                name_span: None,
                source_uri: uri.to_owned(),
                origin: MemberOrigin::Workspace,
                owner_key: key.to_owned(),
                throws: Vec::new(),
            });
        }
        Some(ClassInfo {
            key: key.to_owned(),
            name: ty.name.clone(),
            package: model.package.clone(),
            kind: ty.kind,
            type_params,
            superclass,
            interfaces,
            members,
            nested: HashMap::new(),
            inner_nested: HashSet::new(),
            source_uri: uri.to_owned(),
            origin: MemberOrigin::Workspace,
            name_span: Some((ty.name_start, ty.name_end)),
            is_final: ty.is_final,
            is_abstract: ty.is_abstract,
            is_sealed: ty.is_sealed,
            is_non_sealed: ty.is_non_sealed,
            permits: Vec::new(),
        })
    }

    fn build_model_member(
        &mut self,
        owner_key: &str,
        uri: &str,
        member: &crate::model::MemberType,
        class_self: TypeId,
        ctx: &ParseContext,
        class_params: &[TypeParam],
    ) -> Option<MemberInfo> {
        let mut scope: HashMap<String, TypeId> = HashMap::new();
        for param in class_params {
            scope.insert(param.name.clone(), types::var_type(param.var));
        }
        if matches!(member.kind, SymbolKind::Field | SymbolKind::Enum) {
            let display = if member.type_display.is_empty() {
                &member.type_name
            } else {
                &member.type_display
            };
            let field_type = self.parse_type_string(display, ctx, &scope);
            let erased_sig = types::erased_signature(&member.name, &[]);
            return Some(MemberInfo {
                name: member.name.clone(),
                kind: member.kind,
                is_static: member.is_static,
                is_final: member.is_final,
                visibility: visibility_of(member),
                is_abstract: false,
                is_default: false,
                is_deprecated: false,
                is_varargs: false,
                type_params: Vec::new(),
                params: Vec::new(),
                param_names: Vec::new(),
                return_type: field_type,
                erased_sig,
                name_span: Some((member.name_start, member.name_end)),
                source_uri: uri.to_owned(),
                origin: MemberOrigin::Workspace,
                owner_key: owner_key.to_owned(),
                throws: Vec::new(),
            });
        }
        self.build_member_common(
            owner_key,
            uri,
            member,
            class_self,
            ctx,
            &mut scope,
            MemberOrigin::Workspace,
        )
    }

    fn build_builtin_class(
        &mut self,
        key: &str,
        ty: &crate::builtins::BuiltinType,
    ) -> Option<ClassInfo> {
        let mut ctx = ParseContext::new(&ty.package, &[], ParseOrigin::Classpath);
        ctx.enclosing = Self::enclosing_from_key(&ty.package, key);
        let mut vars_scope: HashMap<String, TypeId> = HashMap::new();
        let mut type_params = Vec::new();
        for name in &ty.type_params {
            let var = types::alloc_var(name);
            vars_scope.insert(name.clone(), types::var_type(var));
            type_params.push(TypeParam {
                var,
                name: name.clone(),
                bounds: Vec::new(),
            });
        }
        for index in 0..type_params.len() {
            let bounds_text = ty
                .type_param_bounds_qualified
                .get(index)
                .or_else(|| ty.type_param_bounds.get(index))
                .cloned()
                .unwrap_or_default();
            let bounds: Vec<TypeId> = bounds_text
                .iter()
                .map(|text| self.parse_type_string(text, &ctx, &vars_scope))
                .collect();
            types::set_var_bounds(type_params[index].var, bounds.clone());
            type_params[index].bounds = bounds;
        }
        let class_self = types::class(
            key,
            type_params.iter().map(|p| types::var_type(p.var)).collect(),
        );
        let is_interface = matches!(ty.kind, SymbolKind::Interface);
        let mut superclass = None;
        let mut interfaces = Vec::new();
        for (index, super_text) in ty.supertypes_qualified.iter().enumerate() {
            if is_interface
                && crate::model::split_type_display(super_text)
                    .0
                    .rsplit('.')
                    .next()
                    == Some("Object")
            {
                continue;
            }
            let parsed = self.parse_type_string(super_text, &ctx, &vars_scope);
            if index == 0 && !is_interface {
                superclass = Some(parsed);
            } else {
                interfaces.push(parsed);
            }
        }
        if !is_interface && superclass.is_none() && key != "java.lang.Object" {
            superclass = Some(self.resolve_class_type("Object", Vec::new(), &ctx));
        }
        let mut members = Vec::new();
        for member in &ty.members {
            let info = if matches!(member.kind, SymbolKind::Field | SymbolKind::Enum) {
                let display = if member.type_display.is_empty() {
                    &member.type_name
                } else {
                    &member.type_display
                };
                let field_text = member
                    .qualified_detail
                    .as_deref()
                    .and_then(|detail| detail.strip_suffix(&format!(" {}", member.name)))
                    .unwrap_or(display);
                let field_type = self.parse_type_string(field_text, &ctx, &vars_scope);
                let erased_sig = types::erased_signature(&member.name, &[]);
                Some(MemberInfo {
                    name: member.name.clone(),
                    kind: member.kind,
                    is_static: member.is_static,
                    is_final: member.is_final,
                    visibility: visibility_of(member),
                    is_abstract: false,
                    is_default: false,
                    is_deprecated: false,
                    is_varargs: false,
                    type_params: Vec::new(),
                    params: Vec::new(),
                    param_names: Vec::new(),
                    return_type: field_type,
                    erased_sig,
                    name_span: None,
                    source_uri: key.to_owned(),
                    origin: MemberOrigin::Builtin,
                    owner_key: key.to_owned(),
                    throws: Vec::new(),
                })
            } else {
                let mut scope = vars_scope.clone();
                self.build_member_common(
                    key,
                    key,
                    member,
                    class_self,
                    &ctx,
                    &mut scope,
                    MemberOrigin::Builtin,
                )
            };
            if let Some(info) = info {
                members.push(info);
            }
        }
        if ty.kind == SymbolKind::Enum && !members.iter().any(|m| m.name == "values") {
            let array_self = types::array(class_self);
            members.push(MemberInfo {
                name: "values".to_owned(),
                kind: SymbolKind::Method,
                is_static: true,
                is_final: false,
                visibility: Visibility::Public,
                is_abstract: false,
                is_default: false,
                is_deprecated: false,
                is_varargs: false,
                type_params: Vec::new(),
                params: Vec::new(),
                param_names: Vec::new(),
                return_type: array_self,
                erased_sig: "values()".to_owned(),
                name_span: None,
                source_uri: String::new(),
                origin: MemberOrigin::Workspace,
                owner_key: key.to_owned(),
                throws: Vec::new(),
            });
            members.push(MemberInfo {
                name: "valueOf".to_owned(),
                kind: SymbolKind::Method,
                is_static: true,
                is_final: false,
                visibility: Visibility::Public,
                is_abstract: false,
                is_default: false,
                is_deprecated: false,
                is_varargs: false,
                type_params: Vec::new(),
                params: vec![types::string_type()],
                param_names: vec!["name".to_owned()],
                return_type: class_self,
                erased_sig: "valueOf(java.lang.String)".to_owned(),
                name_span: None,
                source_uri: String::new(),
                origin: MemberOrigin::Workspace,
                owner_key: key.to_owned(),
                throws: Vec::new(),
            });
        }
        if ty.kind == SymbolKind::Class && !members.iter().any(|member| member.is_constructor()) {
            let name = ty.name.clone();
            members.push(MemberInfo {
                name: name.clone(),
                kind: SymbolKind::Constructor,
                is_static: false,
                is_final: false,
                visibility: Visibility::Public,
                is_abstract: false,
                is_default: false,
                is_deprecated: false,
                is_varargs: false,
                type_params: Vec::new(),
                params: Vec::new(),
                param_names: Vec::new(),
                return_type: class_self,
                erased_sig: format!("{name}()"),
                name_span: None,
                source_uri: key.to_owned(),
                origin: MemberOrigin::Builtin,
                owner_key: key.to_owned(),
                throws: Vec::new(),
            });
        }
        Some(ClassInfo {
            key: key.to_owned(),
            name: ty.name.clone(),
            package: ty.package.clone(),
            kind: ty.kind,
            type_params,
            superclass,
            interfaces,
            members,
            nested: HashMap::new(),
            inner_nested: HashSet::new(),
            source_uri: key.to_owned(),
            origin: MemberOrigin::Builtin,
            name_span: None,
            is_final: ty.is_final,
            is_abstract: ty.is_abstract,
            is_sealed: ty.is_sealed,
            is_non_sealed: ty.is_non_sealed,
            permits: ty.permits.clone(),
        })
    }

    fn build_member_common(
        &mut self,
        owner_key: &str,
        source_uri: &str,
        member: &crate::model::MemberType,
        class_self: TypeId,
        ctx: &ParseContext,
        scope: &mut HashMap<String, TypeId>,
        origin: MemberOrigin,
    ) -> Option<MemberInfo> {
        let raw_detail = member.qualified_detail.as_deref().unwrap_or(&member.detail);
        let (ret_text, params_text) = split_detail(raw_detail, &member.name);
        let mut method_params = Vec::new();
        for (index, name) in member.type_params.iter().enumerate() {
            let var = types::alloc_var(name);
            scope.insert(name.clone(), types::var_type(var));
            let bounds_text = member
                .type_param_bounds
                .get(index)
                .cloned()
                .unwrap_or_default();
            let bounds: Vec<TypeId> = bounds_text
                .iter()
                .map(|text| self.parse_type_string(text, ctx, scope))
                .collect();
            types::set_var_bounds(var, bounds.clone());
            method_params.push(TypeParam {
                var,
                name: name.clone(),
                bounds,
            });
        }
        let return_type = if member.kind == SymbolKind::Constructor {
            class_self
        } else {
            self.parse_type_string(&ret_text, ctx, scope)
        };
        let raw_params = split_params_text(&params_text);
        let mut params = Vec::new();
        let mut param_names: Vec<String> = Vec::new();
        let mut is_varargs = false;
        for raw in raw_params {
            let (type_text, name) = split_param_text(&raw);
            let trimmed = type_text.trim();
            let type_text = if let Some(stripped) = trimmed.strip_suffix("...") {
                is_varargs = true;
                format!("{}[]", stripped.trim())
            } else {
                trimmed.to_owned()
            };
            let parsed = self.parse_type_string(&type_text, ctx, scope);
            params.push(parsed);
            param_names.push(name.unwrap_or_else(|| format!("arg{}", params.len() - 1)));
        }
        let uses_placeholder_names = param_names.iter().all(|name| name.starts_with("arg"));
        if uses_placeholder_names && !param_names.is_empty() && origin == MemberOrigin::Builtin {
            let owner_simple = owner_key.rsplit('.').next().unwrap_or(owner_key);
            if let Some(embedded) = builtins()
                .types()
                .find(|ty| ty.name == owner_simple && ty.package == ctx.package)
            {
                for candidate in &embedded.members {
                    if candidate.name != member.name || candidate.kind != member.kind {
                        continue;
                    }
                    let (_, embedded_params) = split_detail(&candidate.detail, &candidate.name);
                    let raw = split_params_text(&embedded_params);
                    if raw.len() == param_names.len()
                        && raw.iter().all(|param| split_param_text(param).1.is_some())
                        && raw.iter().zip(params.iter()).all(|(param, &actual)| {
                            let (expected, _) = split_param_text(param);
                            let left: String = types::render_type(actual)
                                .chars()
                                .filter(|ch| !ch.is_whitespace())
                                .collect();
                            let right: String =
                                expected.chars().filter(|ch| !ch.is_whitespace()).collect();
                            left == right || left.rsplit('.').next() == right.rsplit('.').next()
                        })
                    {
                        param_names = raw
                            .iter()
                            .filter_map(|param| split_param_text(param).1)
                            .collect();
                        break;
                    }
                }
            }
        }
        let erased_sig = types::erased_signature(&member.name, &params);
        let (name_span, source) = match origin {
            MemberOrigin::Workspace => (
                Some((member.name_start, member.name_end)),
                source_uri.to_owned(),
            ),
            _ => (None, source_uri.to_owned()),
        };
        let throws: Vec<TypeId> = member
            .throws
            .iter()
            .map(|text| self.parse_type_string(text, ctx, scope))
            .collect();
        Some(MemberInfo {
            name: member.name.clone(),
            kind: member.kind,
            is_static: member.is_static,
            is_final: false,
            visibility: visibility_of(member),
            is_abstract: member.is_abstract,
            is_default: member.is_default,
            is_deprecated: member.is_deprecated,
            is_varargs,
            type_params: method_params,
            params,
            param_names,
            return_type,
            erased_sig,
            name_span,
            source_uri: source,
            origin,
            owner_key: owner_key.to_owned(),
            throws,
        })
    }

    pub fn parse_type_string(
        &mut self,
        text: &str,
        ctx: &ParseContext,
        vars: &HashMap<String, TypeId>,
    ) -> TypeId {
        let text = text.trim();
        if text.is_empty() {
            return types::unknown();
        }
        let mut resolve_var = |name: &str| vars.get(name).copied();
        let mut class_cache: HashMap<String, TypeId> = HashMap::new();
        let mut resolve_class = |name: &str, enclosing: bool| -> TypeId {
            let key = if enclosing && name.contains('.') {
                let key = self.resolve_class_key(name, ctx);
                // A dotted prefix is only an enclosing type when it really
                // names a type; `java.util` in `java.util.Set<T>` is a package
                // prefix.
                if !self.class_exists(&key) {
                    return types::unknown();
                }
                key
            } else {
                if let Some(&cached) = class_cache.get(name) {
                    return cached;
                }
                self.resolve_class_key(name, ctx)
            };
            let ty = types::class(&key, Vec::new());
            class_cache.insert(name.to_owned(), ty);
            ty
        };
        types::parse_type(text, &mut resolve_var, &mut resolve_class)
    }

    /// Capture conversion with class type-parameter bounds (JLS 5.1.10).
    fn capture_for_lookup(&mut self, ty_id: TypeId) -> TypeId {
        match types::get(ty_id) {
            types::Ty::Class(class_ty) => {
                if !class_ty
                    .args
                    .iter()
                    .any(|&arg| matches!(types::get(arg), types::Ty::Wildcard { .. }))
                {
                    return ty_id;
                }
                let Some(info) = self.class_info(&class_ty.name) else {
                    return ty_id;
                };
                let mut captured_args = class_ty.args.clone();
                let mut captured_vars: Vec<(usize, TypeVarId)> = Vec::new();
                for (index, &arg) in class_ty.args.iter().enumerate() {
                    if matches!(types::get(arg), types::Ty::Wildcard { .. })
                        && let Some(param) = info.type_params.get(index)
                    {
                        let var = types::alloc_var("capture");
                        types::set_var_capture_origin(var, arg);
                        captured_args[index] = types::var_type(var);
                        captured_vars.push((index, var));
                        let _ = param;
                    }
                }
                let mut subst = Subst::new();
                for (index, param) in info.type_params.iter().enumerate() {
                    if let Some(&arg) = captured_args.get(index) {
                        subst.insert(param.var, arg);
                    }
                }
                for (index, var) in captured_vars {
                    let arg = class_ty.args[index];
                    let param = info.type_params.get(index);
                    let mut upper = Vec::new();
                    let mut lower = Vec::new();
                    match types::get(arg) {
                        types::Ty::Wildcard {
                            kind: WildKind::Extends,
                            bound: Some(bound),
                        } => upper.push(bound),
                        types::Ty::Wildcard {
                            kind: WildKind::Extends,
                            bound: None,
                        } => {
                            if let Some(param) = param {
                                for &bound in &param.bounds {
                                    upper.push(types::substitute(bound, &subst));
                                }
                            }
                        }
                        types::Ty::Wildcard {
                            kind: WildKind::Super,
                            bound,
                        } => {
                            if let Some(param) = param {
                                for &bound in &param.bounds {
                                    upper.push(types::substitute(bound, &subst));
                                }
                            }
                            if let Some(bound) = bound {
                                lower.push(bound);
                            }
                        }
                        types::Ty::Wildcard {
                            kind: WildKind::Unbounded,
                            ..
                        } => {
                            if let Some(param) = param {
                                for &bound in &param.bounds {
                                    upper.push(types::substitute(bound, &subst));
                                }
                            }
                        }
                        _ => {}
                    }
                    if upper.is_empty() {
                        upper.push(types::root_object());
                    }
                    types::set_var_bounds(var, upper);
                    if !lower.is_empty() {
                        types::set_var_lower(var, lower);
                    }
                }
                types::class_with_enclosing(&class_ty.name, captured_args, class_ty.enclosing)
            }
            types::Ty::Array(element) => {
                let captured = self.capture_for_lookup(element);
                if captured == element {
                    ty_id
                } else {
                    types::array(captured)
                }
            }
            _ => ty_id,
        }
    }

    pub fn find_members(&mut self, receiver: TypeId, name: &str) -> Vec<ResolvedMember> {
        let cacheable =
            !matches!(types::get(receiver), types::Ty::Var(var) if types::is_inference_var(var));
        if cacheable
            && let Some(found) = self
                .member_cache
                .get(&receiver)
                .and_then(|by_name| by_name.get(name))
        {
            return found.clone();
        }
        let receiver = self.capture_for_lookup(receiver);
        let mut out = Vec::new();
        let mut seen_sigs: HashSet<String> = HashSet::new();
        let mut visited_classes: HashSet<String> = HashSet::new();
        let mut visited_types: HashSet<TypeId> = HashSet::new();
        let mut queue: VecDeque<(TypeId, bool)> = VecDeque::new();
        queue.push_back((receiver, true));
        while let Some((current, is_root)) = queue.pop_front() {
            if !visited_types.insert(current) {
                continue;
            }
            let Some(current_class) = types::class_of(current) else {
                match types::get(current) {
                    types::Ty::Array(_) => {
                        if name == "length" {
                            out.push(self.array_length_member());
                        }
                        if name == "clone" {
                            out.push(self.array_clone_member(current));
                            seen_sigs.insert("m:clone()".to_owned());
                        }
                        queue.push_back((types::root_object(), false));
                    }
                    types::Ty::Var(var) => {
                        if types::is_inference_var(var) {
                            for lower in types::var_lower(var) {
                                if !types::contains_var(lower, var) && !types::is_null(lower) {
                                    queue.push_back((lower, false));
                                }
                            }
                        }
                        for bound in types::var_bounds(var) {
                            queue.push_back((bound, false));
                        }
                    }
                    types::Ty::Wildcard { bound, .. } => {
                        if let Some(bound) = bound {
                            queue.push_back((bound, false));
                        }
                    }
                    types::Ty::Intersection(parts) => {
                        for part in parts {
                            queue.push_back((part, false));
                        }
                    }
                    _ => {}
                }
                continue;
            };
            let current_key = current_class.name.to_string();
            if !visited_classes.insert(current_key.clone()) {
                continue;
            }
            let Some(current_info) = self.class_info(&current_key) else {
                continue;
            };
            let subst = current_info.type_vars_subst(&current_class.args);
            for member in &current_info.members {
                if member.name != name {
                    continue;
                }
                if member.visibility.is_private() && !is_root {
                    continue;
                }
                if current_info.kind == SymbolKind::Interface
                    && !is_root
                    && member.is_static
                    && !member.is_field()
                {
                    continue;
                }
                let key_sig = if member.is_field() {
                    format!("f:{}", member.name)
                } else {
                    format!("m:{}", member.erased_sig)
                };
                if seen_sigs.insert(key_sig) {
                    out.push(ResolvedMember::new(
                        member.clone(),
                        current_info.key.clone(),
                        current_info.package.clone(),
                        current_info.kind,
                        subst.clone(),
                    ));
                }
            }
            if current_info.kind != SymbolKind::Interface && current_key != "java.lang.Object" {
                if let Some(superclass) = current_info.superclass {
                    queue.push_back((types::substitute(superclass, &subst), false));
                }
            }
            for &interface in &current_info.interfaces {
                queue.push_back((types::substitute(interface, &subst), false));
            }
            if current_info.kind == SymbolKind::Interface && current_key != "java.lang.Object" {
                queue.push_back((types::root_object(), false));
            }
        }
        if cacheable {
            self.member_cache
                .entry(receiver)
                .or_default()
                .insert(name.to_owned(), out.clone());
        }
        out
    }

    fn array_clone_member(&self, array_ty: TypeId) -> ResolvedMember {
        let member = MemberInfo {
            name: "clone".to_owned(),
            kind: SymbolKind::Method,
            is_static: false,
            is_final: false,
            visibility: Visibility::Public,
            is_abstract: false,
            is_default: false,
            is_deprecated: false,
            is_varargs: false,
            type_params: Vec::new(),
            params: Vec::new(),
            param_names: Vec::new(),
            return_type: array_ty,
            erased_sig: "clone()".to_owned(),
            name_span: None,
            source_uri: String::new(),
            origin: MemberOrigin::Builtin,
            owner_key: "Array".to_owned(),
            throws: Vec::new(),
        };
        ResolvedMember::new(
            member,
            "Array".to_owned(),
            String::new(),
            SymbolKind::Class,
            Subst::new(),
        )
    }

    fn array_length_member(&self) -> ResolvedMember {
        let member = MemberInfo {
            name: "length".to_owned(),
            kind: SymbolKind::Field,
            is_static: false,
            is_final: true,
            visibility: Visibility::Public,
            is_abstract: false,
            is_default: false,
            is_deprecated: false,
            is_varargs: false,
            type_params: Vec::new(),
            params: Vec::new(),
            param_names: Vec::new(),
            return_type: types::prim(Prim::Int),
            erased_sig: "length()".to_owned(),
            name_span: None,
            source_uri: String::new(),
            origin: MemberOrigin::Builtin,
            owner_key: "array".to_owned(),
            throws: Vec::new(),
        };
        ResolvedMember::new(
            member,
            "array".to_owned(),
            String::new(),
            SymbolKind::Field,
            Subst::new(),
        )
    }

    pub fn class_exists(&mut self, key: &str) -> bool {
        if key.is_empty() {
            return false;
        }
        if self.doc_classes.contains_key(key) || self.cache.contains_key(key) {
            return true;
        }
        if crate::semantic::resolve_fqn_type(key).is_some() || crate::foreign::has_type_fqn(key) {
            return true;
        }
        self.lookup_builtin(key).is_some()
    }

    pub fn all_members(&mut self, receiver: TypeId) -> Vec<ResolvedMember> {
        let cacheable =
            !matches!(types::get(receiver), types::Ty::Var(var) if types::is_inference_var(var));
        if cacheable && let Some(found) = self.all_members_cache.get(&receiver) {
            return found.clone();
        }
        let cache_key = receiver;
        let receiver = self.capture_for_lookup(receiver);
        let mut out = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut visited_classes: HashSet<String> = HashSet::new();
        let mut visited_types: HashSet<TypeId> = HashSet::new();
        let mut queue: VecDeque<TypeId> = VecDeque::new();
        queue.push_back(receiver);
        while let Some(current) = queue.pop_front() {
            if !visited_types.insert(current) {
                continue;
            }
            let Some(current_class) = types::class_of(current) else {
                match types::get(current) {
                    types::Ty::Array(_) => {
                        let member = self.array_length_member();
                        if seen.insert(format!("f:{}", member.member.name)) {
                            out.push(member);
                        }
                        queue.push_back(types::root_object());
                    }
                    types::Ty::Var(var) => {
                        if types::is_inference_var(var) {
                            for lower in types::var_lower(var) {
                                if !types::contains_var(lower, var) && !types::is_null(lower) {
                                    queue.push_back(lower);
                                }
                            }
                        }
                        for bound in types::var_bounds(var) {
                            queue.push_back(bound);
                        }
                    }
                    types::Ty::Wildcard { bound, .. } => {
                        if let Some(bound) = bound {
                            queue.push_back(bound);
                        }
                    }
                    types::Ty::Intersection(parts) => {
                        for part in parts {
                            queue.push_back(part);
                        }
                    }
                    _ => {}
                }
                continue;
            };
            let key = current_class.name.to_string();
            if !visited_classes.insert(key.clone()) {
                continue;
            }
            let Some(info) = self.class_info(&key) else {
                continue;
            };
            let subst = info.type_vars_subst(&current_class.args);
            for member in &info.members {
                let member_key = if member.is_field() {
                    format!("f:{}", member.name)
                } else {
                    format!("m:{}", member.erased_sig)
                };
                if seen.insert(member_key) {
                    out.push(ResolvedMember::new(
                        member.clone(),
                        info.key.clone(),
                        info.package.clone(),
                        info.kind,
                        subst.clone(),
                    ));
                }
            }
            if info.kind != SymbolKind::Interface && key != "java.lang.Object" {
                if let Some(superclass) = info.superclass {
                    queue.push_back(types::substitute(superclass, &subst));
                }
            }
            for &interface in &info.interfaces {
                queue.push_back(types::substitute(interface, &subst));
            }
            if info.kind == SymbolKind::Interface && key != "java.lang.Object" {
                queue.push_back(types::root_object());
            }
        }
        if cacheable {
            self.all_members_cache.insert(cache_key, out.clone());
        }
        out
    }

    pub fn find_field(&mut self, receiver: TypeId, name: &str) -> Option<ResolvedMember> {
        self.find_members(receiver, name)
            .into_iter()
            .find(|member| member.member.is_field())
    }

    pub fn supertype_closure(&mut self, ty: TypeId) -> Vec<TypeId> {
        let cacheable =
            !matches!(types::get(ty), types::Ty::Var(var) if types::is_inference_var(var));
        if cacheable && let Some(found) = self.closure_cache.get(&ty) {
            return found.clone();
        }
        let mut out = Vec::new();
        let mut visited: HashSet<TypeId> = HashSet::new();
        let mut queue: VecDeque<TypeId> = VecDeque::new();
        queue.push_back(ty);
        let mut steps = 0usize;
        while let Some(current) = queue.pop_front() {
            steps += 1;
            if steps > 256 || !visited.insert(current) {
                continue;
            }
            out.push(current);
            match types::get(current) {
                types::Ty::Array(_) => {
                    out.push(types::root_object());
                    out.push(types::class("java.lang.Cloneable", Vec::new()));
                    out.push(types::class("java.io.Serializable", Vec::new()));
                }
                types::Ty::Class(class_ty) => {
                    if let Some(info) = self.class_info(&class_ty.name) {
                        let subst = info.type_vars_subst(&class_ty.args);
                        if let Some(superclass) = info.superclass {
                            queue.push_back(types::substitute(superclass, &subst));
                        }
                        for interface in &info.interfaces {
                            queue.push_back(types::substitute(*interface, &subst));
                        }
                        if info.key != "java.lang.Object"
                            && (info.kind == SymbolKind::Interface || info.superclass.is_none())
                        {
                            queue.push_back(types::root_object());
                        }
                    } else {
                        queue.push_back(types::root_object());
                    }
                }
                types::Ty::Var(var) => {
                    if types::is_inference_var(var) {
                        for lower in types::var_lower(var) {
                            if !types::contains_var(lower, var) && !types::is_null(lower) {
                                queue.push_back(lower);
                            }
                        }
                    }
                    for bound in types::var_bounds(var) {
                        queue.push_back(bound);
                    }
                }
                types::Ty::Wildcard { bound, .. } => {
                    if let Some(bound) = bound {
                        queue.push_back(bound);
                    }
                }
                types::Ty::Intersection(parts) => {
                    for part in parts {
                        queue.push_back(part);
                    }
                }
                _ => {}
            }
        }
        if cacheable {
            self.closure_cache.insert(ty, out.clone());
        }
        out
    }

    pub fn is_subtype(&mut self, from: TypeId, to: TypeId) -> bool {
        self.is_subtype_depth(from, to, 0, &mut HashSet::new())
    }

    fn is_subtype_depth(
        &mut self,
        from: TypeId,
        to: TypeId,
        depth: usize,
        seen: &mut HashSet<(TypeId, TypeId)>,
    ) -> bool {
        if depth > 32 || from == to {
            return true;
        }
        if !seen.insert((from, to)) {
            return true;
        }
        if types::is_unknown(from) || types::is_unknown(to) {
            return true;
        }
        if types::is_null(from) {
            return !types::is_primitive(to) && !types::is_void(to);
        }
        if types::is_null(to) {
            return false;
        }
        match (types::get(from), types::get(to)) {
            (types::Ty::Prim(a), types::Ty::Prim(b)) => a.widens_to(b),
            (types::Ty::Prim(_), _) | (_, types::Ty::Prim(_)) => false,
            (_, types::Ty::Intersection(parts)) => parts
                .iter()
                .all(|&part| self.is_subtype_depth(from, part, depth + 1, seen)),
            (types::Ty::Intersection(parts), _) => parts
                .iter()
                .any(|&part| self.is_subtype_depth(part, to, depth + 1, seen)),
            (types::Ty::Var(var), _) => {
                if let types::Ty::Var(other) = types::get(to) {
                    if var == other {
                        return true;
                    }
                    if var_is_unbounded(var) && var_is_unbounded(other) {
                        return true;
                    }
                }
                types::var_bounds(var)
                    .iter()
                    .any(|&bound| self.is_subtype_depth(bound, to, depth + 1, seen))
                    || types::class_name(to).is_some_and(|name| &*name == "java.lang.Object")
            }
            (_, types::Ty::Var(var)) => types::var_lower(var)
                .iter()
                .any(|&lower| self.is_subtype_depth(from, lower, depth + 1, seen)),
            (_, types::Ty::Wildcard { kind, bound }) => match (kind, bound) {
                (WildKind::Unbounded, _) => true,
                (WildKind::Extends, Some(bound)) => {
                    self.is_subtype_depth(from, bound, depth + 1, seen)
                }
                _ => true,
            },
            (types::Ty::Array(from_elem), types::Ty::Array(to_elem)) => {
                if types::is_primitive(from_elem) || types::is_primitive(to_elem) {
                    from_elem == to_elem
                } else {
                    self.is_subtype_depth(from_elem, to_elem, depth + 1, seen)
                }
            }
            (types::Ty::Array(_), types::Ty::Class(class_ty)) => {
                let name = class_ty.name.rsplit('.').next().unwrap_or(&class_ty.name);
                matches!(name, "Object" | "Cloneable" | "Serializable")
            }
            (_, types::Ty::Array(_)) => false,
            (types::Ty::Class(from_class), types::Ty::Class(to_class)) => {
                if from_class.name == to_class.name {
                    return self.type_arguments_match(
                        &from_class.args,
                        &to_class.args,
                        depth + 1,
                        seen,
                    );
                }
                let from_known = self.class_info(&from_class.name).is_some();
                let to_known = self.class_info(&to_class.name).is_some();
                if !from_known || !to_known {
                    if !from_known && !to_known {
                        return true;
                    }
                    if let Some(to_info) = self.class_info(&to_class.name) {
                        if to_info.key == "java.lang.Object" {
                            return true;
                        }
                    }
                    if let Some(from_info) = self.class_info(&from_class.name) {
                        let closure =
                            self.supertype_closure(types::class(&from_class.name, Vec::new()));
                        if closure.iter().any(|&ty| {
                            types::class_name(ty).is_some_and(|name| name == to_class.name)
                        }) {
                            return true;
                        }
                        let _ = from_info;
                    }
                    return true;
                }
                if !self.hierarchy_complete(&from_class.name)
                    || !self.hierarchy_complete(&to_class.name)
                {
                    return true;
                }
                for sup in self.supertype_closure(from) {
                    if let Some(sup_class) = types::class_of(sup)
                        && sup_class.name == to_class.name
                    {
                        if from_class.args.is_empty() {
                            // Raw types and non-generic subclasses are conservatively
                            // convertible to every parameterization of their
                            // supertypes; anonymous subclasses with concrete
                            // supertype arguments are checked separately.
                            return true;
                        }
                        return self.type_arguments_match(
                            &sup_class.args,
                            &to_class.args,
                            depth + 1,
                            seen,
                        );
                    }
                }
                false
            }
            _ => false,
        }
    }

    fn type_arguments_match(
        &mut self,
        from_args: &[TypeId],
        to_args: &[TypeId],
        depth: usize,
        seen: &mut HashSet<(TypeId, TypeId)>,
    ) -> bool {
        if to_args.is_empty() || from_args.is_empty() {
            return true;
        }
        if from_args.len() != to_args.len() {
            return false;
        }
        for (&from, &to) in from_args.iter().zip(to_args.iter()) {
            if !self.type_argument_subtype(from, to, depth + 1, seen) {
                return false;
            }
        }
        true
    }

    fn type_argument_subtype(
        &mut self,
        from: TypeId,
        to: TypeId,
        depth: usize,
        seen: &mut HashSet<(TypeId, TypeId)>,
    ) -> bool {
        if from == to {
            return true;
        }
        if let types::Ty::Var(var) = types::get(to)
            && types::is_inference_var(var)
        {
            return self.is_subtype_depth(from, to, depth + 1, seen);
        }
        if let types::Ty::Var(var) = types::get(from)
            && types::is_inference_var(var)
        {
            return self.is_subtype_depth(from, to, depth + 1, seen);
        }
        match (types::get(from), types::get(to)) {
            (_, types::Ty::Wildcard { kind, bound }) => {
                self.wildcard_contains(kind, bound, from, depth + 1, seen)
            }
            (types::Ty::Wildcard { .. }, _) => false,
            _ => self.same_type(from, to, depth + 1, seen),
        }
    }

    fn wildcard_contains(
        &mut self,
        kind: WildKind,
        bound: Option<TypeId>,
        from: TypeId,
        depth: usize,
        seen: &mut HashSet<(TypeId, TypeId)>,
    ) -> bool {
        match (kind, bound) {
            (WildKind::Unbounded, _) => true,
            (WildKind::Extends, Some(target)) => match types::get(from) {
                types::Ty::Wildcard {
                    kind: WildKind::Extends,
                    bound: Some(source),
                } => self.is_subtype_depth(source, target, depth + 1, seen),
                types::Ty::Wildcard {
                    kind: WildKind::Unbounded,
                    ..
                } => types::class_name(target).is_some_and(|name| &*name == "java.lang.Object"),
                types::Ty::Wildcard { .. } => false,
                _ => self.is_subtype_depth(from, target, depth + 1, seen),
            },
            (WildKind::Super, Some(target)) => match types::get(from) {
                types::Ty::Wildcard {
                    kind: WildKind::Super,
                    bound: Some(source),
                } => self.is_subtype_depth(target, source, depth + 1, seen),
                types::Ty::Wildcard { .. } => false,
                _ => self.is_subtype_depth(target, from, depth + 1, seen),
            },
            _ => true,
        }
    }

    fn same_type(
        &mut self,
        a: TypeId,
        b: TypeId,
        depth: usize,
        _seen: &mut HashSet<(TypeId, TypeId)>,
    ) -> bool {
        if a == b || depth > 24 {
            return true;
        }
        match (types::get(a), types::get(b)) {
            (types::Ty::Unknown, _) | (_, types::Ty::Unknown) => true,
            (types::Ty::Class(ca), types::Ty::Class(cb)) => {
                ca.name == cb.name
                    && ca.args.len() == cb.args.len()
                    && ca
                        .args
                        .iter()
                        .zip(cb.args.iter())
                        .all(|(&x, &y)| self.same_type(x, y, depth + 1, &mut HashSet::new()))
            }
            (types::Ty::Array(ea), types::Ty::Array(eb)) => {
                self.same_type(ea, eb, depth + 1, &mut HashSet::new())
            }
            (
                types::Ty::Wildcard {
                    kind: ka,
                    bound: ba,
                },
                types::Ty::Wildcard {
                    kind: kb,
                    bound: bb,
                },
            ) => {
                ka == kb
                    && match (ba, bb) {
                        (Some(ba), Some(bb)) => {
                            self.same_type(ba, bb, depth + 1, &mut HashSet::new())
                        }
                        (None, None) => true,
                        _ => false,
                    }
            }
            (types::Ty::Var(va), types::Ty::Var(vb)) => va == vb,
            _ => false,
        }
    }

    /// Casting conversion legality from JLS 5.5. Conservatively accepts casts
    /// whose hierarchy cannot be resolved so no false errors are produced.
    pub fn is_castable(&mut self, from: TypeId, to: TypeId) -> bool {
        if from == to || types::is_unknown(from) || types::is_unknown(to) {
            return true;
        }
        if types::is_void(from) || types::is_void(to) {
            return false;
        }
        if types::is_null(from) {
            return !types::is_primitive(to);
        }
        if types::is_null(to) {
            return false;
        }
        match (types::get(from), types::get(to)) {
            (types::Ty::Prim(a), types::Ty::Prim(b)) => {
                if a == Prim::Boolean || b == Prim::Boolean {
                    a == b
                } else {
                    true
                }
            }
            (types::Ty::Prim(_), types::Ty::Class(_)) => {
                types::boxed_type(from).is_some_and(|boxed| self.is_subtype(boxed, to))
            }
            (types::Ty::Prim(_), types::Ty::Var(_))
            | (types::Ty::Prim(_), types::Ty::Wildcard { .. })
            | (types::Ty::Prim(_), types::Ty::Intersection(_)) => true,
            (types::Ty::Prim(_), types::Ty::Array(_)) => false,
            (types::Ty::Class(_), types::Ty::Prim(_)) => {
                let Some(target_prim) = types::prim_of(to) else {
                    return false;
                };
                if let Some(source_prim) = types::unboxed_type(from).and_then(types::prim_of) {
                    if source_prim == Prim::Boolean || target_prim == Prim::Boolean {
                        if source_prim == target_prim {
                            return true;
                        }
                    } else if source_prim.widens_to(target_prim) {
                        return true;
                    }
                }
                types::boxed_type(to).is_some_and(|boxed| self.is_reference_castable(from, boxed))
            }
            (types::Ty::Array(_), types::Ty::Prim(_)) => false,
            (types::Ty::Var(_), _) | (_, types::Ty::Var(_)) => true,
            (types::Ty::Wildcard { .. }, _) | (_, types::Ty::Wildcard { .. }) => true,
            (types::Ty::Intersection(_), _) | (_, types::Ty::Intersection(_)) => true,
            (types::Ty::Array(a), types::Ty::Array(b)) => {
                if types::is_primitive(a) || types::is_primitive(b) {
                    a == b
                } else {
                    self.is_reference_castable(a, b)
                }
            }
            (types::Ty::Array(_), types::Ty::Class(class_ty)) => {
                is_array_supertype(&class_ty.name) || self.class_info(&class_ty.name).is_none()
            }
            (types::Ty::Class(class_ty), types::Ty::Array(_)) => {
                is_array_supertype(&class_ty.name) || self.class_info(&class_ty.name).is_none()
            }
            (types::Ty::Class(a), types::Ty::Class(b)) => self.class_castable(from, to, &a, &b),
            _ => true,
        }
    }

    fn is_reference_castable(&mut self, from: TypeId, to: TypeId) -> bool {
        if from == to || types::is_unknown(from) || types::is_unknown(to) {
            return true;
        }
        match (types::get(from), types::get(to)) {
            (types::Ty::Array(a), types::Ty::Array(b)) => {
                if types::is_primitive(a) || types::is_primitive(b) {
                    a == b
                } else {
                    self.is_reference_castable(a, b)
                }
            }
            (types::Ty::Array(_), types::Ty::Class(class_ty)) => {
                is_array_supertype(&class_ty.name) || self.class_info(&class_ty.name).is_none()
            }
            (types::Ty::Class(class_ty), types::Ty::Array(_)) => {
                is_array_supertype(&class_ty.name) || self.class_info(&class_ty.name).is_none()
            }
            (types::Ty::Class(a), types::Ty::Class(b)) => self.class_castable(from, to, &a, &b),
            (types::Ty::Prim(_), _) | (_, types::Ty::Prim(_)) => false,
            (types::Ty::Null, _) | (_, types::Ty::Null) => {
                types::is_null(from) && !types::is_primitive(to)
            }
            (types::Ty::Void, _) | (_, types::Ty::Void) => false,
            _ => true,
        }
    }

    fn class_castable(
        &mut self,
        from: TypeId,
        to: TypeId,
        a: &types::ClassTy,
        b: &types::ClassTy,
    ) -> bool {
        if a.name == b.name {
            return self.parameterized_cast_compatible(&a.args, &b.args);
        }
        if self.is_subtype(from, to) || self.is_subtype(to, from) {
            return true;
        }
        if self.common_parameterized_conflict(from, to) {
            return false;
        }
        let raw_related =
            self.is_raw_subtype_of(&a.name, &b.name) || self.is_raw_subtype_of(&b.name, &a.name);
        let a_info = self.class_info(&a.name);
        let b_info = self.class_info(&b.name);
        if !self.hierarchy_complete(&a.name) || !self.hierarchy_complete(&b.name) {
            return true;
        }
        match (a_info, b_info) {
            (Some(a_info), Some(b_info)) => {
                let a_interface = a_info.kind == SymbolKind::Interface;
                let b_interface = b_info.kind == SymbolKind::Interface;
                if a_interface && b_interface {
                    true
                } else if a_interface {
                    !b_info.is_final || raw_related
                } else if b_interface {
                    !a_info.is_final || raw_related
                } else {
                    raw_related
                }
            }
            _ => true,
        }
    }

    fn is_raw_subtype_of(&mut self, from_name: &str, to_name: &str) -> bool {
        if from_name == to_name {
            return true;
        }
        let raw = types::class(from_name, Vec::new());
        self.supertype_closure(raw)
            .iter()
            .any(|&ty| types::class_name(ty).is_some_and(|name| &*name == to_name))
    }

    fn common_parameterized_conflict(&mut self, from: TypeId, to: TypeId) -> bool {
        let from_closure = self.supertype_closure(from);
        let to_closure = self.supertype_closure(to);
        for &left in &from_closure {
            let Some(left_class) = types::class_of(left) else {
                continue;
            };
            if left_class.args.is_empty() {
                continue;
            }
            for &right in &to_closure {
                let Some(right_class) = types::class_of(right) else {
                    continue;
                };
                if right_class.args.is_empty() || left_class.name != right_class.name {
                    continue;
                }
                if !self.parameterized_cast_compatible(&left_class.args, &right_class.args) {
                    return true;
                }
            }
        }
        false
    }

    fn parameterized_cast_compatible(&mut self, from_args: &[TypeId], to_args: &[TypeId]) -> bool {
        if from_args.is_empty() || to_args.is_empty() || from_args.len() != to_args.len() {
            return true;
        }
        for (&from_arg, &to_arg) in from_args.iter().zip(to_args.iter()) {
            if !self.type_arg_cast_compatible(from_arg, to_arg) {
                return false;
            }
        }
        true
    }

    /// Compatibility of two type arguments in a casting conversion. Type
    /// variables and wildcard bounds containing them make the cast unchecked,
    /// so their compatibility is not decidable statically and is accepted
    /// conservatively.
    fn type_arg_cast_compatible(&mut self, from_arg: TypeId, to_arg: TypeId) -> bool {
        if from_arg == to_arg {
            return true;
        }
        if type_contains_var(from_arg, 0) || type_contains_var(to_arg, 0) {
            return true;
        }
        match (types::get(from_arg), types::get(to_arg)) {
            (
                _,
                types::Ty::Wildcard {
                    kind: WildKind::Unbounded,
                    ..
                },
            ) => true,
            (
                _,
                types::Ty::Wildcard {
                    kind: WildKind::Extends,
                    bound: None,
                },
            ) => true,
            (
                _,
                types::Ty::Wildcard {
                    kind: WildKind::Extends,
                    bound: Some(target),
                },
            ) => match types::get(from_arg) {
                types::Ty::Wildcard {
                    kind: WildKind::Extends,
                    bound: Some(source),
                } => self.is_reference_castable(source, target),
                types::Ty::Wildcard {
                    kind: WildKind::Unbounded,
                    ..
                }
                | types::Ty::Wildcard {
                    kind: WildKind::Super,
                    ..
                } => true,
                _ => self.is_subtype(from_arg, target),
            },
            (
                _,
                types::Ty::Wildcard {
                    kind: WildKind::Super,
                    bound: None,
                },
            ) => true,
            (
                _,
                types::Ty::Wildcard {
                    kind: WildKind::Super,
                    bound: Some(target),
                },
            ) => match types::get(from_arg) {
                types::Ty::Wildcard { .. } => true,
                _ => self.is_subtype(target, from_arg),
            },
            (
                types::Ty::Wildcard {
                    kind: WildKind::Unbounded,
                    ..
                },
                _,
            ) => true,
            (
                types::Ty::Wildcard {
                    kind: WildKind::Extends,
                    bound: None,
                },
                _,
            ) => true,
            (
                types::Ty::Wildcard {
                    kind: WildKind::Extends,
                    bound: Some(source),
                },
                _,
            ) => self.is_subtype(to_arg, source),
            (
                types::Ty::Wildcard {
                    kind: WildKind::Super,
                    bound: None,
                },
                _,
            ) => true,
            (
                types::Ty::Wildcard {
                    kind: WildKind::Super,
                    bound: Some(source),
                },
                _,
            ) => self.is_subtype(source, to_arg),
            _ => self.same_type(from_arg, to_arg, 0, &mut HashSet::new()),
        }
    }

    pub fn is_assignable(&mut self, from: TypeId, to: TypeId, allow_boxing: bool) -> bool {
        if from == to || types::is_unknown(from) || types::is_unknown(to) {
            return true;
        }
        if types::is_void(from) || types::is_void(to) {
            return false;
        }
        if self.is_subtype(from, to) {
            return true;
        }
        if !allow_boxing {
            return false;
        }
        if types::is_primitive(from) {
            if types::is_primitive(to) {
                return self.is_subtype(from, to);
            }
            if let Some(boxed) = types::boxed_type(from) {
                if self.is_subtype(boxed, to) {
                    return true;
                }
                if types::is_null(to) {
                    return true;
                }
            }
        }
        if types::is_reference(from) && types::is_primitive(to) {
            if let Some(prim) = types::prim_of(to)
                && let Some(unboxed) = types::unboxed_type(from)
                && let Some(from_prim) = types::prim_of(unboxed)
            {
                return from_prim.widens_to(prim);
            }
        }
        false
    }

    pub fn lub(&mut self, types: &[TypeId]) -> TypeId {
        self.lub_depth(types, 0)
    }

    fn lub_depth(&mut self, types: &[TypeId], depth: usize) -> TypeId {
        if depth > 16 {
            return types::unknown();
        }
        let mut filtered: Vec<TypeId> = Vec::new();
        let mut saw_null = false;
        for &ty in types {
            if types::is_null(ty) {
                saw_null = true;
                continue;
            }
            if types::is_unknown(ty) {
                return types::unknown();
            }
            if !filtered.contains(&ty) {
                filtered.push(ty);
            }
        }
        if filtered.is_empty() {
            return if saw_null {
                types::null_type()
            } else {
                types::unknown()
            };
        }
        if filtered.len() == 1 {
            let only = filtered[0];
            if saw_null && types::is_primitive(only) {
                return types::boxed_type(only).unwrap_or(only);
            }
            return only;
        }
        if filtered.iter().all(|&ty| types::is_primitive(ty)) {
            return self.numeric_promotion(&filtered);
        }
        if filtered.iter().any(|&ty| types::is_primitive(ty)) {
            let unboxed: Option<Vec<TypeId>> = filtered
                .iter()
                .map(|&ty| {
                    if types::is_primitive(ty) {
                        Some(ty)
                    } else {
                        types::unboxed_type(ty)
                    }
                })
                .collect();
            if let Some(unboxed) = unboxed
                && unboxed.iter().all(|&ty| types::is_primitive(ty))
            {
                let promoted = self.numeric_promotion(&unboxed);
                return types::boxed_type(promoted).unwrap_or(promoted);
            }
            return types::unknown();
        }
        if filtered
            .iter()
            .all(|&ty| types::array_element(ty).is_some())
        {
            let elements: Vec<TypeId> = filtered
                .iter()
                .filter_map(|&ty| types::array_element(ty))
                .collect();
            return types::array(self.lub_depth(&elements, depth + 1));
        }
        if filtered
            .iter()
            .any(|&ty| types::array_element(ty).is_some())
        {
            for &ty in &filtered {
                if types::array_element(ty).is_none()
                    && let Some(class_ty) = types::class_of(ty)
                {
                    let simple = class_ty.name.rsplit('.').next().unwrap_or(&class_ty.name);
                    if matches!(simple, "Object" | "Cloneable" | "Serializable") {
                        return ty;
                    }
                }
            }
            return types::unknown();
        }
        if filtered.iter().any(|&ty| {
            matches!(
                types::get(ty),
                types::Ty::Var(_) | types::Ty::Wildcard { .. }
            )
        }) {
            let mut bounds: Vec<TypeId> = Vec::new();
            for &ty in &filtered {
                match types::get(ty) {
                    types::Ty::Var(var) if types::is_inference_var(var) => {
                        let lowers = types::var_lower(var);
                        if !lowers.is_empty() {
                            bounds.extend(lowers);
                        } else {
                            let upper = types::var_bounds(var)
                                .into_iter()
                                .find(|&bound| {
                                    !types::class_name(bound)
                                        .is_some_and(|name| name.as_ref() == "java.lang.Object")
                                })
                                .unwrap_or_else(types::root_object);
                            bounds.push(upper);
                        }
                    }
                    types::Ty::Var(var) => {
                        let upper = types::var_bounds(var)
                            .into_iter()
                            .find(|&bound| types::contains_var(bound, var) == false)
                            .unwrap_or_else(types::root_object);
                        bounds.push(upper);
                    }
                    types::Ty::Wildcard { bound, .. } => {
                        bounds.push(bound.unwrap_or_else(types::root_object));
                    }
                    _ => bounds.push(ty),
                }
            }
            return self.lub_depth(&bounds, depth + 1);
        }
        if let Some(first_class) = types::class_of(filtered[0])
            && !first_class.args.is_empty()
            && filtered.iter().all(|&ty| {
                types::class_of(ty).is_some_and(|class_ty| {
                    class_ty.name == first_class.name
                        && class_ty.args.len() == first_class.args.len()
                })
            })
        {
            let mut result_args = Vec::with_capacity(first_class.args.len());
            for index in 0..first_class.args.len() {
                let args: Vec<TypeId> = filtered
                    .iter()
                    .filter_map(|&ty| types::class_of(ty))
                    .map(|class_ty| class_ty.args[index])
                    .collect();
                let first = args[0];
                if args.iter().all(|&arg| arg == first) {
                    result_args.push(first);
                } else {
                    let common = self.lub_depth(&args, depth + 1);
                    let is_object = types::class_name(common)
                        .is_some_and(|name| name.as_ref() == "java.lang.Object");
                    result_args.push(if is_object {
                        types::wildcard(types::WildKind::Unbounded, None)
                    } else {
                        types::wildcard(types::WildKind::Extends, Some(common))
                    });
                }
            }
            return types::class(&first_class.name, result_args);
        }
        for &candidate in &filtered {
            if filtered
                .iter()
                .all(|&other| candidate == other || self.is_subtype(other, candidate))
            {
                return candidate;
            }
        }
        let closures: Vec<Vec<TypeId>> = filtered
            .iter()
            .map(|&ty| self.supertype_closure(ty))
            .collect();
        let mut common: Vec<TypeId> = closures[0]
            .iter()
            .copied()
            .filter(|candidate| {
                closures[1..]
                    .iter()
                    .all(|closure| closure.contains(candidate))
            })
            .collect();
        if common.is_empty() {
            return types::root_object();
        }
        common.sort_by_key(|&ty| {
            let is_interface = types::class_name(ty)
                .and_then(|name| self.class_info(&name))
                .is_some_and(|info| info.kind == SymbolKind::Interface);
            (
                is_interface,
                std::cmp::Reverse(self.supertype_closure(ty).len()),
            )
        });
        let mut minimal: Vec<TypeId> = Vec::new();
        for &candidate in &common {
            let dominated = common.iter().any(|&other| {
                other != candidate
                    && self.is_subtype(other, candidate)
                    && !self.is_subtype(candidate, other)
            });
            if !dominated {
                minimal.push(candidate);
            }
        }
        if minimal.is_empty() {
            return common[0];
        }
        if minimal.len() == 1 {
            return minimal[0];
        }
        types::intersection(minimal)
    }

    pub fn numeric_promotion(&self, types: &[TypeId]) -> TypeId {
        let mut any = false;
        let mut any_double = false;
        let mut any_float = false;
        let mut any_long = false;
        for &ty in types {
            let Some(prim) = types::prim_of(ty) else {
                continue;
            };
            any = true;
            match prim {
                Prim::Double => any_double = true,
                Prim::Float => any_float = true,
                Prim::Long => any_long = true,
                Prim::Byte | Prim::Short | Prim::Char | Prim::Int => {}
                Prim::Boolean => return types::prim(Prim::Boolean),
            }
        }
        if !any {
            return types::unknown();
        }
        if any_double {
            types::prim(Prim::Double)
        } else if any_float {
            types::prim(Prim::Float)
        } else if any_long {
            types::prim(Prim::Long)
        } else {
            types::prim(Prim::Int)
        }
    }
}

fn is_private_type_key(key: &str) -> bool {
    crate::semantic::resolve_fqn_type(key)
        .is_some_and(|(_, model, index)| model.types.get(index).is_some_and(|ty| ty.is_private))
}

fn visibility_of(member: &crate::model::MemberType) -> Visibility {
    if member.is_private {
        Visibility::Private
    } else if member.is_protected {
        Visibility::Protected
    } else if member.is_public {
        Visibility::Public
    } else {
        Visibility::Package
    }
}

type WorkspaceClassCache = HashMap<String, HashMap<String, (Arc<SemanticModel>, Arc<ClassInfo>)>>;

thread_local! {
    static WORKSPACE_CLASS_CACHE: std::cell::RefCell<WorkspaceClassCache> =
        std::cell::RefCell::new(HashMap::new());
    static BUILTIN_CLASS_CACHE: std::cell::RefCell<HashMap<String, Arc<ClassInfo>>> =
        std::cell::RefCell::new(HashMap::new());
}

fn cached_workspace_class(
    uri: &str,
    key: &str,
    model: &Arc<SemanticModel>,
) -> Option<Arc<ClassInfo>> {
    WORKSPACE_CLASS_CACHE.with(|cell| {
        let cache = cell.borrow();
        let (cached_model, info) = cache.get(uri)?.get(key)?;
        // A cached class is only valid for the exact semantic model it was built
        // from; a re-registration of the same URI must not reuse it.
        if Arc::ptr_eq(cached_model, model) {
            Some(info.clone())
        } else {
            None
        }
    })
}

fn store_workspace_class(uri: &str, key: &str, info: Arc<ClassInfo>, model: Arc<SemanticModel>) {
    WORKSPACE_CLASS_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        let entries: usize = cache.values().map(|inner| inner.len()).sum();
        if entries > 2048 {
            cache.clear();
        }
        cache
            .entry(uri.to_owned())
            .or_default()
            .insert(key.to_owned(), (model, info));
    });
}

pub fn invalidate_workspace_classes(uri: &str) {
    WORKSPACE_CLASS_CACHE.with(|cell| {
        cell.borrow_mut().remove(uri);
    });
}

pub fn clear_workspace_classes() {
    WORKSPACE_CLASS_CACHE.with(|cell| cell.borrow_mut().clear());
    BUILTIN_CLASS_CACHE.with(|cell| cell.borrow_mut().clear());
}

fn cached_builtin_class(key: &str) -> Option<Arc<ClassInfo>> {
    BUILTIN_CLASS_CACHE.with(|cell| cell.borrow().get(key).cloned())
}

fn store_builtin_class(key: &str, info: Arc<ClassInfo>) {
    BUILTIN_CLASS_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        if cache.len() > 1024 {
            cache.clear();
        }
        cache.insert(key.to_owned(), info);
    });
}

fn source_hint_into(param: TypeId, out: &mut String) {
    match types::get(param) {
        types::Ty::Class(class_ty) => {
            let name = &class_ty.name;
            out.push_str(name.rsplit(['.', '$', ' ']).next().unwrap_or(name));
        }
        types::Ty::Array(element) => source_hint_into(element, out),
        types::Ty::Prim(prim) => out.push_str(prim.name()),
        _ => {
            let text = types::render_type(param);
            out.push_str(
                text.split('<')
                    .next()
                    .unwrap_or("")
                    .trim_end_matches("...")
                    .trim_end_matches("[]")
                    .rsplit(['.', '$', ' '])
                    .next()
                    .unwrap_or(""),
            );
        }
    }
}

fn type_contains_var(id: TypeId, depth: usize) -> bool {
    if depth > 24 {
        return true;
    }
    match types::get(id) {
        types::Ty::Var(_) => true,
        types::Ty::Array(element) => type_contains_var(element, depth + 1),
        types::Ty::Class(class_ty) => {
            class_ty
                .args
                .iter()
                .any(|&arg| type_contains_var(arg, depth + 1))
                || class_ty
                    .enclosing
                    .is_some_and(|enclosing| type_contains_var(enclosing, depth + 1))
        }
        types::Ty::Wildcard {
            bound: Some(bound), ..
        } => type_contains_var(bound, depth + 1),
        types::Ty::Intersection(parts) => {
            parts.iter().any(|&part| type_contains_var(part, depth + 1))
        }
        _ => false,
    }
}

fn is_array_supertype(name: &str) -> bool {
    matches!(
        name,
        "java.lang.Object" | "java.lang.Cloneable" | "java.io.Serializable"
    )
}

fn var_is_unbounded(var: TypeVarId) -> bool {
    let bounds = types::var_bounds(var);
    bounds.is_empty()
        || bounds.iter().all(|&bound| {
            types::class_name(bound).is_some_and(|name| name.as_ref() == "java.lang.Object")
        })
}

fn builtin_type_key(package: &str, name: &str) -> String {
    if package.is_empty() {
        name.to_owned()
    } else {
        format!("{package}.{name}")
    }
}

pub fn split_detail(detail: &str, name: &str) -> (String, String) {
    let trimmed = detail.trim();
    let Some(open) = trimmed.find('(') else {
        return (String::new(), String::new());
    };
    let close = trimmed.rfind(')').unwrap_or(trimmed.len());
    let before = trimmed[..open].trim();
    let params = trimmed[open + 1..close].to_owned();
    if before == name || before.ends_with(&format!(".{name}")) {
        return (String::new(), params);
    }
    if let Some(split) = last_top_level_space(before) {
        (before[..split].trim().to_owned(), params)
    } else {
        (before.to_owned(), params)
    }
}

fn last_top_level_space(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut angle = 0i32;
    let mut bracket = 0i32;
    let mut last = None;
    for (index, &byte) in bytes.iter().enumerate() {
        match byte {
            b'<' => angle += 1,
            b'>' => angle -= 1,
            b'[' => bracket += 1,
            b']' => bracket -= 1,
            b' ' | b'\t' if angle == 0 && bracket == 0 => last = Some(index),
            _ => {}
        }
    }
    last
}

pub fn split_params_text(text: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut current = String::new();
    let mut angle = 0i32;
    let mut paren = 0i32;
    let mut bracket = 0i32;
    for ch in text.chars() {
        match ch {
            '<' => {
                angle += 1;
                current.push(ch);
            }
            '>' => {
                angle -= 1;
                current.push(ch);
            }
            '(' => {
                paren += 1;
                current.push(ch);
            }
            ')' => {
                paren -= 1;
                current.push(ch);
            }
            '[' => {
                bracket += 1;
                current.push(ch);
            }
            ']' => {
                bracket -= 1;
                current.push(ch);
            }
            ',' if angle == 0 && paren == 0 && bracket == 0 => {
                if !current.trim().is_empty() {
                    result.push(current.trim().to_owned());
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    if !current.trim().is_empty() {
        result.push(current.trim().to_owned());
    }
    result
}

pub fn split_param_text(raw: &str) -> (String, Option<String>) {
    let mut cleaned = raw.trim();
    loop {
        let trimmed = cleaned.trim_start();
        if let Some(rest) = trimmed.strip_prefix("final ") {
            cleaned = rest.trim_start();
            continue;
        }
        if trimmed.starts_with('@')
            && let Some(space) = trimmed.find(' ')
        {
            cleaned = trimmed[space + 1..].trim_start();
            continue;
        }
        break;
    }
    if let Some(split) = last_top_level_space(cleaned) {
        let ty = cleaned[..split].trim().to_owned();
        let name = cleaned[split..].trim().to_owned();
        if !ty.is_empty() && !name.contains(' ') && !name.contains('<') {
            return (ty, Some(name));
        }
    }
    (cleaned.to_owned(), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_class_with_only_interfaces_extends_object() {
        crate::builtins::builtins();
        let model = std::sync::Arc::new(
            crate::model::SemanticModel::parse("package p; class C implements Runnable {}")
                .unwrap(),
        );
        crate::semantic::register_file("file:///C.java", model);
        let mut universe = Universe::new("p");
        let info = universe.class_info("p.C").unwrap();
        assert_eq!(
            info.superclass.map(types::render_type).as_deref(),
            Some("Object")
        );
        assert_eq!(
            info.interfaces
                .iter()
                .map(|&ty| types::render_type(ty))
                .collect::<Vec<_>>(),
            ["Runnable"]
        );
    }

    #[test]
    fn workspace_inner_class_resolves_enclosing_type_variables_in_supertypes() {
        crate::builtins::builtins();
        let model = std::sync::Arc::new(
            crate::model::SemanticModel::parse(
                "package p_outer; class Table<R extends Number, C, V> { class RowMap extends java.util.AbstractMap<R, java.util.Map<C, V>> {} }",
            )
            .unwrap(),
        );
        crate::semantic::register_file("file:///p_outer/Table.java", model);
        let mut universe = Universe::new("p_outer");
        let inner = universe.class_info("p_outer.Table.RowMap").unwrap();
        let superclass = inner.superclass.unwrap();
        let class_ty = types::class_of(superclass).unwrap();
        assert_eq!(class_ty.name.as_ref(), "java.util.AbstractMap");
        assert_eq!(class_ty.args.len(), 2);
        let first = class_ty.args[0];
        assert!(matches!(types::get(first), types::Ty::Var(var) if types::is_enclosing_var(var)));
        assert_eq!(types::erased_name(first), "java.lang.Number");
        assert!(matches!(types::get(class_ty.args[1]), types::Ty::Class(_)));
    }

    #[test]
    fn interfaces_are_subtypes_of_object() {
        crate::builtins::builtins();
        let model = std::sync::Arc::new(
            crate::model::SemanticModel::parse(
                "package p_iface; interface I {} class C implements I {}",
            )
            .unwrap(),
        );
        crate::semantic::register_file("file:///p_iface/I.java", model);
        let mut universe = Universe::new("p_iface");
        let iface = types::class("p_iface.I", Vec::new());
        assert!(universe.is_subtype(iface, types::root_object()));
    }

    #[test]
    fn erased_signature_distinguishes_same_simple_names() {
        let first = types::class("p1.Optional", Vec::new());
        let second = types::class("p2.Optional", Vec::new());
        assert_ne!(
            types::erased_signature("f", &[first]),
            types::erased_signature("f", &[second])
        );
    }

    #[test]
    fn member_lookup_terminates_on_cyclic_inference_var_bounds() {
        crate::builtins::builtins();
        let first = types::new_inference_var("A", Vec::new());
        let second = types::new_inference_var("B", Vec::new());
        types::set_var_bounds(first, vec![types::var_type(second), types::root_object()]);
        types::set_var_lower(first, vec![types::var_type(second)]);
        types::set_var_bounds(second, vec![types::var_type(first)]);
        let mut universe = Universe::new("");
        let _ = universe.find_members(types::var_type(first), "toString");
    }

    #[test]
    fn member_like_dotted_name_is_not_a_builtin_class() {
        crate::builtins::builtins();
        let mut universe = Universe::new("");
        assert!(!universe.class_exists("java.lang.String.DELETE"));
        assert!(universe.class_exists("java.lang.String"));
    }

    #[test]
    fn workspace_source_class_ignores_stale_external_nested_types() {
        crate::builtins::builtins();
        let mut universe = Universe::new("java.util");
        let info = ClassInfo {
            key: "java.util.Map".to_owned(),
            name: "Map".to_owned(),
            package: "java.util".to_owned(),
            kind: SymbolKind::Interface,
            type_params: Vec::new(),
            superclass: None,
            interfaces: Vec::new(),
            members: Vec::new(),
            nested: HashMap::new(),
            inner_nested: HashSet::new(),
            source_uri: String::new(),
            origin: MemberOrigin::Doc,
            name_span: None,
            is_final: false,
            is_abstract: true,
            is_sealed: false,
            is_non_sealed: false,
            permits: Vec::new(),
        };
        universe
            .doc_classes
            .insert("java.util.Map".to_owned(), Arc::new(info));
        let mut ctx = ParseContext::new("java.util", &[], ParseOrigin::Workspace);
        ctx.enclosing.push("java.util.Map".to_owned());
        let key = universe.resolve_class_key("Entry", &ctx);
        assert_ne!(key, "java.util.Map.Entry");
    }

    #[test]
    fn java_lang_fallback_finds_workspace_source_types() {
        crate::builtins::builtins();
        let key = "file:///java/lang/WorkspaceLangProbe.java";
        let model = std::sync::Arc::new(
            crate::model::SemanticModel::parse(
                "package java.lang; public class WorkspaceLangProbe {}",
            )
            .unwrap(),
        );
        crate::semantic::register_file(key, model);
        let mut universe = Universe::new("demo");
        let ctx = ParseContext::new("demo", &[], ParseOrigin::Doc);
        assert_eq!(
            universe.resolve_class_key("WorkspaceLangProbe", &ctx),
            "java.lang.WorkspaceLangProbe"
        );
        crate::semantic::unregister_file(key);
    }

    #[test]
    fn splits_member_details() {
        assert_eq!(
            split_detail("Map<K, V> getMap(int a, String b)", "getMap"),
            ("Map<K, V>".to_owned(), "int a, String b".to_owned())
        );
        assert_eq!(
            split_detail("Foo(int a)", "Foo"),
            (String::new(), "int a".to_owned())
        );
        assert_eq!(
            split_params_text("Map<K, V> m, int x, String... values"),
            ["Map<K, V> m", "int x", "String... values"]
        );
    }
}
