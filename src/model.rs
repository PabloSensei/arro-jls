//! Semantic model built on a real Java AST. It complements the lightweight
//! workspace index with scopes, local variables, declared types and type
//! hierarchy information for open documents.
#![allow(
    dead_code,
    clippy::type_complexity,
    clippy::too_many_arguments,
    clippy::collapsible_if,
    clippy::question_mark,
    clippy::field_reassign_with_default,
    clippy::needless_borrow,
    clippy::needless_borrows_for_generic_args
)]

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use java_lang::Span;
use java_lang::ast::{
    AnnotationInterfaceDecl, Block, CatchClause, ClassBodyDecl, ClassBodyDeclList, ClassDecl,
    CompilationUnit, ConstructorBody, ConstructorDecl, EnumDecl, Expr, FormalParameter, ImportDecl,
    InterfaceDecl, InterfaceMemberDecl, LocalVarDeclStmt, LocalVarType, MethodDecl,
    MethodReturnType, RecordBodyDecl, RecordDecl, ReferenceType, Stmt, SwitchArm, SwitchCase,
    TryResource, TryStmt, Type, TypeDecl, TypeParameters, VariableDeclarator,
};

use crate::java::{Issue, SymbolKind};

thread_local! {
    static BUILTIN_FALLBACK: Cell<bool> = const { Cell::new(false) };
    static FLOW_ANALYSIS: Cell<bool> = const { Cell::new(false) };
    static PRELOAD_IMPORTS: Cell<bool> = const { Cell::new(true) };
    static STRUCTURED_ANALYSIS: Cell<bool> = const { Cell::new(false) };
}

/// Enables AST control-flow analysis for open documents (definite assignment).
pub fn with_flow_analysis<T>(f: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            FLOW_ANALYSIS.with(|flag| flag.set(false));
        }
    }
    FLOW_ANALYSIS.with(|flag| flag.set(true));
    let _reset = Reset;
    f()
}

/// Enables resolution of JDK members (through the embedded builtin index)
/// while inferring expression types in `var` declarations. The builtin index
/// must already be initialized by the caller to avoid re-entrant loading.
pub fn with_builtin_fallback<T>(f: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            BUILTIN_FALLBACK.with(|flag| flag.set(false));
        }
    }
    BUILTIN_FALLBACK.with(|flag| flag.set(true));
    let _reset = Reset;
    f()
}

#[derive(Clone, Debug)]
pub struct LocalSymbol {
    pub name: String,
    /// Simple base type name used for member/type resolution.
    pub type_name: String,
    /// Human readable type, e.g. `List<String>` or `Main[]`.
    pub type_display: String,
    pub detail: String,
    pub name_start: usize,
    pub name_end: usize,
    pub scope_start: usize,
    pub scope_end: usize,
    pub owner_type: String,
}

#[derive(Clone, Debug)]
pub struct MemberType {
    pub name: String,
    pub kind: SymbolKind,
    /// Simple base type name (field type or method return type).
    pub type_name: String,
    pub type_display: String,
    pub detail: String,
    /// Optional fully-qualified signature used by the type engine to resolve
    /// external class-file types without losing their package names.
    pub qualified_detail: Option<String>,
    pub name_start: usize,
    pub name_end: usize,
    #[allow(dead_code)]
    pub is_static: bool,
    /// True for final fields/record components/enum constants.
    pub is_final: bool,
    /// Method/constructor-level type parameters such as `<T, R>`.
    pub type_params: Vec<String>,
    /// Rendered bounds parallel to `type_params` (empty string means Object).
    pub type_param_bounds: Vec<Vec<String>>,
    pub is_abstract: bool,
    pub is_default: bool,
    pub is_private: bool,
    pub is_public: bool,
    pub is_protected: bool,
    pub is_deprecated: bool,
    pub throws: Vec<String>,
}

impl MemberType {
    /// Returns a copy with type variables replaced according to `substitutions`.
    pub fn substituted(&self, substitutions: &HashMap<String, String>) -> Self {
        if substitutions.is_empty() {
            return self.clone();
        }
        let type_display = if self.type_display.is_empty() {
            String::new()
        } else {
            substitute_type(&self.type_display, substitutions)
        };
        let type_name = if self.type_name.is_empty() {
            String::new()
        } else if substitutions.contains_key(&self.type_name) || !type_display.is_empty() {
            split_type_display(&type_display).0.to_owned()
        } else {
            self.type_name.clone()
        };
        let detail = if self.detail.is_empty() {
            String::new()
        } else {
            substitute_type(&self.detail, substitutions)
        };
        Self {
            name: self.name.clone(),
            kind: self.kind,
            type_name,
            type_display,
            detail,
            qualified_detail: self.qualified_detail.clone(),
            name_start: self.name_start,
            name_end: self.name_end,
            is_static: self.is_static,
            is_final: self.is_final,
            type_params: self.type_params.clone(),
            type_param_bounds: self.type_param_bounds.clone(),
            is_abstract: self.is_abstract,
            is_default: self.is_default,
            is_private: self.is_private,
            is_public: self.is_public,
            is_protected: self.is_protected,
            is_deprecated: self.is_deprecated,
            throws: self.throws.clone(),
        }
    }
}

/// Splits a rendered type such as `Map<String, List<Integer>>` into its
/// simple base name and top-level type arguments. Array dimensions are
/// stripped from the base name.
pub fn split_type_display(display: &str) -> (&str, Vec<String>) {
    let mut trimmed = display.trim();
    while let Some(rest) = trimmed.strip_suffix("[]") {
        trimmed = rest.trim_end();
    }
    while let Some(rest) = trimmed.strip_suffix("...") {
        trimmed = rest.trim_end();
    }
    let (head, args) = match trimmed.find('<') {
        Some(open) if trimmed.ends_with('>') => {
            let inner = &trimmed[open + 1..trimmed.len() - 1];
            (&trimmed[..open], split_top_level_arguments(inner))
        }
        _ => (trimmed, Vec::new()),
    };
    let head = head.trim();
    let base = if let Some(open) = head.find('<') {
        &head[..open]
    } else {
        head
    };
    (head_last_segment(base), args)
}

fn head_last_segment(name: &str) -> &str {
    name.rsplit(['.', ' ', '?']).next().unwrap_or(name)
}

/// Whether a rendered supertype names a nested type of another class, such as
/// `Maps.KeySet`, rather than a package-qualified type. Cross-file nested
/// hierarchies are not resolved yet, so they are treated as open-world.
/// A short all-capitals name such as `T`, `E`, `K` is a type variable from an
/// external generic method or class until its arguments are substituted.
fn is_short_type_variable(name: &str) -> bool {
    (1..=2).contains(&name.len())
        && name
            .chars()
            .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit())
}

pub fn qualified_nested_supertype(full: &str) -> bool {
    let head = qualified_type_head(full);
    let Some((prefix, _)) = head.rsplit_once('.') else {
        return false;
    };
    prefix
        .rsplit('.')
        .next()
        .and_then(|segment| segment.chars().next())
        .is_some_and(|ch| ch.is_ascii_uppercase())
}

/// The type name before generic arguments and array suffixes, keeping a package
/// or outer-type prefix: `ResponseEntity.BodyBuilder` and `java.util.List<T>`
/// keep their qualification, unlike [`split_type_display`] which reduces to the
/// last segment for comparisons.
pub fn qualified_type_head(display: &str) -> &str {
    let mut trimmed = display.trim();
    while let Some(rest) = trimmed.strip_suffix("[]") {
        trimmed = rest.trim_end();
    }
    while let Some(rest) = trimmed.strip_suffix("...") {
        trimmed = rest.trim_end();
    }
    let head = match trimmed.find('<') {
        Some(open) => &trimmed[..open],
        None => trimmed,
    };
    head.trim()
}

fn split_top_level_arguments(inner: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (index, ch) in inner.char_indices() {
        match ch {
            '<' | '(' | '[' | '{' => depth += 1,
            '>' | ')' | ']' | '}' => depth = (depth - 1).max(0),
            ',' if depth == 0 => {
                args.push(inner[start..index].trim().to_owned());
                start = index + 1;
            }
            _ => {}
        }
    }
    let last = inner[start..].trim();
    if !last.is_empty() {
        args.push(last.to_owned());
    }
    args.retain(|arg| !arg.is_empty());
    args
}

/// Replaces identifier tokens that are keys of `substitutions` in a rendered
/// type or signature. Used for simple generic type-variable substitution.
pub fn substitute_type(text: &str, substitutions: &HashMap<String, String>) -> String {
    if substitutions.is_empty() || text.is_empty() {
        return text.to_owned();
    }
    let mut result = String::with_capacity(text.len());
    let mut chars = text.char_indices().peekable();
    while let Some((_, ch)) = chars.next() {
        if crate::java::is_ident_start(ch) {
            let mut word = String::new();
            word.push(ch);
            let mut last = 0usize;
            while let Some(&(index, next)) = chars.peek() {
                if crate::java::is_ident_continue(next) {
                    word.push(next);
                    last = index + next.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            let _ = last;
            if let Some(replacement) = substitutions.get(&word) {
                result.push_str(replacement);
            } else {
                result.push_str(&word);
            }
        } else {
            result.push(ch);
        }
    }
    result
}

#[derive(Clone, Debug)]
pub struct TypeInfo {
    pub name: String,
    #[allow(dead_code)]
    pub kind: SymbolKind,
    #[allow(dead_code)]
    pub name_start: usize,
    #[allow(dead_code)]
    pub name_end: usize,
    pub span_start: usize,
    pub span_end: usize,
    pub supertypes: Vec<String>,
    /// Rendered supertypes including generic arguments, e.g. `Base<String>`.
    pub supertypes_full: Vec<String>,
    #[allow(dead_code)]
    pub type_params: Vec<String>,
    /// Rendered bounds parallel to `type_params` (empty string means Object).
    pub type_param_bounds: Vec<Vec<String>>,
    pub members: Vec<MemberType>,
    pub is_final: bool,
    pub is_abstract: bool,
    pub is_sealed: bool,
    pub is_non_sealed: bool,
    pub is_static_type: bool,
    pub is_public: bool,
    pub is_protected: bool,
    pub is_private: bool,
}

fn has_deprecated(modifiers: &[java_lang::ast::Modifier]) -> bool {
    modifiers.iter().any(|modifier| match modifier {
        java_lang::ast::Modifier::Annotation(annotation) => annotation
            .path()
            .segments
            .last()
            .is_some_and(|segment| segment.ident.name == "Deprecated"),
        _ => false,
    })
}

fn member_visibility(modifiers: &[java_lang::ast::Modifier]) -> (bool, bool, bool) {
    let public = modifiers
        .iter()
        .any(|m| matches!(m, java_lang::ast::Modifier::Public(_)));
    let protected = modifiers
        .iter()
        .any(|m| matches!(m, java_lang::ast::Modifier::Protected(_)));
    let private = modifiers
        .iter()
        .any(|m| matches!(m, java_lang::ast::Modifier::Private(_)));
    (public, protected, private)
}

#[derive(Clone, Debug)]
pub struct ImportInfo {
    /// Imported path, e.g. `java.util.List`, `java.util.*`, or
    /// `java.lang.Math.max` for static imports.
    pub path: String,
    /// Simple imported name (type or static member); empty for wildcard imports.
    pub simple_name: String,
    pub is_static: bool,
    pub is_wildcard: bool,
    pub is_module: bool,
    pub span_start: usize,
    pub span_end: usize,
}

#[derive(Clone, Debug)]
pub struct FieldSite {
    pub name: String,
    pub name_start: usize,
    pub name_end: usize,
    pub target_type: Option<String>,
    pub target_display: Option<String>,
}

/// A type reference found in source code, used for unresolved-type diagnostics.
#[derive(Clone, Debug)]
pub struct TypeRefSite {
    /// Simple name (last path segment).
    pub name: String,
    /// Full dotted path as written, e.g. `java.util.List` or `Outer.Inner`.
    pub full_path: String,
    pub start: usize,
    pub end: usize,
}

/// An unqualified identifier expression or assignment target.
#[derive(Clone, Debug)]
pub struct IdentSite {
    pub name: String,
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug)]
pub struct CallSite {
    pub name: String,
    pub name_start: usize,
    pub name_end: usize,
    pub is_constructor: bool,
    /// Resolved receiver type (or the enclosing type for unqualified calls).
    pub target_type: Option<String>,
    /// Rendered receiver type including generic arguments, e.g. `List<String>`.
    pub target_display: Option<String>,
    /// Simple dotted receiver path such as `names` or `System.out`.
    pub receiver_chain: Option<Vec<String>>,
    pub paren_start: usize,
    pub paren_end: usize,
    pub args: Vec<(usize, usize)>,
    /// Inferred simple argument types (`None` when unknown).
    pub arg_types: Vec<Option<String>>,
    pub in_catching_try: bool,
}

/// A local/field variable declaration with explicit type and initializer spans.
#[derive(Clone, Debug)]
pub struct VarDeclSite {
    pub name: String,
    pub name_start: usize,
    pub name_end: usize,
    pub type_start: usize,
    pub type_end: usize,
    pub type_display: String,
    pub init_span: Option<(usize, usize)>,
    pub owner_type: String,
    pub is_field: bool,
    /// True for implicitly assigned declarations such as enhanced-for variables.
    pub implicitly_initialized: bool,
}

#[derive(Clone, Debug)]
pub struct ParamSite {
    pub name: String,
    pub varargs: bool,
    pub type_name: String,
}

/// Declaration metadata for a method/constructor in the open document.
#[derive(Clone, Debug)]
pub struct FlowIssue {
    pub start: usize,
    pub end: usize,
    pub name: String,
    pub code: &'static str,
    pub message: String,
}

#[derive(Clone, Debug)]
pub struct ThrowSite {
    pub exception_type: Option<String>,
    pub start: usize,
    pub end: usize,
    pub in_catching_try: bool,
}

#[derive(Clone, Debug)]
pub struct SignatureInfo {
    pub owner: String,
    pub name: String,
    pub is_constructor: bool,
    pub is_static: bool,
    pub is_private: bool,
    pub name_start: usize,
    pub name_end: usize,
    pub return_type_span: Option<(usize, usize)>,
    pub params_span: (usize, usize),
    pub body_span: Option<(usize, usize)>,
    pub params: Vec<ParamSite>,
    pub throws: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct SemanticModel {
    pub package: String,
    pub package_span: Option<(usize, usize)>,
    pub imports: Vec<String>,
    pub import_decls: Vec<ImportInfo>,
    pub locals: Vec<LocalSymbol>,
    pub types: Vec<TypeInfo>,
    pub calls: Vec<CallSite>,
    pub field_sites: Vec<FieldSite>,
    pub type_refs: Vec<TypeRefSite>,
    pub ident_sites: Vec<IdentSite>,
    pub var_decls: Vec<VarDeclSite>,
    pub signatures: Vec<SignatureInfo>,
    pub throw_sites: Vec<ThrowSite>,
    pub flow_issues: Vec<FlowIssue>,
    pub issues: Vec<Issue>,
    /// True when the document uses pattern variables whose scopes are not
    /// tracked individually; unresolved-identifier checks are skipped then.
    pub has_pattern_locals: bool,
    /// Original source ranges repaired by resilient parsing; semantic
    /// diagnostics overlapping only these statements are suppressed.
    pub repaired_spans: Vec<(usize, usize)>,
    pub(crate) suppress_ident_sites: bool,
    pub(crate) catching_try_depth: usize,
    /// Expected return type while visiting a method/constructor body.
    pub(crate) current_return: Option<String>,
    /// First pass: collect type shells and member signatures only.
    pub(crate) declarations_only: bool,
    /// Second pass: declarations already exist; visit bodies and expressions.
    pub(crate) bodies_only: bool,
    /// Types created by the declarations pass; later indices are anonymous or
    /// local types created while walking bodies.
    pub(crate) predeclared_types: usize,
    /// Name -> local indices used while building the model; cleared afterwards
    /// to avoid keeping duplicate strings in open/closed models.
    pub(crate) local_index: HashMap<String, Vec<usize>>,
    /// Indices of `locals` sorted by name for binary-search lookup after the
    /// temporary `local_index` map is released.
    pub(crate) local_order: Vec<u32>,
    /// Structured type analysis of the open document (None for closed-file
    /// compact models).
    pub analysis: Option<crate::typeinfer::Analysis>,
    /// True when the file imports Lombok annotations; enables Lombok `val`/`var`
    /// and conservative Lombok diagnostics behavior.
    pub has_lombok: bool,
    pub sneaky_throws: bool,
    /// Source ranges of methods/constructors annotated with `@SneakyThrows`.
    pub sneaky_throw_spans: Vec<(usize, usize)>,
    /// Per-model memoization for legacy string inference during extraction.
    pub(crate) legacy_members_cache: Arc<Mutex<HashMap<String, Option<Vec<MemberType>>>>>,
    pub(crate) legacy_supertypes_cache: Arc<Mutex<HashMap<String, Option<Vec<String>>>>>,
    pub(crate) legacy_expr_cache: Arc<Mutex<HashMap<(usize, usize), Option<(String, String)>>>>,
}

/// The bundled Java parser treats the `static` modifier of a static
/// initializer block as a declaration modifier before seeing the brace, which
/// turns `static { ... }` into `InstanceInit`. Restore the distinction from
/// the source text so static-context and definite-assignment checks are exact.
fn normalize_static_blocks(unit: &mut CompilationUnit, text: &str) {
    if let java_lang::ast::CompilationUnitKind::Ordinary { type_decls, .. } = &mut unit.kind {
        for decl in type_decls {
            normalize_type_decl(decl, text);
        }
    }
}

fn normalize_type_decl(decl: &mut TypeDecl, text: &str) {
    match decl {
        TypeDecl::Class(c) => normalize_class_body_decls(&mut c.body.declarations, text),
        TypeDecl::Interface(i) => normalize_interface_members(&mut i.body.members, text),
        TypeDecl::Enum(e) => {
            normalize_class_body_decls(&mut e.body.members, text);
            for constant in &mut e.body.constants {
                if let Some(body) = &mut constant.body {
                    normalize_class_body_decls(&mut body.declarations, text);
                }
            }
        }
        TypeDecl::Record(r) => normalize_record_members(&mut r.body.members, text),
        TypeDecl::AnnotationType(a) => normalize_annotation_members(&mut a.body.members, text),
        TypeDecl::Empty(_) => {}
    }
}

fn normalize_interface_members(members: &mut [InterfaceMemberDecl], text: &str) {
    for member in members {
        match member {
            InterfaceMemberDecl::Class(c) => {
                normalize_class_body_decls(&mut c.body.declarations, text)
            }
            InterfaceMemberDecl::Interface(i) => {
                normalize_interface_members(&mut i.body.members, text)
            }
            InterfaceMemberDecl::Enum(e) => {
                normalize_class_body_decls(&mut e.body.members, text);
                for constant in &mut e.body.constants {
                    if let Some(body) = &mut constant.body {
                        normalize_class_body_decls(&mut body.declarations, text);
                    }
                }
            }
            InterfaceMemberDecl::Record(r) => normalize_record_members(&mut r.body.members, text),
            InterfaceMemberDecl::AnnotationInterface(a) => {
                normalize_annotation_members(&mut a.body.members, text)
            }
            _ => {}
        }
    }
}

fn normalize_annotation_members(
    members: &mut [java_lang::ast::AnnotationInterfaceMember],
    text: &str,
) {
    for member in members {
        match member {
            java_lang::ast::AnnotationInterfaceMember::Class(c) => {
                normalize_class_body_decls(&mut c.body.declarations, text)
            }
            java_lang::ast::AnnotationInterfaceMember::Interface(i) => {
                normalize_interface_members(&mut i.body.members, text)
            }
            java_lang::ast::AnnotationInterfaceMember::Enum(e) => {
                normalize_class_body_decls(&mut e.body.members, text);
                for constant in &mut e.body.constants {
                    if let Some(body) = &mut constant.body {
                        normalize_class_body_decls(&mut body.declarations, text);
                    }
                }
            }
            java_lang::ast::AnnotationInterfaceMember::Record(r) => {
                normalize_record_members(&mut r.body.members, text)
            }
            java_lang::ast::AnnotationInterfaceMember::AnnotationInterface(a) => {
                normalize_annotation_members(&mut a.body.members, text)
            }
            _ => {}
        }
    }
}

fn normalize_record_members(members: &mut [RecordBodyDecl], text: &str) {
    for member in members.iter_mut() {
        if let RecordBodyDecl::InstanceInit(init) = member
            && let Some(start) = static_keyword_before(text, init.block.brace_span.0.start())
        {
            let block = init.block.clone();
            let end = block.brace_span.1.end();
            *member = RecordBodyDecl::StaticInit(java_lang::ast::StaticInit {
                static_span: Span::new(start, end),
                block,
            });
        }
        match member {
            RecordBodyDecl::Class(c) => normalize_class_body_decls(&mut c.body.declarations, text),
            RecordBodyDecl::Interface(i) => normalize_interface_members(&mut i.body.members, text),
            RecordBodyDecl::Enum(e) => {
                normalize_class_body_decls(&mut e.body.members, text);
                for constant in &mut e.body.constants {
                    if let Some(body) = &mut constant.body {
                        normalize_class_body_decls(&mut body.declarations, text);
                    }
                }
            }
            RecordBodyDecl::Record(r) => normalize_record_members(&mut r.body.members, text),
            _ => {}
        }
    }
}

fn normalize_class_body_decls(decls: &mut [ClassBodyDecl], text: &str) {
    for decl in decls.iter_mut() {
        if let ClassBodyDecl::InstanceInit(init) = decl
            && let Some(start) = static_keyword_before(text, init.block.brace_span.0.start())
        {
            let block = init.block.clone();
            let end = block.brace_span.1.end();
            *decl = ClassBodyDecl::StaticInit(java_lang::ast::StaticInit {
                static_span: Span::new(start, end),
                block,
            });
        }
        match decl {
            ClassBodyDecl::Class(c) => normalize_class_body_decls(&mut c.body.declarations, text),
            ClassBodyDecl::Interface(i) => normalize_interface_members(&mut i.body.members, text),
            ClassBodyDecl::Enum(e) => {
                normalize_class_body_decls(&mut e.body.members, text);
                for constant in &mut e.body.constants {
                    if let Some(body) = &mut constant.body {
                        normalize_class_body_decls(&mut body.declarations, text);
                    }
                }
            }
            ClassBodyDecl::Record(r) => normalize_record_members(&mut r.body.members, text),
            ClassBodyDecl::AnnotationType(a) => {
                normalize_annotation_members(&mut a.body.members, text)
            }
            _ => {}
        }
    }
}

fn static_keyword_before(text: &str, brace_start: usize) -> Option<usize> {
    let mut end = brace_start.min(text.len());
    loop {
        while end > 0 && text.as_bytes()[end - 1].is_ascii_whitespace() {
            end -= 1;
        }
        if text[..end].ends_with("*/")
            && let Some(open) = text[..end - 2].rfind("/*")
        {
            end = open;
            continue;
        }
        if let Some(newline) = text[..end].rfind('\n') {
            let line = text[newline + 1..end].trim();
            if line.starts_with("//") {
                end = newline;
                continue;
            }
        }
        break;
    }
    let keyword = "static";
    if end < keyword.len() || !text[..end].ends_with(keyword) {
        return None;
    }
    let start = end - keyword.len();
    if let Some(prev) = text[..start].chars().next_back()
        && (prev.is_alphanumeric() || prev == '_' || prev == '$')
    {
        return None;
    }
    Some(start)
}

impl SemanticModel {
    pub fn parse(text: &str) -> Option<Self> {
        let mut unit = if let Some(unit) = crate::compat::parse_compat(text) {
            unit
        } else {
            java_lang::parse_str::<CompilationUnit>(text).ok()?
        };
        normalize_static_blocks(&mut unit, text);
        Some(Self::from_unit(&unit, text))
    }

    pub fn parse_with_error(text: &str) -> (Option<Self>, Option<Issue>) {
        let (mut parsed, issue) = crate::resilient::parse_repaired_checked(text);
        let Some(parsed) = parsed.as_mut() else {
            return (None, issue);
        };
        normalize_static_blocks(&mut parsed.unit, text);
        let mut model = Self::from_unit(&parsed.unit, text);
        model.remap_repaired(&parsed.map, &parsed.affected);
        (Some(model), issue)
    }

    /// Parses an open document with the full resilient parser and runs the
    /// structured type engine on it.
    pub fn parse_with_error_analyzed(text: &str) -> (Option<Self>, Option<Issue>) {
        Self::parse_with_error_analyzed_mode(text, false)
    }

    /// Like [`Self::parse_with_error_analyzed`] for a document whose workspace
    /// index is already complete, so the structured engine replaces the legacy
    /// string-based diagnostics instead of duplicating their work.
    pub fn parse_with_error_analyzed_with_workspace(text: &str) -> (Option<Self>, Option<Issue>) {
        Self::parse_with_error_analyzed_mode(text, true)
    }

    fn parse_with_error_analyzed_mode(
        text: &str,
        structured: bool,
    ) -> (Option<Self>, Option<Issue>) {
        Self::parse_with_error_analyzed_mode_previous(text, structured, None, false)
    }

    pub fn parse_with_error_analyzed_incremental(
        text: &str,
        previous: Option<(&SemanticModel, &str)>,
        structured: bool,
    ) -> (Option<Self>, Option<Issue>) {
        Self::parse_with_error_analyzed_mode_previous(text, structured, previous, false)
    }

    pub fn parse_with_error_analyzed_incremental_broken(
        text: &str,
        previous: Option<(&SemanticModel, &str)>,
        structured: bool,
    ) -> (Option<Self>, Option<Issue>) {
        Self::parse_with_error_analyzed_mode_previous(text, structured, previous, true)
    }

    fn parse_with_error_analyzed_mode_previous(
        text: &str,
        structured: bool,
        previous_model: Option<(&SemanticModel, &str)>,
        assume_broken: bool,
    ) -> (Option<Self>, Option<Issue>) {
        struct Restore(bool);
        impl Drop for Restore {
            fn drop(&mut self) {
                STRUCTURED_ANALYSIS.with(|flag| flag.set(self.0));
            }
        }
        let previous = STRUCTURED_ANALYSIS.with(|flag| flag.replace(structured));
        let _restore = Restore(previous);
        let (mut parsed, issue) = if assume_broken {
            crate::resilient::parse_repaired_checked_broken(text)
        } else {
            crate::resilient::parse_repaired_checked(text)
        };
        let Some(parsed) = parsed.as_mut() else {
            return (None, issue);
        };
        normalize_static_blocks(&mut parsed.unit, text);
        let mut model = Self::from_unit(&parsed.unit, text);
        model.remap_repaired(&parsed.map, &parsed.affected);
        let previous_analysis = previous_model.and_then(|(previous, old_source)| {
            previous
                .analysis
                .as_ref()
                .map(|analysis| (analysis, old_source))
        });
        let analysis = crate::typeinfer::analyze_incremental(
            &parsed.unit,
            &model,
            Some(&parsed.map),
            text,
            previous_analysis,
            structured,
        );
        model.apply_analysis(analysis);
        (Some(model), issue)
    }

    fn apply_analysis(&mut self, mut analysis: crate::typeinfer::Analysis) {
        self.filter_legacy_issues(&mut analysis);
        let mut by_span: HashMap<(usize, usize), usize> = HashMap::new();
        for (index, local) in analysis.locals.iter().enumerate() {
            by_span
                .entry((local.name_start, local.name_end))
                .or_insert(index);
        }
        for local in &mut self.locals {
            if let Some(&index) = by_span.get(&(local.name_start, local.name_end)) {
                let analyzed = &analysis.locals[index];
                if !analyzed.display.is_empty() && analyzed.display != "unknown" {
                    local.type_display = analyzed.display.clone();
                    local.type_name = split_type_display(&local.type_display).0.to_owned();
                    local.detail = analyzed.detail.clone();
                }
            }
        }
        for analyzed in &analysis.locals {
            if self.locals.iter().any(|local| {
                local.name_start == analyzed.name_start && local.name_end == analyzed.name_end
            }) {
                continue;
            }
            self.locals.push(LocalSymbol {
                name: analyzed.name.clone(),
                type_name: split_type_display(&analyzed.display).0.to_owned(),
                type_display: analyzed.display.clone(),
                detail: analyzed.detail.clone(),
                name_start: analyzed.name_start,
                name_end: analyzed.name_end,
                scope_start: analyzed.scope_start,
                scope_end: analyzed.scope_end,
                owner_type: analyzed.owner_type.clone(),
            });
        }
        self.rebuild_local_order();
        self.analysis = Some(analysis);
    }

    /// Clones only the fields needed by the closed-file project index,
    /// skipping transient analysis records that are dropped after parsing.
    pub fn compact_clone(&self) -> Self {
        Self {
            package: self.package.clone(),
            package_span: self.package_span,
            imports: Vec::new(),
            import_decls: self.import_decls.clone(),
            locals: self.locals.clone(),
            types: self.types.clone(),
            calls: Vec::new(),
            field_sites: Vec::new(),
            type_refs: Vec::new(),
            ident_sites: Vec::new(),
            var_decls: Vec::new(),
            signatures: Vec::new(),
            throw_sites: Vec::new(),
            flow_issues: Vec::new(),
            issues: Vec::new(),
            has_pattern_locals: self.has_pattern_locals,
            repaired_spans: Vec::new(),
            suppress_ident_sites: self.suppress_ident_sites,
            catching_try_depth: self.catching_try_depth,
            current_return: None,
            declarations_only: self.declarations_only,
            bodies_only: self.bodies_only,
            predeclared_types: self.predeclared_types,
            local_index: HashMap::new(),
            local_order: self.local_order.clone(),
            analysis: None,
            has_lombok: self.has_lombok,
            sneaky_throws: self.sneaky_throws,
            sneaky_throw_spans: self.sneaky_throw_spans.clone(),
            legacy_members_cache: Arc::new(Mutex::new(HashMap::new())),
            legacy_supertypes_cache: Arc::new(Mutex::new(HashMap::new())),
            legacy_expr_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Parses a closed workspace file. Valid files take the strict fast path;
    /// files with syntax errors still produce a repaired semantic model.
    pub fn parse_closed(text: &str) -> Option<Self> {
        let previous = PRELOAD_IMPORTS.with(|flag| flag.replace(false));
        struct RestorePreload(bool);
        impl Drop for RestorePreload {
            fn drop(&mut self) {
                PRELOAD_IMPORTS.with(|flag| flag.set(self.0));
            }
        }
        let _restore = RestorePreload(previous);
        if let Some(mut unit) = crate::compat::parse_compat(text) {
            normalize_static_blocks(&mut unit, text);
            let result = Some(Self::from_unit(&unit, text));
            return result;
        }
        if let Ok(mut unit) = java_lang::parse_str::<CompilationUnit>(text) {
            normalize_static_blocks(&mut unit, text);
            let result = Some(Self::from_unit(&unit, text));
            return result;
        }
        let (mut parsed, _) = crate::resilient::parse_repaired_checked(text);
        let parsed = parsed.as_mut()?;
        normalize_static_blocks(&mut parsed.unit, text);
        let mut model = Self::from_unit(&parsed.unit, text);
        model.remap_repaired(&parsed.map, &parsed.affected);
        Some(model)
    }

    fn filter_legacy_issues(&mut self, analysis: &mut crate::typeinfer::Analysis) {
        if self.issues.is_empty() {
            return;
        }
        let mut universe = crate::typeenv::Universe::new(&self.package);
        let ctx = crate::typeenv::ParseContext::new(
            &self.package,
            &self.import_decls,
            crate::typeenv::ParseOrigin::Doc,
        );
        let mut vars: HashMap<String, crate::types::TypeId> = HashMap::new();
        for ty in &self.types {
            for param in &ty.type_params {
                let name = param.split_whitespace().next().unwrap_or(param);
                vars.entry(name.to_owned())
                    .or_insert_with(|| crate::types::var_type(crate::types::alloc_var(name)));
            }
            for member in &ty.members {
                for param in &member.type_params {
                    let name = param.split_whitespace().next().unwrap_or(param);
                    vars.entry(name.to_owned())
                        .or_insert_with(|| crate::types::var_type(crate::types::alloc_var(name)));
                }
            }
        }
        self.issues.retain(|issue| {
            if !self.repaired_spans.is_empty() && issue.message == "unreachable statement" {
                return false;
            }
            if (issue.message.starts_with("cannot find method '")
                || issue.message.starts_with("no suitable method '")
                || issue.message.starts_with("no suitable constructor "))
                && analysis
                    .calls
                    .iter()
                    .any(|call| call.name_start == issue.start && call.chosen.is_some())
            {
                return false;
            }
            if issue.message.starts_with("cannot find field '")
                && analysis
                    .fields
                    .iter()
                    .any(|field| field.name_start == issue.start)
            {
                return false;
            }
            let Some(rest) = issue.message.strip_prefix("incompatible types: ") else {
                return true;
            };
            let Some((actual_text, expected_text)) = rest.split_once(" cannot be converted to ")
            else {
                return true;
            };
            let actual_text = actual_text.trim();
            let expected_text = expected_text.trim();
            let expected_base = split_type_display(expected_text).0;
            let actual_base = split_type_display(actual_text).0;
            let Some(expr) = analysis
                .exprs
                .iter()
                .find(|expr| expr.start == issue.start && expr.end == issue.end)
            else {
                return true;
            };
            if crate::types::is_unknown(expr.ty) {
                return false;
            }
            let actual_engine = crate::types::render_type(expr.ty);
            let expected = universe.parse_type_string(expected_text, &ctx, &vars);
            if crate::types::is_unknown(expected) || !type_is_resolved(&mut universe, expected) {
                return true;
            }
            if expected_base == actual_base
                || normalize_legacy_type(actual_text) == normalize_legacy_type(&actual_engine)
            {
                let expected = align_type_var_names(expr.ty, expected);
                return !universe.is_assignable(expr.ty, expected, true);
            }
            // The old string inference produced a different type than the
            // structured engine; do not report a diagnostic from stale data.
            false
        });
    }

    pub fn is_sneaky_throws_at(&self, offset: usize) -> bool {
        self.sneaky_throw_spans
            .iter()
            .any(|&(start, end)| offset >= start && offset <= end)
    }

    fn from_unit(unit: &CompilationUnit, text: &str) -> Self {
        let mut model = Self::default();
        if let Some(package) = unit.package() {
            model.package = path_name(&package.name);
            model.package_span = Some((package.span.start(), package.span.end()));
        }
        for import in &unit.imports {
            model.imports.push(import_name(import));
            model.import_decls.push(import_info(import));
        }
        if BUILTIN_FALLBACK.with(Cell::get) && PRELOAD_IMPORTS.with(Cell::get) {
            // Resolve explicitly imported external types up front so member and
            // inference lookups by simple name find them without scanning all
            // classpath/JDK archives.
            let index = crate::builtins::builtins();
            for import in &model.import_decls {
                if !import.is_static && !import.is_wildcard {
                    let _ = index.find_fqn(&import.path);
                }
            }
        }
        // First pass: type shells and member signatures, so that bodies see
        // methods, fields and nested classes declared later in the file.
        let mut declarations = Self::default();
        declarations.package = model.package.clone();
        declarations.package_span = model.package_span;
        declarations.imports = model.imports.clone();
        declarations.import_decls = model.import_decls.clone();
        declarations.declarations_only = true;
        for decl in unit.type_decls() {
            declarations.visit_type_decl(decl);
        }
        if let java_lang::ast::CompilationUnitKind::Compact(compact) = &unit.kind {
            let idx = declarations.start_type(
                "<compact>",
                SymbolKind::Class,
                (0, 0),
                (compact.span().start(), compact.span().end()),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            );
            for member in &compact.members {
                declarations.visit_class_body_decl("<compact>", idx, member);
            }
        }
        model.types = declarations.types;
        model.signatures = declarations.signatures;
        model.locals = declarations.locals;
        model.var_decls = declarations.var_decls;
        model.rebuild_local_index();
        model.predeclared_types = model.types.len();
        model.bodies_only = true;
        for decl in unit.type_decls() {
            model.visit_type_decl(decl);
        }
        if let java_lang::ast::CompilationUnitKind::Compact(compact) = &unit.kind {
            let idx = model.start_type(
                "<compact>",
                SymbolKind::Class,
                (0, 0),
                (compact.span().start(), compact.span().end()),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            );
            for member in &compact.members {
                model.visit_class_body_decl("<compact>", idx, member);
            }
        }
        crate::lombok::expand(&mut model, unit, text);
        if FLOW_ANALYSIS.with(Cell::get) {
            model.flow_issues = crate::definite::analyze(&unit, &model, text);
        }
        model.check_diagnostics();
        model.local_index = HashMap::new();
        model.rebuild_local_order();
        model
    }

    fn rebuild_local_order(&mut self) {
        let mut order: Vec<u32> = (0..self.locals.len() as u32).collect();
        order.sort_unstable_by(|&a, &b| {
            let first = &self.locals[a as usize];
            let second = &self.locals[b as usize];
            first
                .name
                .cmp(&second.name)
                .then(first.scope_start.cmp(&second.scope_start))
                .then(first.name_start.cmp(&second.name_start))
        });
        self.local_order = order;
    }

    fn rebuild_local_index(&mut self) {
        self.local_index.clear();
        for (index, local) in self.locals.iter().enumerate() {
            self.local_index
                .entry(local.name.clone())
                .or_default()
                .push(index);
        }
    }

    fn remap_repaired(&mut self, map: &crate::resilient::OffsetMap, affected: &[(usize, usize)]) {
        fn overlaps(start: usize, end: usize, affected: &[(usize, usize)]) -> bool {
            affected
                .iter()
                .any(|&(a, b)| start <= b && end.max(start) >= a)
        }
        self.repaired_spans.extend_from_slice(affected);
        if let Some((start, end)) = self.package_span {
            self.package_span = Some(map.map_span(start, end));
        }
        for import in &mut self.import_decls {
            let (start, end) = map.map_span(import.span_start, import.span_end);
            import.span_start = start;
            import.span_end = end;
        }
        self.locals.retain_mut(|local| {
            if map.is_synthetic(local.name_start, local.name_end) {
                return false;
            }
            let (ns, ne) = map.map_span(local.name_start, local.name_end);
            let (ss, se) = map.map_span(local.scope_start, local.scope_end);
            local.name_start = ns;
            local.name_end = ne;
            local.scope_start = ss;
            local.scope_end = se;
            true
        });
        self.types.retain_mut(|ty| {
            if map.is_synthetic(ty.name_start, ty.name_end) {
                return false;
            }
            let (ns, ne) = map.map_span(ty.name_start, ty.name_end);
            let (ss, se) = map.map_span(ty.span_start, ty.span_end);
            ty.name_start = ns;
            ty.name_end = ne;
            ty.span_start = ss;
            ty.span_end = se;
            ty.members.retain_mut(|member| {
                if map.is_synthetic(member.name_start, member.name_end) {
                    return false;
                }
                let (ms, me) = map.map_span(member.name_start, member.name_end);
                member.name_start = ms;
                member.name_end = me;
                true
            });
            true
        });
        self.calls.retain_mut(|call| {
            if map.is_synthetic(call.name_start, call.name_end) {
                return false;
            }
            let (ns, ne) = map.map_span(call.name_start, call.name_end);
            let (ps, pe) = map.map_span(call.paren_start, call.paren_end);
            call.name_start = ns;
            call.name_end = ne;
            call.paren_start = ps;
            call.paren_end = pe;
            let mut args = Vec::with_capacity(call.args.len());
            let mut arg_types = Vec::with_capacity(call.arg_types.len());
            for (index, &(start, end)) in call.args.iter().enumerate() {
                if map.is_synthetic(start, end) {
                    continue;
                }
                args.push(map.map_span(start, end));
                if let Some(arg_type) = call.arg_types.get(index) {
                    arg_types.push(arg_type.clone());
                }
            }
            call.args = args;
            call.arg_types = arg_types;
            true
        });
        self.field_sites.retain_mut(|site| {
            if map.is_synthetic(site.name_start, site.name_end) {
                return false;
            }
            let (ns, ne) = map.map_span(site.name_start, site.name_end);
            site.name_start = ns;
            site.name_end = ne;
            true
        });
        self.type_refs.retain_mut(|site| {
            if map.is_synthetic(site.start, site.end) {
                return false;
            }
            let (start, end) = map.map_span(site.start, site.end);
            site.start = start;
            site.end = end;
            true
        });
        self.ident_sites.retain_mut(|site| {
            if map.is_synthetic(site.start, site.end) {
                return false;
            }
            let (start, end) = map.map_span(site.start, site.end);
            site.start = start;
            site.end = end;
            true
        });
        self.var_decls.retain_mut(|decl| {
            if map.is_synthetic(decl.name_start, decl.name_end) {
                return false;
            }
            let (ns, ne) = map.map_span(decl.name_start, decl.name_end);
            let (ts, te) = map.map_span(decl.type_start, decl.type_end);
            decl.name_start = ns;
            decl.name_end = ne;
            decl.type_start = ts;
            decl.type_end = te;
            decl.init_span = decl.init_span.map(|(start, end)| map.map_span(start, end));
            true
        });
        self.signatures.retain_mut(|signature| {
            if map.is_synthetic(signature.name_start, signature.name_end) {
                return false;
            }
            let (ns, ne) = map.map_span(signature.name_start, signature.name_end);
            signature.name_start = ns;
            signature.name_end = ne;
            signature.return_type_span = signature
                .return_type_span
                .map(|(start, end)| map.map_span(start, end));
            signature.params_span = map.map_span(signature.params_span.0, signature.params_span.1);
            signature.body_span = signature
                .body_span
                .map(|(start, end)| map.map_span(start, end));
            true
        });
        for site in &mut self.throw_sites {
            let (start, end) = map.map_span(site.start, site.end);
            site.start = start;
            site.end = end;
        }
        self.flow_issues.retain_mut(|issue| {
            if map.is_synthetic(issue.start, issue.end) {
                return false;
            }
            let (start, end) = map.map_span(issue.start, issue.end);
            issue.start = start;
            issue.end = end;
            !overlaps(start, end, affected)
        });
        self.issues.retain_mut(|issue| {
            if map.is_synthetic(issue.start, issue.end) {
                return false;
            }
            let (start, end) = map.map_span(issue.start, issue.end);
            issue.start = start;
            issue.end = end;
            !overlaps(start, end, affected)
        });
        self.local_index.clear();
        self.rebuild_local_order();
    }

    fn check_diagnostics(&mut self) {
        let mut issues = Vec::new();
        let mut seen_imports: HashSet<(String, bool)> = HashSet::new();
        let mut single_types: HashMap<String, String> = HashMap::new();
        for import in &self.import_decls {
            if !seen_imports.insert((import.path.clone(), import.is_static)) {
                issues.push(Issue {
                    start: import.span_start,
                    end: import.span_end,
                    message: format!("duplicate import '{}'", import.path),
                });
                continue;
            }
            if !import.is_static && !import.is_wildcard && !import.simple_name.is_empty() {
                if let Some(previous) = single_types.get(&import.simple_name) {
                    if previous != &import.path {
                        issues.push(Issue {
                            start: import.span_start,
                            end: import.span_end,
                            message: format!(
                                "conflicting import for '{}': '{}' and '{}'",
                                import.simple_name, previous, import.path
                            ),
                        });
                    }
                } else {
                    single_types.insert(import.simple_name.clone(), import.path.clone());
                }
            }
        }
        // Local variables (including parameters) with overlapping scopes cannot
        // share a name. Disjoint sibling blocks and separate methods are fine.
        // Group by owner/name and sweep active scopes so large files stay linear.
        {
            let mut groups: HashMap<(&str, &str), Vec<usize>> = HashMap::new();
            for (index, local) in self.locals.iter().enumerate() {
                groups
                    .entry((local.name.as_str(), local.owner_type.as_str()))
                    .or_default()
                    .push(index);
            }
            let mut local_issues = Vec::new();
            for indices in groups.values_mut() {
                indices.sort_by_key(|&index| {
                    let local = &self.locals[index];
                    (local.scope_start, local.name_start)
                });
                let mut active: Vec<usize> = Vec::new();
                for &index in indices.iter() {
                    let second = &self.locals[index];
                    active.retain(|&previous| self.locals[previous].scope_end > second.scope_start);
                    for &previous in &active {
                        let first = &self.locals[previous];
                        if first.name_start == second.name_start
                            && first.name_end == second.name_end
                        {
                            continue;
                        }
                        let overlaps = first.scope_start < second.scope_end
                            && second.scope_start < first.scope_end;
                        if !overlaps {
                            continue;
                        }
                        let duplicate = if first.name_start > second.name_start {
                            first
                        } else {
                            second
                        };
                        local_issues.push(Issue {
                            start: duplicate.name_start,
                            end: duplicate.name_end,
                            message: format!("duplicate local variable '{}'", duplicate.name),
                        });
                    }
                    active.push(index);
                }
            }
            issues.extend(local_issues);
        }
        // Duplicate methods/constructors with the same erased parameter types.
        // Generic methods whose type parameters have different bounds erase
        // differently (`<K extends Comparable> of(K)` vs `<K> of(K)`), so a
        // pair that involves a generic method is left to the compiler.
        for ty in &self.types {
            let mut name_counts: HashMap<(bool, &str), usize> = HashMap::new();
            for member in &ty.members {
                let is_constructor = member.kind == SymbolKind::Constructor;
                if !is_constructor && member.kind != SymbolKind::Method {
                    continue;
                }
                *name_counts
                    .entry((is_constructor, member.name.as_str()))
                    .or_insert(0) += 1;
            }
            if name_counts.values().all(|&count| count < 2) {
                continue;
            }
            let mut seen: HashMap<(bool, String, Vec<String>), (usize, usize, bool)> =
                HashMap::new();
            for member in &ty.members {
                let is_constructor = member.kind == SymbolKind::Constructor;
                if !is_constructor && member.kind != SymbolKind::Method {
                    continue;
                }
                if name_counts
                    .get(&(is_constructor, member.name.as_str()))
                    .is_none_or(|&count| count < 2)
                {
                    continue;
                }
                let Some(params) = normalized_parameter_types(&member.detail) else {
                    continue;
                };
                let generic = !member.type_params.is_empty();
                let key = (is_constructor, member.name.clone(), params);
                if let Some(&(previous_start, previous_end, previous_generic)) = seen.get(&key) {
                    if generic || previous_generic {
                        continue;
                    }
                    let (start, end) = if member.name_start >= previous_start {
                        (member.name_start, member.name_end)
                    } else {
                        (previous_start, previous_end)
                    };
                    let rendered = key.2.join(", ");
                    let label = if is_constructor {
                        "constructor"
                    } else {
                        "method"
                    };
                    issues.push(Issue {
                        start,
                        end,
                        message: format!("duplicate {label} '{}({rendered})'", member.name),
                    });
                } else {
                    seen.insert(key, (member.name_start, member.name_end, generic));
                }
            }
        }
        // The structured type engine replaces the legacy string-based member,
        // field and call-argument checks for analyzed open documents.
        if STRUCTURED_ANALYSIS.with(Cell::get) {
            self.issues.extend(issues);
            return;
        }
        // Unresolved member accesses on types whose hierarchy is fully visible
        // in this document. External supertypes make a type open-world and are
        // skipped to avoid false positives against libraries/workspace code.
        for call in &self.calls {
            if call.is_constructor || call.receiver_chain.is_none() {
                continue;
            }
            let Some(display) = call
                .target_display
                .as_deref()
                .or(call.target_type.as_deref())
            else {
                continue;
            };
            if display.ends_with("[]") {
                continue;
            }
            let base = qualified_type_head(display);
            if base.is_empty()
                || is_primitive_type(base)
                || self.find_type_at(base, call.name_start).is_none()
            {
                continue;
            }
            if self.closed_world_has_member_at(base, call.name_start, &call.name) == Some(false) {
                issues.push(Issue {
                    start: call.name_start,
                    end: call.name_end,
                    message: format!("cannot find method '{}' in '{}'", call.name, base),
                });
            }
        }
        for site in &self.field_sites {
            let Some(display) = site
                .target_display
                .as_deref()
                .or(site.target_type.as_deref())
            else {
                continue;
            };
            if display.ends_with("[]") {
                continue;
            }
            let base = qualified_type_head(display);
            if base.is_empty()
                || is_primitive_type(base)
                || self.find_type_at(base, site.name_start).is_none()
            {
                continue;
            }
            if self
                .find_type_in_scope(&site.name, site.name_start)
                .is_some()
            {
                continue;
            }
            if self.closed_world_has_member_at(base, site.name_start, &site.name) == Some(false) {
                issues.push(Issue {
                    start: site.name_start,
                    end: site.name_end,
                    message: format!("cannot find field '{}' in '{}'", site.name, base),
                });
            }
        }
        for call in &self.calls {
            self.check_call_arguments(call, &mut issues);
        }
        self.issues.extend(issues);
    }

    fn check_call_arguments(&self, call: &CallSite, issues: &mut Vec<Issue>) {
        let Some(display) = call
            .target_display
            .as_deref()
            .or(call.target_type.as_deref())
        else {
            return;
        };
        if display.trim_end().ends_with("[]") {
            return;
        }
        let (base, _) = split_type_display(display);
        if base.is_empty() || is_primitive_type(base) {
            return;
        }
        let wanted_kind = if call.is_constructor {
            SymbolKind::Constructor
        } else {
            SymbolKind::Method
        };
        let Some(members) =
            self.closed_world_members_for_call(display, call.name_start, &call.name, wanted_kind)
        else {
            return;
        };
        let candidates: Vec<&MemberType> = members.iter().collect();
        let arg_count = call.args.len().max(call.arg_types.len());
        if candidates.is_empty() {
            if call.is_constructor
                && call.name == base
                && arg_count > 0
                && let Some(ty) = self.find_type_at(base, call.name_start)
                && !ty
                    .members
                    .iter()
                    .any(|member| member.kind == SymbolKind::Constructor)
            {
                issues.push(Issue {
                    start: call.name_start,
                    end: call.paren_end.max(call.name_end),
                    message: format!(
                        "no suitable constructor for '{base}' with {arg_count} argument(s)"
                    ),
                });
            }
            return;
        }
        let mut arity_match = false;
        for candidate in &candidates {
            let params = member_parameter_types(&candidate.detail);
            let has_varargs = params.last().is_some_and(|(_, varargs)| *varargs);
            let expected_len = params.len();
            let arity_ok = if has_varargs {
                arg_count >= expected_len.saturating_sub(1)
            } else {
                arg_count == expected_len
            };
            if !arity_ok {
                continue;
            }
            arity_match = true;
            let mut types_ok = true;
            for index in 0..arg_count {
                let Some(actual) = call.arg_types.get(index).and_then(|arg| arg.as_ref()) else {
                    continue;
                };
                let (param_type, varargs_element) = if index < expected_len {
                    let (param_type, is_varargs) = &params[index];
                    (
                        param_type.as_str(),
                        *is_varargs && index + 1 == expected_len,
                    )
                } else if has_varargs {
                    let (param_type, _) = params.last().unwrap();
                    (param_type.as_str(), true)
                } else {
                    types_ok = false;
                    break;
                };
                if varargs_element
                    && (actual.trim_end().ends_with("[]") || actual.trim_end().ends_with("..."))
                {
                    continue;
                }
                if self.types_incompatible(actual, param_type) {
                    types_ok = false;
                    break;
                }
            }
            if types_ok {
                return;
            }
        }
        let end = call.paren_end.max(call.name_end);
        let message = if !arity_match {
            if call.is_constructor {
                format!(
                    "no suitable constructor for '{}' with {} argument(s)",
                    call.name, arg_count
                )
            } else {
                format!(
                    "no suitable method '{}' for {} argument(s)",
                    call.name, arg_count
                )
            }
        } else {
            let args_desc = call
                .arg_types
                .iter()
                .map(|arg| arg.as_deref().unwrap_or("?"))
                .collect::<Vec<_>>()
                .join(", ");
            if call.is_constructor {
                format!(
                    "no suitable constructor for '{}' with arguments ({args_desc})",
                    call.name
                )
            } else {
                format!(
                    "no suitable method '{}' for arguments ({args_desc})",
                    call.name
                )
            }
        };
        issues.push(Issue {
            start: call.name_start,
            end,
            message,
        });
    }

    fn closed_world_members_for_call(
        &self,
        type_display: &str,
        offset: usize,
        member_name: &str,
        member_kind: SymbolKind,
    ) -> Option<Vec<MemberType>> {
        let (_, args) = split_type_display(type_display);
        let base = qualified_type_head(type_display).to_owned();
        let args: Vec<String> = args.to_vec();
        let mut out = Vec::new();
        let mut visited = Vec::new();
        self.collect_closed_world_members_at(
            &base,
            &args,
            offset,
            member_name,
            member_kind,
            &mut visited,
            &mut out,
        )?;
        Some(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_closed_world_members_at(
        &self,
        base: &str,
        args: &[String],
        offset: usize,
        member_name: &str,
        member_kind: SymbolKind,
        visited: &mut Vec<String>,
        out: &mut Vec<MemberType>,
    ) -> Option<()> {
        if base == "Object" {
            for member in object_member_types() {
                if member.kind == member_kind && member.name == member_name {
                    push_unique_member(out, member);
                }
            }
            return Some(());
        }
        if matches!(base, "Enum" | "Record" | "Annotation") {
            return None;
        }
        if visited.iter().any(|name| name == base) {
            return Some(());
        }
        visited.push(base.to_owned());
        let ty = self.find_type_at(base, offset)?;
        let mut substitutions = HashMap::new();
        for (param, arg) in ty.type_params.iter().zip(args.iter()) {
            substitutions.insert(param.clone(), arg.clone());
        }
        for member in &ty.members {
            if member.name != member_name || member.kind != member_kind {
                continue;
            }
            push_unique_member(out, member.substituted(&substitutions));
        }
        if ty.supertypes.is_empty() {
            for member in object_member_types() {
                if member.kind == member_kind && member.name == member_name {
                    push_unique_member(out, member);
                }
            }
            return Some(());
        }
        if ty
            .supertypes_full
            .iter()
            .any(|full| qualified_nested_supertype(full))
        {
            return None;
        }
        for supertype in &ty.supertypes_full {
            let resolved = substitute_type(supertype, &substitutions);
            let (super_base, super_args) = split_type_display(&resolved);
            let super_base = super_base.to_owned();
            let super_args: Vec<String> = super_args.to_vec();
            if self.find_type_at(&super_base, offset).is_none() {
                return None;
            }
            self.collect_closed_world_members_at(
                &super_base,
                &super_args,
                offset,
                member_name,
                member_kind,
                visited,
                out,
            )?;
        }
        Some(())
    }

    fn check_incompatible_types(
        &mut self,
        actual_display: &str,
        expected_display: &str,
        span: Span,
    ) {
        if !self.types_incompatible(actual_display, expected_display) {
            return;
        }
        self.issues.push(Issue {
            start: span.start(),
            end: span.end(),
            message: format!(
                "incompatible types: {} cannot be converted to {}",
                actual_display.trim(),
                expected_display.trim()
            ),
        });
    }

    fn external_members_if_enabled(&self, type_display: &str) -> Option<Vec<MemberType>> {
        if !BUILTIN_FALLBACK.with(Cell::get) {
            return None;
        }
        if let Some(cached) = self
            .legacy_members_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(type_display)
            .cloned()
        {
            return cached;
        }
        let resolved =
            if let Some(members) = crate::semantic::members_for_model(self, type_display, true) {
                Some(members)
            } else {
                Some(crate::builtins::builtins().all_members_with_inherited_for(type_display))
            };
        self.legacy_members_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(type_display.to_owned(), resolved.clone());
        resolved
    }

    fn expected_type_known(&self, base: &str) -> bool {
        if self.find_type(base).is_some() {
            return true;
        }
        if BUILTIN_FALLBACK.with(Cell::get) {
            if crate::semantic::has_type_for_model(self, base) {
                return true;
            }
            return crate::builtins::builtins().find_type(base).is_some();
        }
        false
    }

    fn is_type_variable(&self, name: &str) -> bool {
        !name.is_empty()
            && name
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_uppercase())
            && self.types.iter().any(|ty| {
                ty.type_params.iter().any(|param| param == name)
                    || ty
                        .members
                        .iter()
                        .any(|member| member.type_params.iter().any(|param| param == name))
            })
    }

    fn supertypes_for(&self, name: &str) -> Option<Vec<String>> {
        if let Some(cached) = self
            .legacy_supertypes_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .cloned()
        {
            return cached;
        }
        let resolved = self.supertypes_for_uncached(name);
        self.legacy_supertypes_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.to_owned(), resolved.clone());
        resolved
    }

    fn supertypes_for_uncached(&self, name: &str) -> Option<Vec<String>> {
        if let Some(ty) = self.find_type(name) {
            if ty
                .supertypes_full
                .iter()
                .any(|full| qualified_nested_supertype(full))
                || ty.supertypes.iter().any(|parent| parent == &ty.name)
            {
                // A qualified nested supertype or a self-name from an outer
                // member type is not resolved by simple name.
                return None;
            }
            return Some(ty.supertypes.clone());
        }
        if let Some((simple, full)) = crate::semantic::supertypes_for_model(self, name) {
            if full.iter().any(|full| qualified_nested_supertype(full))
                || simple.iter().any(|parent| parent == name)
            {
                return None;
            }
            return Some(simple);
        }
        if BUILTIN_FALLBACK.with(Cell::get) {
            let builtin = crate::builtins::builtins().find_type(name)?;
            if builtin
                .supertypes_full
                .iter()
                .any(|full| qualified_nested_supertype(full))
            {
                return None;
            }
            return Some(builtin.supertypes.clone());
        }
        None
    }

    /// Collects the type and all its transitive supertypes when every link of
    /// the hierarchy is known from the document or the embedded JDK index.
    /// Returns `None` for open-world types with unknown external supertypes.
    fn known_ancestors(&self, type_name: &str) -> Option<Vec<String>> {
        let mut ancestors = Vec::new();
        let mut stack = vec![type_name.to_owned()];
        let mut visited = HashSet::new();
        while let Some(current) = stack.pop() {
            if !visited.insert(current.clone()) {
                continue;
            }
            ancestors.push(current.clone());
            let supertypes = self.supertypes_for(&current)?;
            // Push in reverse so the extends class is visited before interfaces.
            for parent in supertypes.into_iter().rev() {
                stack.push(parent);
            }
        }
        Some(ancestors)
    }

    /// Conservative assignability check: only returns `true` for clearly
    /// incompatible types (unknown external types are treated as compatible).
    fn types_incompatible(&self, actual_display: &str, expected_display: &str) -> bool {
        if actual_display.trim() == expected_display.trim() {
            return false;
        }
        let normalize = |display: &str| {
            let trimmed = display.trim();
            match trimmed.strip_suffix("...") {
                Some(element) => format!("{}[]", element.trim()),
                None => trimmed.to_owned(),
            }
        };
        let actual_normalized = normalize(actual_display);
        let expected_normalized = normalize(expected_display);
        let actual_trimmed = actual_normalized.as_str();
        let expected_trimmed = expected_normalized.as_str();
        if actual_trimmed.is_empty() || expected_trimmed.is_empty() {
            return false;
        }
        let actual_array = actual_trimmed.ends_with("[]");
        let expected_array = expected_trimmed.ends_with("[]");
        let (actual_base, _) = split_type_display(actual_trimmed);
        let (expected_base, _) = split_type_display(expected_trimmed);
        if actual_base.is_empty() || expected_base.is_empty() {
            return false;
        }
        if matches!(actual_base, "null" | "var" | "void" | "?")
            || matches!(expected_base, "null" | "var" | "void" | "?")
        {
            return false;
        }
        if self.is_type_variable(actual_base)
            || self.is_type_variable(expected_base)
            || is_short_type_variable(actual_base)
            || is_short_type_variable(expected_base)
        {
            return false;
        }
        if crate::semantic::nested_type_exists(actual_base)
            || crate::semantic::nested_type_exists(expected_base)
        {
            return false;
        }
        if qualified_nested_supertype(actual_trimmed)
            || qualified_nested_supertype(expected_trimmed)
        {
            // A nested type of another class: its hierarchy is resolved on
            // demand for members, not checked against every target here.
            return false;
        }
        if actual_array || expected_array {
            if actual_array && expected_array {
                return false;
            }
            if actual_array {
                return !matches!(expected_base, "Object" | "Cloneable" | "Serializable");
            }
            return true;
        }
        if actual_base == expected_base {
            return false;
        }
        let numeric_primitive = |name: &str| {
            matches!(
                name,
                "byte" | "short" | "int" | "long" | "float" | "double" | "char"
            )
        };
        let numeric_wrapper = |name: &str| {
            matches!(
                name,
                "Byte" | "Short" | "Integer" | "Long" | "Float" | "Double" | "Character"
            )
        };
        if actual_base == "boolean" {
            return !(expected_base == "Boolean"
                || matches!(expected_base, "Object" | "Serializable" | "Comparable"));
        }
        if numeric_primitive(actual_base) {
            return !(numeric_primitive(expected_base)
                || numeric_wrapper(expected_base)
                || matches!(
                    expected_base,
                    "Object" | "Number" | "Comparable" | "Serializable"
                ));
        }
        if expected_base == "boolean" {
            return actual_base != "Boolean";
        }
        if numeric_primitive(expected_base) {
            if numeric_wrapper(actual_base) {
                return false;
            }
            if actual_base == "Boolean" {
                return true;
            }
            return self.expected_type_known(actual_base);
        }
        // Both sides are reference types.
        if matches!(expected_base, "Object" | "Serializable" | "Cloneable") {
            return false;
        }
        let Some(ancestors) = self.known_ancestors(actual_base) else {
            return false;
        };
        if ancestors.iter().any(|ancestor| ancestor == expected_base) {
            return false;
        }
        if !self.expected_type_known(expected_base) {
            return false;
        }
        true
    }

    pub fn closed_world_has_member_at(
        &self,
        type_name: &str,
        offset: usize,
        member_name: &str,
    ) -> Option<bool> {
        let mut visited = Vec::new();
        let mut found = false;
        self.collect_closed_world_member_check(
            type_name,
            offset,
            member_name,
            &mut visited,
            &mut found,
        )?;
        Some(found)
    }

    fn collect_closed_world_member_check(
        &self,
        type_name: &str,
        offset: usize,
        member_name: &str,
        visited: &mut Vec<String>,
        found: &mut bool,
    ) -> Option<()> {
        const OBJECT_METHODS: &[&str] = &[
            "equals",
            "hashCode",
            "toString",
            "getClass",
            "notify",
            "notifyAll",
            "wait",
            "clone",
            "finalize",
        ];
        let simple = last_segment(type_name);
        if simple == "Object" {
            if let Some(ty) = self.find_type_at(simple, offset)
                && ty.members.iter().any(|member| member.name == member_name)
            {
                *found = true;
            } else if OBJECT_METHODS.contains(&member_name) {
                *found = true;
            }
            return Some(());
        }
        if matches!(simple, "Enum" | "Record" | "Annotation") {
            return None;
        }
        if visited.iter().any(|name| name == simple) {
            return Some(());
        }
        visited.push(simple.to_owned());
        let ty = self.find_type_at(simple, offset)?;
        if ty.members.iter().any(|member| member.name == member_name) {
            *found = true;
            return Some(());
        }
        if ty.supertypes.is_empty() {
            if OBJECT_METHODS.contains(&member_name) {
                *found = true;
            }
            return Some(());
        }
        if ty
            .supertypes_full
            .iter()
            .any(|full| qualified_nested_supertype(full))
        {
            return None;
        }
        for supertype in &ty.supertypes_full {
            let (base, _) = split_type_display(supertype);
            let super_simple = last_segment(base);
            if super_simple == simple && base != ty.name {
                return None;
            }
            if self.find_type_at(super_simple, offset).is_none() {
                return None;
            }
            self.collect_closed_world_member_check(
                super_simple,
                offset,
                member_name,
                visited,
                found,
            )?;
        }
        Some(())
    }

    pub fn is_repaired_span(&self, start: usize, end: usize) -> bool {
        self.repaired_spans
            .iter()
            .any(|&(a, b)| start <= b && end.max(start) >= a)
    }

    pub fn local_decl_at(&self, name_start: usize, name_end: usize) -> Option<&LocalSymbol> {
        self.locals
            .iter()
            .find(|local| local.name_start == name_start && local.name_end == name_end)
    }

    pub fn resolve_local(&self, name: &str, offset: usize) -> Option<&LocalSymbol> {
        let smaller_scope = |first: &LocalSymbol, second: &LocalSymbol| {
            (
                first.scope_end.saturating_sub(first.scope_start),
                std::cmp::Reverse(first.name_start),
            ) < (
                second.scope_end.saturating_sub(second.scope_start),
                std::cmp::Reverse(second.name_start),
            )
        };
        if !self.local_index.is_empty() {
            let group = self.local_index.get(name)?;
            let before = group.partition_point(|&index| {
                self.locals
                    .get(index)
                    .is_some_and(|local| local.scope_start <= offset)
            });
            let mut best: Option<&LocalSymbol> = None;
            for &index in group[..before].iter().rev() {
                let Some(local) = self.locals.get(index) else {
                    continue;
                };
                if local.scope_start <= offset
                    && offset <= local.scope_end
                    && best.is_none_or(|current| smaller_scope(local, current))
                {
                    best = Some(local);
                    break;
                }
            }
            return best;
        }
        if !self.local_order.is_empty() {
            let start = self
                .local_order
                .partition_point(|&index| self.locals[index as usize].name.as_str() < name);
            let end = start
                + self.local_order[start..]
                    .partition_point(|&index| self.locals[index as usize].name.as_str() == name);
            let group = &self.local_order[start..end];
            let before =
                group.partition_point(|&index| self.locals[index as usize].scope_start <= offset);
            let mut best: Option<&LocalSymbol> = None;
            for &index in group[..before].iter().rev() {
                let local = &self.locals[index as usize];
                if local.scope_start <= offset
                    && offset <= local.scope_end
                    && best.is_none_or(|current| smaller_scope(local, current))
                {
                    best = Some(local);
                    // Scopes of equal-name declarations are nested or disjoint:
                    // the latest containing declaration is the innermost one.
                    break;
                }
            }
            return best;
        }
        self.locals
            .iter()
            .filter(|local| {
                local.name == name && local.scope_start <= offset && offset <= local.scope_end
            })
            .min_by_key(|local| {
                (
                    local.scope_end.saturating_sub(local.scope_start),
                    std::cmp::Reverse(local.name_start),
                )
            })
    }

    pub fn find_type(&self, name: &str) -> Option<&TypeInfo> {
        if let Some(found) = self.types.iter().find(|ty| ty.name == name) {
            return Some(found);
        }
        if name.contains('.') {
            let (outer, inner) = name.rsplit_once('.')?;
            let outer = self.find_type(outer)?;
            return self.types.iter().find(|ty| {
                type_simple_name(&ty.name) == inner
                    && !ty.name.starts_with('<')
                    && ty.span_start >= outer.span_start
                    && ty.span_end <= outer.span_end
                    && (ty.span_start > outer.span_start || ty.span_end < outer.span_end)
            });
        }
        self.types.iter().find(|ty| ty.name == name)
    }

    /// Resolves a type name as seen from `offset`, preferring the innermost
    /// enclosing type declaration. Needed when several nested classes in the
    /// same file share a simple name (common in benchmarks/tests).
    pub fn find_type_at(&self, name: &str, offset: usize) -> Option<&TypeInfo> {
        self.find_type_in_scope(name, offset)
    }

    pub fn find_type_in_scope(&self, name: &str, offset: usize) -> Option<&TypeInfo> {
        if let Some((outer, inner)) = name.rsplit_once('.') {
            let outer = self.find_type_in_scope(outer, offset)?;
            return self.types.iter().find(|ty| {
                type_simple_name(&ty.name) == inner
                    && !ty.name.starts_with('<')
                    && ty.span_start >= outer.span_start
                    && ty.span_end <= outer.span_end
                    && (ty.span_start > outer.span_start || ty.span_end < outer.span_end)
            });
        }
        let simple = type_simple_name(name);
        let mut scopes: Vec<&TypeInfo> = self
            .types
            .iter()
            .filter(|ty| {
                !ty.name.starts_with('<') && ty.span_start <= offset && offset <= ty.span_end
            })
            .collect();
        scopes.sort_by_key(|ty| ty.span_end.saturating_sub(ty.span_start));
        for scope in scopes {
            if type_simple_name(&scope.name) == simple {
                return Some(scope);
            }
            if let Some(found) = self
                .types
                .iter()
                .filter(|ty| {
                    !ty.name.starts_with('<')
                        && type_simple_name(&ty.name) == simple
                        && ty.span_start >= scope.span_start
                        && ty.span_end <= scope.span_end
                        && (ty.span_start > scope.span_start || ty.span_end < scope.span_end)
                })
                .min_by_key(|ty| ty.span_end.saturating_sub(ty.span_start))
            {
                return Some(found);
            }
        }
        self.find_type(name)
    }

    /// Finds the declared type of a local, parameter or field visible at `offset`.
    pub fn variable_type(&self, name: &str, offset: usize) -> Option<String> {
        self.variable_type_display(name, offset)
            .map(|display| split_type_display(&display).0.to_owned())
            .filter(|base| !base.is_empty())
    }

    /// Like [`variable_type`], but keeps generic arguments and array dimensions.
    pub fn variable_type_display(&self, name: &str, offset: usize) -> Option<String> {
        if let Some(local) = self.resolve_local(name, offset) {
            if local.type_name.is_empty() || local.type_display == "var" {
                return None;
            }
            return Some(local.type_display.clone());
        }
        let mut enclosing: Vec<&TypeInfo> = self
            .types
            .iter()
            .filter(|ty| ty.span_start <= offset && offset <= ty.span_end)
            .collect();
        enclosing.sort_by_key(|ty| ty.span_end.saturating_sub(ty.span_start));
        for ty in enclosing {
            if let Some(member) = ty.members.iter().find(|member| {
                member.name == name
                    && matches!(member.kind, SymbolKind::Field | SymbolKind::Enum)
                    && !member.type_name.is_empty()
            }) {
                return Some(if member.type_display.is_empty() {
                    member.type_name.clone()
                } else {
                    member.type_display.clone()
                });
            }
            if let Some(member) = ty.members.iter().find(|member| {
                member.name == name
                    && matches!(member.kind, SymbolKind::Field)
                    && !member.type_name.is_empty()
            }) {
                return Some(if member.type_display.is_empty() {
                    member.type_name.clone()
                } else {
                    member.type_display.clone()
                });
            }
        }
        if self.find_type(name).is_some() {
            return Some(name.to_owned());
        }
        None
    }

    /// Members of a rendered type (e.g. `List<String>` or `Box<User>`),
    /// including inherited members, with type variables substituted.
    pub fn members_with_inherited_for(&self, type_display: &str) -> Vec<MemberType> {
        let mut result = Vec::new();
        let mut visited = Vec::new();
        let mut seen = HashSet::new();
        self.collect_generic_members(
            type_display,
            &mut visited,
            &mut result,
            &mut seen,
            None,
            false,
        );
        result
    }

    /// All overloads of a rendered type, including inherited members, with
    /// type variables substituted.
    pub fn all_members_with_inherited_for(&self, type_display: &str) -> Vec<MemberType> {
        let mut result = Vec::new();
        let mut visited = Vec::new();
        let mut seen = HashSet::new();
        self.collect_generic_members(
            type_display,
            &mut visited,
            &mut result,
            &mut seen,
            None,
            true,
        );
        result
    }

    fn inherited_members_named(&self, type_display: &str, name: &str) -> Vec<MemberType> {
        let mut result = Vec::new();
        let mut visited = Vec::new();
        let mut seen = HashSet::new();
        self.collect_generic_members(
            type_display,
            &mut visited,
            &mut result,
            &mut seen,
            Some(name),
            true,
        );
        result
    }

    fn collect_generic_members(
        &self,
        type_display: &str,
        visited: &mut Vec<String>,
        out: &mut Vec<MemberType>,
        seen: &mut HashSet<(String, SymbolKind, String)>,
        name_filter: Option<&str>,
        keep_overloads: bool,
    ) {
        let (_, args) = split_type_display(type_display);
        let base = qualified_type_head(type_display);
        if base.is_empty() || visited.iter().any(|name| name == base) {
            return;
        }
        visited.push(base.to_owned());
        let Some(ty) = self.find_type(base) else {
            return;
        };
        let mut substitutions = HashMap::new();
        for (param, arg) in ty.type_params.iter().zip(args.iter()) {
            substitutions.insert(param.clone(), arg.clone());
        }
        for member in &ty.members {
            if name_filter.is_some_and(|name| member.name != name) {
                continue;
            }
            let member = member.substituted(&substitutions);
            let key = if keep_overloads {
                (member.name.clone(), member.kind, member.detail.clone())
            } else {
                (member.name.clone(), member.kind, String::new())
            };
            if seen.insert(key) {
                out.push(member);
            }
        }
        for supertype in &ty.supertypes_full {
            let resolved = substitute_type(supertype, &substitutions);
            self.collect_generic_members(
                &resolved,
                visited,
                out,
                seen,
                name_filter,
                keep_overloads,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start_type(
        &mut self,
        name: &str,
        kind: SymbolKind,
        name_span: (usize, usize),
        decl_span: (usize, usize),
        supertypes: Vec<String>,
        supertypes_full: Vec<String>,
        type_params: Vec<String>,
        type_param_bounds: Vec<Vec<String>>,
    ) -> usize {
        if self.bodies_only
            && let Some(index) = self
                .types
                .iter()
                .position(|ty| ty.span_start == decl_span.0 && ty.span_end == decl_span.1)
        {
            return index;
        }
        let mut stored_name = name.to_owned();
        if self.types.iter().any(|ty| ty.name == stored_name) {
            let base = stored_name;
            let mut suffix = 2;
            loop {
                let candidate = format!("{base}#{suffix}");
                if !self.types.iter().any(|ty| ty.name == candidate) {
                    stored_name = candidate;
                    break;
                }
                suffix += 1;
            }
        }
        let index = self.types.len();
        self.types.push(TypeInfo {
            name: stored_name,
            kind,
            name_start: name_span.0,
            name_end: name_span.1,
            span_start: decl_span.0,
            span_end: decl_span.1,
            supertypes,
            supertypes_full,
            type_params,
            type_param_bounds,
            members: Vec::new(),
            is_final: false,
            is_abstract: false,
            is_sealed: false,
            is_non_sealed: false,
            is_static_type: false,
            is_public: false,
            is_protected: false,
            is_private: false,
        });
        index
    }

    fn add_member(&mut self, type_index: usize, member: MemberType) {
        if self.bodies_only && type_index < self.predeclared_types {
            return;
        }
        if let Some(ty) = self.types.get_mut(type_index) {
            ty.members.push(member);
        }
    }

    fn add_local(
        &mut self,
        owner: &str,
        name: &java_lang::Ident,
        type_name: String,
        type_display: String,
        scope_start: usize,
        scope_end: usize,
        detail_suffix: &str,
    ) {
        let _ = detail_suffix;
        let index = self.locals.len();
        self.locals.push(LocalSymbol {
            name: name.name.clone(),
            type_name,
            type_display: type_display.clone(),
            detail: format!("{type_display} {}", name.name),
            name_start: name.span.start(),
            name_end: name.span.end(),
            scope_start,
            scope_end,
            owner_type: owner.to_owned(),
        });
        self.local_index
            .entry(name.name.clone())
            .or_default()
            .push(index);
    }

    fn record_type(&mut self, ty: &Type) {
        if self.declarations_only {
            return;
        }
        match ty {
            Type::Primitive(_) | Type::Void(_) => {}
            Type::Reference(reference) => match reference {
                ReferenceType::TypeVar(_) => {}
                ReferenceType::Array(array) => self.record_type(&array.elem_type),
                ReferenceType::ClassOrInterfaceType(class_type) => {
                    self.record_path(&class_type.path)
                }
            },
        }
    }

    fn record_path(&mut self, path: &java_lang::ast::Path) {
        if self.declarations_only {
            return;
        }
        if let Some(last) = path.segments.last() {
            let full_path = path
                .segments
                .iter()
                .map(|segment| segment.ident.name.as_str())
                .collect::<Vec<_>>()
                .join(".");
            let name = last.ident.name.clone();
            self.type_refs.push(TypeRefSite {
                name,
                full_path,
                start: last.ident.span.start(),
                end: last.ident.span.end(),
            });
        }
        for segment in &path.segments {
            if let Some(args) = &segment.args {
                self.record_type_args(args);
            }
        }
    }

    fn record_type_args(&mut self, args: &java_lang::ast::TypeArguments) {
        for arg in &args.args {
            match arg {
                java_lang::ast::TypeArgument::Type(ty) => self.record_type(ty),
                java_lang::ast::TypeArgument::Wildcard(wildcard) => {
                    if let Some(bound) = &wildcard.bound {
                        match bound {
                            java_lang::ast::WildcardBound::Extends(ty)
                            | java_lang::ast::WildcardBound::Super(ty) => self.record_type(ty),
                        }
                    }
                }
            }
        }
    }

    fn record_annotation(&mut self, annotation: &java_lang::ast::Annotation) {
        self.record_path(annotation.path());
        match annotation {
            java_lang::ast::Annotation::Marker { .. } => {}
            java_lang::ast::Annotation::SingleElement { value, .. } => {
                self.record_element_value(value);
            }
            java_lang::ast::Annotation::Normal { pairs, .. } => {
                for pair in pairs {
                    self.record_element_value(&pair.value);
                }
            }
        }
    }

    fn record_element_value(&mut self, value: &java_lang::ast::ElementValue) {
        match value {
            java_lang::ast::ElementValue::Expr(expr) => self.record_annotation_expr(expr),
            java_lang::ast::ElementValue::Array { values, .. } => {
                for inner in values {
                    self.record_element_value(inner);
                }
            }
            java_lang::ast::ElementValue::Annotation(annotation) => {
                self.record_annotation(annotation)
            }
        }
    }

    fn record_annotation_expr(&mut self, expr: &Expr) {
        match expr {
            Expr::Ident(ident) => self.record_ident_site(ident),
            Expr::Paren { expr, .. } => self.record_annotation_expr(expr),
            Expr::ClassLit { type_expr, .. } => self.record_type(type_expr),
            Expr::Unary(unary) => self.record_annotation_expr(&unary.expr),
            Expr::Binary(binary) => {
                self.record_annotation_expr(&binary.left);
                self.record_annotation_expr(&binary.right);
            }
            Expr::Conditional(conditional) => {
                self.record_annotation_expr(&conditional.cond);
                self.record_annotation_expr(&conditional.then_expr);
                self.record_annotation_expr(&conditional.else_expr);
            }
            Expr::Cast(cast) => {
                self.record_type(&cast.target_type);
                self.record_annotation_expr(&cast.expr);
            }
            Expr::ArrayInit(init) => {
                for element in &init.elements {
                    self.record_annotation_expr(element);
                }
            }
            Expr::FieldAccess(access) => self.record_annotation_expr(&access.target),
            _ => {}
        }
    }

    fn record_modifiers(&mut self, modifiers: &[java_lang::ast::Modifier]) {
        for modifier in modifiers {
            if let java_lang::ast::Modifier::Annotation(annotation) = modifier {
                self.record_annotation(annotation);
            }
        }
    }

    fn record_type_params(&mut self, params: &Option<java_lang::ast::TypeParameters>) {
        let Some(params) = params else {
            return;
        };
        for param in &params.params {
            for annotation in &param.annotations {
                self.record_annotation(annotation);
            }
            if let Some(bound) = &param.bound {
                self.record_path(&bound.first);
                for additional in &bound.additional {
                    self.record_path(additional);
                }
            }
        }
    }

    fn record_ident_site(&mut self, ident: &java_lang::Ident) {
        if self.declarations_only || self.suppress_ident_sites || ident.name.is_empty() {
            return;
        }
        self.ident_sites.push(IdentSite {
            name: ident.name.clone(),
            start: ident.span.start(),
            end: ident.span.end(),
        });
    }

    fn record_pattern(&mut self, pattern: &java_lang::ast::Pattern) {
        match pattern {
            java_lang::ast::Pattern::TypePattern(type_pattern) => {
                for annotation in &type_pattern.annotations {
                    self.record_annotation(annotation);
                }
                self.record_type(&type_pattern.ty);
            }
            java_lang::ast::Pattern::RecordPattern(record_pattern) => {
                self.record_type(&record_pattern.record_type);
                for component in &record_pattern.components {
                    self.record_pattern(component);
                }
            }
            java_lang::ast::Pattern::Unnamed(_) => {}
        }
    }

    fn visit_type_decl(&mut self, decl: &TypeDecl) {
        match decl {
            TypeDecl::Class(class) => self.visit_class(class),
            TypeDecl::Interface(interface) => self.visit_interface(interface),
            TypeDecl::Enum(enum_decl) => self.visit_enum(enum_decl),
            TypeDecl::Record(record) => self.visit_record(record),
            TypeDecl::AnnotationType(annotation) => self.visit_annotation(annotation),
            TypeDecl::Empty(_) => {}
        }
    }

    fn visit_class(&mut self, class: &ClassDecl) {
        self.record_modifiers(&class.modifiers);
        self.record_type_params(&class.type_params);
        let mut supertypes = Vec::new();
        let mut supertypes_full = Vec::new();
        if let Some(extends) = &class.extends_clause {
            self.record_type(&extends.supertype);
            supertypes.push(base_type_name(&extends.supertype));
            supertypes_full.push(type_display(&extends.supertype));
        }
        if let Some(implements) = &class.implements_clause {
            for supertype in &implements.supertypes {
                self.record_type(supertype);
            }
            supertypes.extend(implements.supertypes.iter().map(base_type_name));
            supertypes_full.extend(implements.supertypes.iter().map(type_display));
        }
        if let Some(permits) = &class.permits_clause {
            for ty in &permits.types {
                self.record_type(ty);
            }
        }
        let type_index = self.start_type(
            &class.name.name,
            SymbolKind::Class,
            span_tuple(class.name.span()),
            span_tuple(class.span()),
            supertypes,
            supertypes_full,
            type_param_names(&class.type_params),
            type_param_bounds(&class.type_params),
        );
        let (vis_pub, vis_prot, vis_priv) = member_visibility(&class.modifiers);
        self.types[type_index].is_public = vis_pub;
        self.types[type_index].is_protected = vis_prot;
        self.types[type_index].is_private = vis_priv;
        self.types[type_index].is_final = class
            .modifiers
            .iter()
            .any(|m| matches!(m, java_lang::ast::Modifier::Final(_)));
        self.types[type_index].is_abstract = class
            .modifiers
            .iter()
            .any(|m| matches!(m, java_lang::ast::Modifier::Abstract(_)));
        self.types[type_index].is_sealed = class
            .modifiers
            .iter()
            .any(|m| matches!(m, java_lang::ast::Modifier::Sealed(_)));
        self.types[type_index].is_non_sealed = class
            .modifiers
            .iter()
            .any(|m| matches!(m, java_lang::ast::Modifier::NonSealed(_)));
        self.types[type_index].is_static_type = class
            .modifiers
            .iter()
            .any(|m| matches!(m, java_lang::ast::Modifier::Static(_)));
        let owner = self.types[type_index].name.clone();
        for member in &class.body.declarations {
            self.visit_class_body_decl(&owner, type_index, member);
        }
    }

    fn visit_interface(&mut self, interface: &InterfaceDecl) {
        self.record_modifiers(&interface.modifiers);
        self.record_type_params(&interface.type_params);
        let mut supertypes = Vec::new();
        let mut supertypes_full = Vec::new();
        if let Some(extends) = &interface.extends_clause {
            for supertype in &extends.supertypes {
                self.record_type(supertype);
            }
            supertypes.extend(extends.supertypes.iter().map(base_type_name));
            supertypes_full.extend(extends.supertypes.iter().map(type_display));
        }
        if let Some(permits) = &interface.permits_clause {
            for ty in &permits.types {
                self.record_type(ty);
            }
        }
        let type_index = self.start_type(
            &interface.name.name,
            SymbolKind::Interface,
            span_tuple(interface.name.span()),
            span_tuple(interface.span()),
            supertypes,
            supertypes_full,
            type_param_names(&interface.type_params),
            type_param_bounds(&interface.type_params),
        );
        let (vis_pub, vis_prot, vis_priv) = member_visibility(&interface.modifiers);
        self.types[type_index].is_public = vis_pub;
        self.types[type_index].is_protected = vis_prot;
        self.types[type_index].is_private = vis_priv;
        self.types[type_index].is_abstract = true;
        self.types[type_index].is_static_type = true;
        self.types[type_index].is_final = interface
            .modifiers
            .iter()
            .any(|m| matches!(m, java_lang::ast::Modifier::Final(_)));
        self.types[type_index].is_sealed = interface
            .modifiers
            .iter()
            .any(|m| matches!(m, java_lang::ast::Modifier::Sealed(_)));
        self.types[type_index].is_non_sealed = interface
            .modifiers
            .iter()
            .any(|m| matches!(m, java_lang::ast::Modifier::NonSealed(_)));
        let owner = self.types[type_index].name.clone();
        for member in &interface.body.members {
            match member {
                InterfaceMemberDecl::Field(field) => {
                    self.visit_field(&owner, type_index, field);
                }
                InterfaceMemberDecl::Method(method) => {
                    self.visit_method(&owner, type_index, method);
                }
                InterfaceMemberDecl::Class(class) => self.visit_class(class),
                InterfaceMemberDecl::Interface(inner) => self.visit_interface(inner),
                InterfaceMemberDecl::Enum(enum_decl) => self.visit_enum(enum_decl),
                InterfaceMemberDecl::Record(record) => self.visit_record(record),
                InterfaceMemberDecl::AnnotationInterface(annotation) => {
                    self.visit_annotation(annotation);
                }
                InterfaceMemberDecl::Empty(_) => {}
            }
        }
    }

    fn visit_enum(&mut self, enum_decl: &EnumDecl) {
        self.record_modifiers(&enum_decl.modifiers);
        let mut supertypes = vec!["Enum".to_owned()];
        let mut supertypes_full = vec!["Enum".to_owned()];
        if let Some(implements) = &enum_decl.implements_clause {
            for supertype in &implements.supertypes {
                self.record_type(supertype);
            }
            supertypes.extend(implements.supertypes.iter().map(base_type_name));
            supertypes_full.extend(implements.supertypes.iter().map(type_display));
        }
        let type_index = self.start_type(
            &enum_decl.name.name,
            SymbolKind::Enum,
            span_tuple(enum_decl.name.span()),
            span_tuple(enum_decl.span()),
            supertypes,
            supertypes_full,
            Vec::new(),
            Vec::new(),
        );
        let (vis_pub, vis_prot, vis_priv) = member_visibility(&enum_decl.modifiers);
        self.types[type_index].is_public = vis_pub;
        self.types[type_index].is_protected = vis_prot;
        self.types[type_index].is_private = vis_priv;
        self.types[type_index].is_static_type = true;
        let enum_name = self.types[type_index].name.clone();
        for constant in &enum_decl.body.constants {
            self.add_member(
                type_index,
                MemberType {
                    name: constant.name.name.clone(),
                    kind: SymbolKind::Field,
                    type_name: enum_name.clone(),
                    type_display: enum_name.clone(),
                    detail: constant.name.name.clone(),
                    qualified_detail: None,
                    name_start: constant.name.span.start(),
                    name_end: constant.name.span.end(),
                    is_static: true,
                    is_final: true,
                    type_params: Vec::new(),
                    type_param_bounds: Vec::new(),
                    is_abstract: false,
                    is_default: false,
                    is_private: false,
                    is_public: true,
                    is_protected: false,
                    is_deprecated: false,
                    throws: Vec::new(),
                },
            );
            let scope = span_tuple(constant.name.span());
            let end = enum_decl.span().end();
            if !self.declarations_only {
                for arg in &constant.args {
                    self.visit_expr(arg, &enum_name, scope.0, end);
                }
            }
            if let Some(body) = &constant.body {
                // A constant with a body is an anonymous subclass of the enum; its
                // overrides belong to that subclass, not to the enum itself.
                let synthetic = format!("{enum_name}${}", constant.name.name);
                let type_start = body.brace_span.0.start();
                let type_end = body.brace_span.1.end();
                let constant_type = self.start_type(
                    &synthetic,
                    SymbolKind::Class,
                    span_tuple(constant.name.span()),
                    (type_start, type_end),
                    vec![enum_name.clone()],
                    vec![enum_name.clone()],
                    Vec::new(),
                    Vec::new(),
                );
                for member in &body.declarations {
                    self.visit_class_body_decl(&synthetic, constant_type, member);
                }
            }
        }
        for member in &enum_decl.body.members {
            self.visit_class_body_decl(&enum_name, type_index, member);
        }
    }

    fn visit_record(&mut self, record: &RecordDecl) {
        self.record_modifiers(&record.modifiers);
        self.record_type_params(&record.type_params);
        let mut supertypes = vec!["Record".to_owned()];
        let mut supertypes_full = vec!["Record".to_owned()];
        if let Some(implements) = &record.implements_clause {
            for supertype in &implements.supertypes {
                self.record_type(supertype);
            }
            supertypes.extend(implements.supertypes.iter().map(base_type_name));
            supertypes_full.extend(implements.supertypes.iter().map(type_display));
        }
        let type_index = self.start_type(
            &record.name.name,
            SymbolKind::Record,
            span_tuple(record.name.span()),
            span_tuple(record.span()),
            supertypes,
            supertypes_full,
            type_param_names(&record.type_params),
            type_param_bounds(&record.type_params),
        );
        let (vis_pub, vis_prot, vis_priv) = member_visibility(&record.modifiers);
        self.types[type_index].is_public = vis_pub;
        self.types[type_index].is_protected = vis_prot;
        self.types[type_index].is_private = vis_priv;
        self.types[type_index].is_final = true;
        self.types[type_index].is_static_type = true;
        let record_name = self.types[type_index].name.clone();
        let mut component_info: Vec<(String, String, String, usize, usize)> = Vec::new();
        for component in &record.components.components {
            let (ty, name, annotations) = match component {
                java_lang::ast::RecordComponent::Normal {
                    ty,
                    name,
                    annotations,
                }
                | java_lang::ast::RecordComponent::VarArgs {
                    ty,
                    name,
                    annotations,
                    ..
                } => (ty, name, annotations),
            };
            for annotation in annotations {
                self.record_annotation(annotation);
            }
            self.record_type(ty);
            let display = type_display(ty);
            component_info.push((
                name.name.clone(),
                base_type_name(ty),
                display.clone(),
                name.span.start(),
                name.span.end(),
            ));
            self.add_member(
                type_index,
                MemberType {
                    name: name.name.clone(),
                    kind: SymbolKind::Field,
                    type_name: base_type_name(ty),
                    type_display: display.clone(),
                    detail: format!("{display} {}", name.name),
                    qualified_detail: None,
                    name_start: name.span.start(),
                    name_end: name.span.end(),
                    is_static: false,
                    is_final: true,
                    type_params: Vec::new(),
                    type_param_bounds: Vec::new(),
                    is_abstract: false,
                    is_default: false,
                    is_private: false,
                    is_public: true,
                    is_protected: false,
                    is_deprecated: false,
                    throws: Vec::new(),
                },
            );
        }
        for member in &record.body.members {
            match member {
                RecordBodyDecl::Field(field) => {
                    self.visit_field(&record_name, type_index, field);
                }
                RecordBodyDecl::Method(method) => {
                    self.visit_method(&record_name, type_index, method);
                }
                RecordBodyDecl::Constructor(constructor) => {
                    self.visit_constructor(&record_name, type_index, constructor);
                }
                RecordBodyDecl::CompactConstructor(constructor) => {
                    self.record_modifiers(&constructor.modifiers);
                    let span = constructor
                        .body
                        .brace_span
                        .0
                        .join(constructor.body.brace_span.1);
                    self.add_member(
                        type_index,
                        MemberType {
                            name: constructor.name.name.clone(),
                            kind: SymbolKind::Constructor,
                            type_name: record_name.clone(),
                            type_display: record_name.clone(),
                            detail: format!(
                                "{record_name}({})",
                                component_info
                                    .iter()
                                    .map(|(name, _, display, _, _)| format!("{display} {name}"))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ),
                            qualified_detail: None,
                            name_start: constructor.name.span.start(),
                            name_end: constructor.name.span.end(),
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
                            throws: Vec::new(),
                        },
                    );
                    if !self.declarations_only {
                        let start = span.start();
                        let end = span.end();
                        self.visit_constructor_body(&record_name, &constructor.body, start, end);
                    }
                    let _ = span;
                }
                RecordBodyDecl::InstanceInit(init) => {
                    if !self.declarations_only {
                        self.visit_block(&record_name, &init.block, None);
                    }
                }
                RecordBodyDecl::StaticInit(init) => {
                    if !self.declarations_only {
                        self.visit_block(&record_name, &init.block, None);
                    }
                }
                RecordBodyDecl::Class(class) => self.visit_class(class),
                RecordBodyDecl::Interface(interface) => self.visit_interface(interface),
                RecordBodyDecl::Enum(enum_decl) => self.visit_enum(enum_decl),
                RecordBodyDecl::Record(inner) => self.visit_record(inner),
                RecordBodyDecl::Empty(_) => {}
            }
        }

        let existing_methods: Vec<(String, String)> = self.types[type_index]
            .members
            .iter()
            .filter(|member| member.kind == SymbolKind::Method)
            .map(|member| (member.name.clone(), member.detail.clone()))
            .collect();
        for (name, base, display, start, end) in &component_info {
            let has_accessor = existing_methods.iter().any(|(method, detail)| {
                method == name && detail.starts_with(&format!("{display} {name}()"))
            });
            if !has_accessor {
                self.types[type_index].members.push(MemberType {
                    name: name.clone(),
                    kind: SymbolKind::Method,
                    type_name: base.clone(),
                    type_display: display.clone(),
                    detail: format!("{display} {name}()"),
                    qualified_detail: None,
                    name_start: *start,
                    name_end: *end,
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
                    throws: Vec::new(),
                });
            }
        }
        let canonical_types: Vec<String> = component_info
            .iter()
            .map(|(_, _, display, _, _)| display.clone())
            .collect();
        let has_canonical = self.types[type_index].members.iter().any(|member| {
            if member.kind != SymbolKind::Constructor {
                return false;
            }
            let params = split_signature_params(&member.detail);
            params.len() == canonical_types.len()
                && params
                    .iter()
                    .zip(canonical_types.iter())
                    .all(|(param, ty)| signature_param_type_display(param).trim() == ty.trim())
        });
        if !has_canonical {
            let params_display = component_info
                .iter()
                .map(|(name, _, display, _, _)| format!("{display} {name}"))
                .collect::<Vec<_>>()
                .join(", ");
            self.types[type_index].members.push(MemberType {
                name: record_name.clone(),
                kind: SymbolKind::Constructor,
                type_name: record_name.clone(),
                type_display: record_name.clone(),
                detail: format!("{record_name}({params_display})"),
                qualified_detail: None,
                name_start: record.name.span.start(),
                name_end: record.name.span.end(),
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
                throws: Vec::new(),
            });
        }
    }

    fn visit_annotation(&mut self, annotation: &AnnotationInterfaceDecl) {
        self.record_modifiers(&annotation.modifiers);
        let type_index = self.start_type(
            &annotation.name.name,
            SymbolKind::Interface,
            span_tuple(annotation.name.span()),
            span_tuple(annotation.span()),
            vec!["Annotation".to_owned()],
            vec!["java.lang.annotation.Annotation".to_owned()],
            Vec::new(),
            Vec::new(),
        );
        let (vis_pub, vis_prot, vis_priv) = member_visibility(&annotation.modifiers);
        self.types[type_index].is_public = vis_pub;
        self.types[type_index].is_protected = vis_prot;
        self.types[type_index].is_private = vis_priv;
        self.types[type_index].is_static_type = true;
        self.types[type_index].is_abstract = true;
        let owner = self.types[type_index].name.clone();
        for member in &annotation.body.members {
            match member {
                java_lang::ast::AnnotationInterfaceMember::Element(element) => {
                    self.record_modifiers(&element.modifiers);
                    self.record_type(&element.ty);
                    let display = type_display(&element.ty);
                    self.add_member(
                        type_index,
                        MemberType {
                            name: element.name.name.clone(),
                            kind: SymbolKind::Method,
                            type_name: base_type_name(&element.ty),
                            type_display: display.clone(),
                            detail: format!("{display} {}()", element.name.name),
                            qualified_detail: None,
                            name_start: element.name.span.start(),
                            name_end: element.name.span.end(),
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
                            throws: Vec::new(),
                        },
                    );
                }
                java_lang::ast::AnnotationInterfaceMember::Field(field) => {
                    self.visit_field(&owner, type_index, field);
                }
                java_lang::ast::AnnotationInterfaceMember::Class(class) => self.visit_class(class),
                java_lang::ast::AnnotationInterfaceMember::Interface(inner) => {
                    self.visit_interface(inner)
                }
                java_lang::ast::AnnotationInterfaceMember::Enum(enum_decl) => {
                    self.visit_enum(enum_decl)
                }
                java_lang::ast::AnnotationInterfaceMember::Record(record) => {
                    self.visit_record(record)
                }
                java_lang::ast::AnnotationInterfaceMember::AnnotationInterface(inner) => {
                    self.visit_annotation(inner)
                }
                java_lang::ast::AnnotationInterfaceMember::Empty(_) => {}
            }
        }
    }

    fn visit_class_body_decl(&mut self, owner: &str, type_index: usize, decl: &ClassBodyDecl) {
        match decl {
            ClassBodyDecl::Field(field) => self.visit_field(owner, type_index, field),
            ClassBodyDecl::Method(method) => self.visit_method(owner, type_index, method),
            ClassBodyDecl::Constructor(constructor) => {
                self.visit_constructor(owner, type_index, constructor);
            }
            ClassBodyDecl::StaticInit(init) => {
                if !self.declarations_only {
                    self.visit_block(owner, &init.block, None);
                }
            }
            ClassBodyDecl::InstanceInit(init) => {
                if !self.declarations_only {
                    self.visit_block(owner, &init.block, None);
                }
            }
            ClassBodyDecl::Class(class) => self.visit_class(class),
            ClassBodyDecl::Interface(interface) => self.visit_interface(interface),
            ClassBodyDecl::Enum(enum_decl) => self.visit_enum(enum_decl),
            ClassBodyDecl::Record(record) => self.visit_record(record),
            ClassBodyDecl::AnnotationType(annotation) => self.visit_annotation(annotation),
            ClassBodyDecl::Empty(_) => {}
        }
    }

    fn visit_field(&mut self, owner: &str, type_index: usize, field: &java_lang::ast::FieldDecl) {
        self.record_modifiers(&field.modifiers);
        self.record_type(&field.ty);
        let type_span = span_tuple(field.ty.span());
        let display = type_display(&field.ty);
        let base = base_type_name(&field.ty);
        let is_static = field
            .modifiers
            .iter()
            .any(|modifier| matches!(modifier, java_lang::ast::Modifier::Static(_)));
        let is_final = field
            .modifiers
            .iter()
            .any(|modifier| matches!(modifier, java_lang::ast::Modifier::Final(_)));
        let (is_public, is_protected, is_private) = member_visibility(&field.modifiers);
        let declare = !self.bodies_only || type_index >= self.predeclared_types;
        for declarator in &field.declarators {
            let Some(name) = &declarator.name else {
                continue;
            };
            let dims = "[]".repeat(declarator.dims.len());
            if declare {
                self.var_decls.push(VarDeclSite {
                    name: name.name.clone(),
                    name_start: name.span.start(),
                    name_end: name.span.end(),
                    type_start: type_span.0,
                    type_end: type_span.1,
                    type_display: format!("{display}{dims}"),
                    init_span: declarator
                        .initializer
                        .as_ref()
                        .map(|initializer| span_tuple(initializer.span())),
                    owner_type: owner.to_owned(),
                    is_field: true,
                    implicitly_initialized: true,
                });
                self.add_member(
                    type_index,
                    MemberType {
                        name: name.name.clone(),
                        kind: SymbolKind::Field,
                        type_name: base.clone(),
                        type_display: format!("{display}{dims}"),
                        detail: format!("{display}{dims} {}", name.name),
                        qualified_detail: None,
                        name_start: name.span.start(),
                        name_end: name.span.end(),
                        is_static,
                        is_final,
                        type_params: Vec::new(),
                        type_param_bounds: Vec::new(),
                        is_abstract: false,
                        is_default: false,
                        is_private,
                        is_public,
                        is_protected,
                        is_deprecated: has_deprecated(&field.modifiers),
                        throws: Vec::new(),
                    },
                );
            }
            if !self.declarations_only
                && let Some(initializer) = &declarator.initializer
            {
                let field_display = format!("{display}{dims}");
                if let Some((_, actual_display)) = self.infer_expr_type(initializer, owner) {
                    let span = initializer.span();
                    self.check_incompatible_types(&actual_display, &field_display, span);
                }
                self.visit_expr(initializer, owner, name.span.end(), field.span().end());
            }
        }
    }

    fn add_method_member(
        &mut self,
        owner: &str,
        type_index: usize,
        kind: SymbolKind,
        name: &java_lang::Ident,
        return_display: &str,
        return_base: String,
        params: &[FormalParameter],
        is_static: bool,
        body_span: Option<Span>,
        type_params: Vec<String>,
        type_param_bounds: Vec<Vec<String>>,
        is_abstract: bool,
        is_default: bool,
        is_private: bool,
        is_public: bool,
        is_protected: bool,
        is_deprecated: bool,
        throws: Vec<String>,
    ) {
        let params_display = params
            .iter()
            .map(param_display)
            .collect::<Vec<_>>()
            .join(", ");
        let detail = if kind == SymbolKind::Constructor {
            format!("{}({params_display})", name.name)
        } else {
            format!("{return_display} {}({params_display})", name.name)
        };
        self.add_member(
            type_index,
            MemberType {
                name: name.name.clone(),
                kind,
                type_name: if kind == SymbolKind::Constructor {
                    owner.to_owned()
                } else {
                    return_base
                },
                type_display: if kind == SymbolKind::Constructor {
                    owner.to_owned()
                } else {
                    return_display.to_owned()
                },
                detail,
                qualified_detail: None,
                name_start: name.span.start(),
                name_end: name.span.end(),
                is_static,
                is_final: false,
                type_params,
                type_param_bounds,
                is_abstract,
                is_default,
                is_private,
                is_public,
                is_protected,
                is_deprecated,
                throws,
            },
        );
        let scope_start = name.span.start();
        let scope_end = body_span
            .map(|span| span.end())
            .unwrap_or_else(|| name.span.end());
        if !self.declarations_only {
            for param in params {
                self.collect_param(owner, param, scope_start, scope_end);
            }
        }
    }

    fn collect_param(
        &mut self,
        owner: &str,
        param: &FormalParameter,
        scope_start: usize,
        scope_end: usize,
    ) {
        self.record_param_types(param);
        match param {
            FormalParameter::Normal { ty, name, .. } => {
                if let Some(name) = name {
                    self.add_local(
                        owner,
                        name,
                        base_type_name(ty),
                        type_display(ty),
                        scope_start,
                        scope_end,
                        "",
                    );
                }
            }
            FormalParameter::VarArgs { ty, name, .. } => {
                if let Some(name) = name {
                    let display = format!("{}...", type_display(ty));
                    self.add_local(
                        owner,
                        name,
                        base_type_name(ty),
                        display,
                        scope_start,
                        scope_end,
                        "",
                    );
                }
            }
        }
    }

    fn record_param_types(&mut self, param: &FormalParameter) {
        match param {
            FormalParameter::Normal { modifiers, ty, .. }
            | FormalParameter::VarArgs { modifiers, ty, .. } => {
                self.record_modifiers(modifiers);
                self.record_type(ty);
            }
        }
    }

    fn visit_method(&mut self, owner: &str, type_index: usize, method: &MethodDecl) {
        self.record_modifiers(&method.modifiers);
        self.record_type_params(&method.type_params);
        let return_display = match &method.return_type {
            MethodReturnType::Void(_) => "void".to_owned(),
            MethodReturnType::Type(ty) => {
                self.record_type(ty);
                type_display(ty)
            }
        };
        let is_static = method
            .modifiers
            .iter()
            .any(|modifier| matches!(modifier, java_lang::ast::Modifier::Static(_)));
        let (mut is_public, mut is_protected, is_private) = member_visibility(&method.modifiers);
        if self
            .types
            .get(type_index)
            .is_some_and(|ty| ty.kind == SymbolKind::Interface)
            && !is_private
        {
            is_public = true;
            is_protected = false;
        }
        let has_abstract = method
            .modifiers
            .iter()
            .any(|modifier| matches!(modifier, java_lang::ast::Modifier::Abstract(_)));
        let has_default = method
            .modifiers
            .iter()
            .any(|modifier| matches!(modifier, java_lang::ast::Modifier::Default(_)));
        let owner_is_interface = self
            .types
            .get(type_index)
            .is_some_and(|ty| ty.kind == SymbolKind::Interface);
        let is_abstract = has_abstract
            || (owner_is_interface
                && method.body.is_none()
                && !has_default
                && !is_static
                && !is_private);
        let is_default = has_default
            || (owner_is_interface && method.body.is_some() && !is_static && !is_private);
        let declare = !self.bodies_only || type_index >= self.predeclared_types;
        if declare {
            self.signatures.push(SignatureInfo {
                owner: owner.to_owned(),
                name: method.name.name.clone(),
                is_constructor: false,
                is_static,
                is_private,
                name_start: method.name.span.start(),
                name_end: method.name.span.end(),
                return_type_span: match &method.return_type {
                    MethodReturnType::Type(ty) => Some(span_tuple(ty.span())),
                    MethodReturnType::Void(_) => None,
                },
                params_span: span_tuple(method.paren_span.0.join(method.paren_span.1)),
                body_span: method.body.as_ref().map(|body| span_tuple(body.span())),
                params: method.params.iter().map(param_site).collect(),
                throws: method
                    .throws_clause
                    .as_ref()
                    .map(|clause| clause.types.iter().map(type_display).collect())
                    .unwrap_or_default(),
            });
        }
        if let Some(receiver) = &method.receiver_param {
            self.record_type(&receiver.ty);
            for annotation in &receiver.annotations {
                self.record_annotation(annotation);
            }
        }
        if let Some(throws) = &method.throws_clause {
            for ty in &throws.types {
                self.record_type(ty);
            }
        }
        let body_span = method
            .body
            .as_ref()
            .map(|block| block.brace_span.0.join(block.brace_span.1));
        if declare {
            let return_base = match &method.return_type {
                MethodReturnType::Void(_) => "void".to_owned(),
                MethodReturnType::Type(ty) => base_type_name(ty),
            };
            self.add_method_member(
                owner,
                type_index,
                SymbolKind::Method,
                &method.name,
                &return_display,
                return_base,
                &method.params,
                is_static,
                body_span,
                type_param_names(&method.type_params),
                type_param_bounds(&method.type_params),
                is_abstract,
                is_default,
                is_private,
                is_public,
                is_protected,
                has_deprecated(&method.modifiers),
                method
                    .throws_clause
                    .as_ref()
                    .map(|clause| clause.types.iter().map(type_display).collect())
                    .unwrap_or_default(),
            );
        } else {
            let scope_start = method.name.span.start();
            let scope_end = body_span
                .map(|span| span.end())
                .unwrap_or(method.name.span.end());
            for param in &method.params {
                self.collect_param(owner, param, scope_start, scope_end);
            }
        }
        if self.declarations_only {
            return;
        }
        if matches!(method.return_type, MethodReturnType::Type(_))
            && let Some(body) = &method.body
            && !block_contains_switch(body)
            && block_completes_normally(body)
        {
            self.issues.push(Issue {
                start: method.name.span.start(),
                end: method.name.span.end(),
                message: "missing return statement".to_owned(),
            });
        }
        if let Some(body) = &method.body {
            let saved = self.current_return.replace(return_display);
            self.visit_block(owner, body, Some(method.span().start()));
            self.current_return = saved;
        }
    }

    fn visit_constructor(&mut self, owner: &str, type_index: usize, constructor: &ConstructorDecl) {
        self.record_modifiers(&constructor.modifiers);
        self.record_type_params(&constructor.type_params);
        let span = constructor
            .body
            .brace_span
            .0
            .join(constructor.body.brace_span.1);
        let (constructor_public, constructor_protected, constructor_private) =
            member_visibility(&constructor.modifiers);
        let declare = !self.bodies_only || type_index >= self.predeclared_types;
        if declare {
            self.signatures.push(SignatureInfo {
                owner: owner.to_owned(),
                name: constructor.name.name.clone(),
                is_constructor: true,
                is_static: false,
                is_private: constructor_private,
                name_start: constructor.name.span.start(),
                name_end: constructor.name.span.end(),
                return_type_span: None,
                params_span: span_tuple(constructor.paren_span.0.join(constructor.paren_span.1)),
                body_span: Some(span_tuple(span)),
                params: constructor.params.iter().map(param_site).collect(),
                throws: constructor
                    .throws_clause
                    .as_ref()
                    .map(|clause| clause.types.iter().map(type_display).collect())
                    .unwrap_or_default(),
            });
        }
        if let Some(receiver) = &constructor.receiver_param {
            self.record_type(&receiver.ty);
            for annotation in &receiver.annotations {
                self.record_annotation(annotation);
            }
        }
        if let Some(throws) = &constructor.throws_clause {
            for ty in &throws.types {
                self.record_type(ty);
            }
        }
        if declare {
            self.add_method_member(
                owner,
                type_index,
                SymbolKind::Constructor,
                &constructor.name,
                "",
                String::new(),
                &constructor.params,
                false,
                Some(span),
                type_param_names(&constructor.type_params),
                type_param_bounds(&constructor.type_params),
                false,
                false,
                constructor_private,
                constructor_public,
                constructor_protected,
                has_deprecated(&constructor.modifiers),
                constructor
                    .throws_clause
                    .as_ref()
                    .map(|clause| clause.types.iter().map(type_display).collect())
                    .unwrap_or_default(),
            );
        } else {
            let scope_start = constructor.name.span.start();
            let scope_end = span.end();
            for param in &constructor.params {
                self.collect_param(owner, param, scope_start, scope_end);
            }
        }
        if self.declarations_only {
            return;
        }
        let saved_return = self.current_return.replace("void".to_owned());
        self.visit_constructor_body(
            owner,
            &constructor.body,
            constructor.span().start(),
            span.end(),
        );
        self.current_return = saved_return;
    }

    fn visit_constructor_body(
        &mut self,
        owner: &str,
        body: &ConstructorBody,
        scope_start: usize,
        scope_end: usize,
    ) {
        if let Some(call) = &body.explicit_constructor_call {
            match call {
                java_lang::ast::ExplicitConstructorCall::This { args, .. }
                | java_lang::ast::ExplicitConstructorCall::Super { args, .. } => {
                    for arg in args {
                        self.visit_expr(arg, owner, scope_start, scope_end);
                    }
                }
                java_lang::ast::ExplicitConstructorCall::SuperFromExpr { target, args, .. } => {
                    self.visit_expr(target, owner, scope_start, scope_end);
                    for arg in args {
                        self.visit_expr(arg, owner, scope_start, scope_end);
                    }
                }
            }
        }
        let block = Block {
            leading_comments: Vec::new(),
            brace_span: body.brace_span,
            stmts: body.stmts.clone(),
        };
        let _ = block;
        for stmt in &body.stmts {
            self.visit_stmt(
                stmt,
                owner,
                body.brace_span.0.start(),
                body.brace_span.1.end(),
            );
        }
    }

    fn visit_block(&mut self, owner: &str, block: &Block, outer_start: Option<usize>) {
        let start = outer_start.unwrap_or(block.brace_span.0.start());
        let _ = start;
        let block_start = block.brace_span.0.start();
        let block_end = block.brace_span.1.end();
        let mut terminated = false;
        for stmt in &block.stmts {
            if terminated {
                let span = stmt.span();
                self.issues.push(Issue {
                    start: span.start(),
                    end: span.end(),
                    message: "unreachable statement".to_owned(),
                });
            }
            self.visit_stmt(stmt, owner, block_start, block_end);
            if !stmt_completes_normally(stmt) {
                terminated = true;
            }
        }
    }

    fn visit_stmt(&mut self, stmt: &Stmt, owner: &str, scope_start: usize, scope_end: usize) {
        match stmt {
            Stmt::Empty(_) | Stmt::Break(_) | Stmt::Continue(_) => {}
            Stmt::Block(block) => self.visit_block(owner, block, None),
            Stmt::Labeled(labeled) => self.visit_stmt(&labeled.stmt, owner, scope_start, scope_end),
            Stmt::Expr(expr_stmt) => {
                self.visit_expr(&expr_stmt.expr, owner, scope_start, scope_end);
            }
            Stmt::LocalVarDecl(decl) => {
                self.collect_local_decl(owner, decl, scope_end, false);
            }
            Stmt::If(if_stmt) => {
                self.visit_expr(&if_stmt.cond, owner, scope_start, scope_end);
                self.visit_stmt(&if_stmt.then_stmt, owner, scope_start, scope_end);
                if let Some((_, else_stmt)) = &if_stmt.else_clause {
                    self.visit_stmt(else_stmt, owner, scope_start, scope_end);
                }
            }
            Stmt::Assert(assert_stmt) => {
                self.visit_expr(&assert_stmt.cond, owner, scope_start, scope_end);
                if let Some((_, detail)) = &assert_stmt.detail {
                    self.visit_expr(detail, owner, scope_start, scope_end);
                }
            }
            Stmt::Switch(switch_stmt) => {
                self.visit_expr(&switch_stmt.selector, owner, scope_start, scope_end);
                let switch_start = switch_stmt.brace_span.0.start();
                let switch_end = switch_stmt.brace_span.1.end();
                for case in &switch_stmt.cases {
                    for label in &case.labels {
                        self.visit_switch_case(label, owner, switch_start, switch_end);
                    }
                    for stmt in &case.stmts {
                        self.visit_stmt(stmt, owner, switch_start, switch_end);
                    }
                }
            }
            Stmt::While(while_stmt) => {
                self.visit_expr(&while_stmt.cond, owner, scope_start, scope_end);
                self.visit_stmt(&while_stmt.body, owner, scope_start, scope_end);
            }
            Stmt::DoWhile(do_while) => {
                self.visit_stmt(&do_while.body, owner, scope_start, scope_end);
                self.visit_expr(&do_while.cond, owner, scope_start, scope_end);
            }
            Stmt::For(for_stmt) => {
                let for_start = for_stmt.span().start();
                let for_end = for_stmt.span().end();
                match &for_stmt.init {
                    java_lang::ast::ForInit::Exprs(exprs) => {
                        for expr in exprs {
                            self.visit_expr(expr, owner, for_start, for_end);
                        }
                    }
                    java_lang::ast::ForInit::LocalVarDecl(decl) => {
                        self.collect_local_decl(owner, decl, for_end, false);
                    }
                }
                if let Some(cond) = &for_stmt.cond {
                    self.visit_expr(cond, owner, for_start, for_end);
                }
                for update in &for_stmt.update {
                    self.visit_expr(update, owner, for_start, for_end);
                }
                self.visit_stmt(&for_stmt.body, owner, for_start, for_end);
            }
            Stmt::EnhancedFor(enhanced) => {
                let end = enhanced.span().end();
                let body_start = enhanced.body.span().start();
                self.collect_local_decl_scoped(
                    owner,
                    &enhanced.var_decl,
                    end,
                    true,
                    Some(body_start),
                );
                self.visit_expr(&enhanced.iterable, owner, enhanced.span().start(), end);
                self.visit_stmt(&enhanced.body, owner, enhanced.span().start(), end);
            }
            Stmt::Return(return_stmt) => {
                let expected = self.current_return.take();
                if let Some(expected) = expected.as_deref() {
                    if let Some(value) = &return_stmt.value {
                        if expected == "void" {
                            self.issues.push(Issue {
                                start: return_stmt.return_span.start(),
                                end: return_stmt.semi_span.end(),
                                message: "cannot return a value from void method".to_owned(),
                            });
                        } else if let Some((_, actual_display)) = self.infer_expr_type(value, owner)
                        {
                            let span = value.span();
                            self.check_incompatible_types(&actual_display, expected, span);
                        }
                    } else if expected != "void" {
                        self.issues.push(Issue {
                            start: return_stmt.return_span.start(),
                            end: return_stmt.return_span.end(),
                            message: "missing return value".to_owned(),
                        });
                    }
                }
                self.current_return = expected;
                if let Some(value) = &return_stmt.value {
                    self.visit_expr(value, owner, scope_start, scope_end);
                }
            }
            Stmt::Throw(throw_stmt) => {
                let exception_type = self
                    .infer_expr_type(&throw_stmt.expr, owner)
                    .map(|(base, _)| base);
                self.throw_sites.push(ThrowSite {
                    exception_type,
                    start: throw_stmt.throw_span.start(),
                    end: throw_stmt.expr.span().end(),
                    in_catching_try: self.catching_try_depth > 0,
                });
                self.visit_expr(&throw_stmt.expr, owner, scope_start, scope_end);
            }
            Stmt::Synchronized(sync_stmt) => {
                self.visit_expr(&sync_stmt.lock, owner, scope_start, scope_end);
                self.visit_block(owner, &sync_stmt.body, None);
            }
            Stmt::Try(try_stmt) => self.visit_try(owner, try_stmt),
            Stmt::Yield(yield_stmt) => {
                self.visit_expr(&yield_stmt.value, owner, scope_start, scope_end);
            }
            Stmt::ClassDecl(type_decl) => self.visit_type_decl(type_decl),
        }
    }

    fn visit_try(&mut self, owner: &str, try_stmt: &TryStmt) {
        match try_stmt {
            TryStmt::Basic {
                block,
                catches,
                finally_block,
                ..
            } => {
                let has_catches = !catches.is_empty();
                if has_catches {
                    self.catching_try_depth += 1;
                }
                self.visit_block(owner, block, None);
                if has_catches {
                    self.catching_try_depth = self.catching_try_depth.saturating_sub(1);
                }
                for catch in catches {
                    self.visit_catch(owner, catch);
                }
                if let Some((_, finally)) = finally_block {
                    self.visit_block(owner, finally, None);
                }
            }
            TryStmt::TryWithResources {
                resources,
                block,
                catches,
                finally_block,
                ..
            } => {
                let has_catches = !catches.is_empty();
                if has_catches {
                    self.catching_try_depth += 1;
                }
                let end = try_stmt.span().end();
                for resource in resources {
                    match resource {
                        TryResource::Decl(decl) => self.collect_local_decl(owner, decl, end, false),
                        TryResource::VarRef(_) => {}
                    }
                }
                self.visit_block(owner, block, None);
                if has_catches {
                    self.catching_try_depth = self.catching_try_depth.saturating_sub(1);
                }
                for catch in catches {
                    self.visit_catch(owner, catch);
                }
                if let Some((_, finally)) = finally_block {
                    self.visit_block(owner, finally, None);
                }
            }
        }
    }

    fn visit_catch(&mut self, owner: &str, catch: &CatchClause) {
        self.record_modifiers(&catch.param.modifiers);
        for ty in &catch.param.ty.types {
            self.record_type(ty);
        }
        let block_end = catch.block.brace_span.1.end();
        if let Some(name) = &catch.param.name {
            let ty = catch
                .param
                .ty
                .types
                .first()
                .map(type_display)
                .unwrap_or_else(|| "Object".to_owned());
            let base = catch
                .param
                .ty
                .types
                .first()
                .map(base_type_name)
                .unwrap_or_else(|| "Object".to_owned());
            self.add_local(owner, name, base, ty, name.span.start(), block_end, "");
        }
        // Exceptions thrown or rethrown inside a catch block are handled
        // conservatively: precise rethrow analysis is out of scope here.
        let saved_depth = self.catching_try_depth;
        self.catching_try_depth += 1;
        self.visit_block(owner, &catch.block, None);
        self.catching_try_depth = saved_depth;
    }

    fn collect_local_decl(
        &mut self,
        owner: &str,
        decl: &LocalVarDeclStmt,
        scope_end: usize,
        implicitly_initialized: bool,
    ) {
        self.collect_local_decl_scoped(owner, decl, scope_end, implicitly_initialized, None);
    }

    fn collect_local_decl_scoped(
        &mut self,
        owner: &str,
        decl: &LocalVarDeclStmt,
        scope_end: usize,
        implicitly_initialized: bool,
        scope_start: Option<usize>,
    ) {
        self.record_modifiers(&decl.modifiers);
        if let LocalVarType::Type(ty) = &decl.ty {
            self.record_type(ty);
        }
        let is_var = matches!(decl.ty, LocalVarType::Var(_));
        let type_span = match &decl.ty {
            LocalVarType::Type(ty) => {
                self.record_type(ty);
                Some(span_tuple(ty.span()))
            }
            LocalVarType::Var(span) => Some(span_tuple(*span)),
        };
        let (mut display, mut base) = match &decl.ty {
            LocalVarType::Type(ty) => (type_display(ty), base_type_name(ty)),
            LocalVarType::Var(_) => ("var".to_owned(), String::new()),
        };
        for declarator in &decl.declarators {
            let Some(name) = &declarator.name else {
                continue;
            };
            let dims = "[]".repeat(declarator.dims.len());
            let mut local_display = format!("{display}{dims}");
            let mut local_base = base.clone();
            if matches!(decl.ty, LocalVarType::Var(_))
                && let Some(initializer) = &declarator.initializer
                && let Some((inferred_base, inferred_display)) =
                    self.infer_expr_type(initializer, owner)
            {
                local_base = inferred_base;
                local_display = format!("{inferred_display}{dims}");
            }
            if let Some((type_start, type_end)) = type_span {
                self.var_decls.push(VarDeclSite {
                    name: name.name.clone(),
                    name_start: name.span.start(),
                    name_end: name.span.end(),
                    type_start,
                    type_end,
                    type_display: if is_var {
                        "var".to_owned()
                    } else {
                        local_display.clone()
                    },
                    init_span: declarator
                        .initializer
                        .as_ref()
                        .map(|initializer| span_tuple(initializer.span())),
                    owner_type: owner.to_owned(),
                    is_field: false,
                    implicitly_initialized,
                });
            }
            self.add_local(
                owner,
                name,
                local_base,
                local_display.clone(),
                scope_start.unwrap_or(name.span.start()),
                scope_end,
                "",
            );
            if let Some(initializer) = &declarator.initializer {
                if !matches!(decl.ty, LocalVarType::Var(_)) {
                    let expected_display = local_display.clone();
                    if let Some((_, actual_display)) = self.infer_expr_type(initializer, owner) {
                        let span = initializer.span();
                        self.check_incompatible_types(&actual_display, &expected_display, span);
                    }
                }
                if let Expr::Lambda(lambda) = initializer {
                    let expected = match &decl.ty {
                        LocalVarType::Type(ty) => {
                            self.lambda_param_types_for_functional_type(&type_display(ty))
                        }
                        LocalVarType::Var(_) => None,
                    };
                    self.visit_lambda(owner, lambda, expected.as_deref());
                } else {
                    self.visit_expr(initializer, owner, name.span.end(), scope_end);
                }
            }
        }
        // Ensure fields are not accidentally marked as used-only variables.
        let _ = &mut display;
        let _ = &mut base;
    }

    fn infer_expr_type(&self, expr: &Expr, owner: &str) -> Option<(String, String)> {
        if !BUILTIN_FALLBACK.with(Cell::get) {
            return self.infer_expr_type_uncached(expr, owner);
        }
        let span = expr.span();
        let key = (span.start(), span.end());
        if let Some(cached) = self
            .legacy_expr_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned()
        {
            return cached;
        }
        let result = self.infer_expr_type_uncached(expr, owner);
        self.legacy_expr_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, result.clone());
        result
    }

    fn infer_expr_type_uncached(&self, expr: &Expr, owner: &str) -> Option<(String, String)> {
        match expr {
            Expr::NewClass(new_class) => {
                let display = path_display(&new_class.class_type);
                let (base, _) = split_type_display(&display);
                Some((base.to_owned(), display))
            }
            Expr::Paren { expr, .. } => self.infer_expr_type(expr, owner),
            Expr::Cast(cast) => Some((
                base_type_name(&cast.target_type),
                type_display(&cast.target_type),
            )),
            Expr::ClassLit { .. } => Some(("Class".to_owned(), "Class".to_owned())),
            Expr::ArrayNew(array) => {
                let base = base_type_name(&array.elem_type);
                let dims = "[]".repeat(array.dim_exprs.len().max(array.dims.len()).max(1));
                Some((base, format!("{}{dims}", type_display(&array.elem_type))))
            }
            Expr::ArrayAccess(access) => {
                let (_, array_display) = self.infer_expr_type(&access.array, owner)?;
                let element = array_display.trim_end().strip_suffix("[]")?.trim();
                let (base, _) = split_type_display(element);
                if base.is_empty() {
                    None
                } else {
                    Some((base.to_owned(), element.to_owned()))
                }
            }
            Expr::Literal(lit) => Some(match lit {
                java_lang::ast::Lit::Str(_) => ("String".to_owned(), "String".to_owned()),
                java_lang::ast::Lit::Bool(_) => ("boolean".to_owned(), "boolean".to_owned()),
                java_lang::ast::Lit::Char(_) => ("char".to_owned(), "char".to_owned()),
                java_lang::ast::Lit::Int(int) => {
                    if int.value.ends_with(['l', 'L']) {
                        ("long".to_owned(), "long".to_owned())
                    } else {
                        ("int".to_owned(), "int".to_owned())
                    }
                }
                java_lang::ast::Lit::Float(float) => {
                    if float.value.ends_with(['f', 'F']) {
                        ("float".to_owned(), "float".to_owned())
                    } else {
                        ("double".to_owned(), "double".to_owned())
                    }
                }
                java_lang::ast::Lit::Null(_) => {
                    return None;
                }
            }),
            Expr::Ident(ident) => {
                if let Some(display) = self.variable_type_display(&ident.name, ident.span.start()) {
                    let (base, _) = split_type_display(&display);
                    if !base.is_empty() {
                        return Some((base.to_owned(), display));
                    }
                }
                if self.import_decls.iter().any(|import| {
                    import.is_static && !import.is_wildcard && import.simple_name == ident.name
                }) {
                    // A statically imported constant or nested type has an
                    // external type that is not inferred here.
                    return None;
                }
                if BUILTIN_FALLBACK.with(Cell::get) {
                    if crate::semantic::has_type_for_model(self, &ident.name) {
                        let name = ident.name.clone();
                        return Some((name.clone(), name));
                    }
                    if crate::builtins::builtins().find_type(&ident.name).is_some() {
                        let name = ident.name.clone();
                        return Some((name.clone(), name));
                    }
                }
                None
            }
            Expr::This(_) => Some((owner.to_owned(), owner.to_owned())),
            Expr::Super(_) => {
                let parent = self
                    .find_type(owner)
                    .and_then(|ty| ty.supertypes.first().cloned())
                    .unwrap_or_else(|| "Object".to_owned());
                Some((parent.clone(), parent))
            }
            Expr::FieldAccess(access) => {
                if matches!(access.field.name.as_str(), "this" | "super") {
                    return self.infer_expr_type(&access.target, owner);
                }
                let (_, receiver_display) = self.infer_expr_type(&access.target, owner)?;
                let mut member = self
                    .inherited_members_named(&receiver_display, &access.field.name)
                    .into_iter()
                    .find(|member| {
                        member.name == access.field.name && member.kind == SymbolKind::Field
                    });
                if member.is_none() {
                    member = self
                        .external_members_if_enabled(&receiver_display)
                        .and_then(|members| {
                            members.into_iter().find(|member| {
                                member.name == access.field.name && member.kind == SymbolKind::Field
                            })
                        });
                }
                let member = member?;
                if member.type_name.is_empty() {
                    None
                } else {
                    Some((member.type_name.clone(), member.type_display.clone()))
                }
            }
            Expr::MethodCall(call) => {
                let receiver_display = match &call.receiver {
                    None => owner.to_owned(),
                    Some(receiver) => {
                        let (_, display) = self.infer_expr_type(receiver, owner)?;
                        display
                    }
                };
                if call.receiver.is_some() && call.method.name == "clone" {
                    let trimmed = receiver_display.trim();
                    if trimmed.ends_with("[]") || trimmed.ends_with("...") {
                        let element = trimmed
                            .trim_end_matches("[]")
                            .trim_end_matches("...")
                            .trim();
                        let display = format!("{element}[]");
                        let (base, _) = split_type_display(&display);
                        return Some((base.to_owned(), display));
                    }
                }
                let arg_types: Vec<Option<String>> = call
                    .args
                    .iter()
                    .map(|arg| self.infer_expr_type(arg, owner).map(|(_, display)| display))
                    .collect();
                let find_method = |members: Vec<MemberType>| -> Option<MemberType> {
                    let candidates: Vec<MemberType> = members
                        .into_iter()
                        .filter(|member| {
                            member.name == call.method.name && member.kind == SymbolKind::Method
                        })
                        .collect();
                    if candidates.is_empty() {
                        return None;
                    }
                    let arity_ok = |member: &MemberType| -> bool {
                        let count = normalized_parameter_types(&member.detail)
                            .map(|params| params.len())
                            .unwrap_or(0);
                        let has_varargs = member
                            .detail
                            .split_once('(')
                            .is_some_and(|(_, rest)| rest.contains("..."));
                        if has_varargs {
                            call.args.len() >= count.saturating_sub(1)
                        } else {
                            call.args.len() == count
                        }
                    };
                    let accepts = |member: &MemberType| -> bool {
                        if !arity_ok(member) {
                            return false;
                        }
                        let raw = split_signature_params(&member.detail);
                        let expected_len = raw.len();
                        let has_varargs = raw.last().is_some_and(|param| param.contains("..."));
                        for (index, actual) in arg_types.iter().enumerate() {
                            let Some(actual) = actual.as_deref() else {
                                continue;
                            };
                            let varargs_element = has_varargs && index + 1 >= expected_len;
                            let raw_param = if index < expected_len {
                                raw[index].as_str()
                            } else if has_varargs && expected_len > 0 {
                                raw[expected_len - 1].as_str()
                            } else {
                                return false;
                            };
                            let param = signature_param_type_display(raw_param);
                            if varargs_element {
                                let actual = actual.trim();
                                let actual_elem = actual
                                    .strip_suffix("[]")
                                    .or_else(|| actual.strip_suffix("..."))
                                    .unwrap_or(actual);
                                if self.types_incompatible(actual_elem, &param) {
                                    return false;
                                }
                            } else if self.types_incompatible(actual, &param) {
                                return false;
                            }
                        }
                        true
                    };
                    let score = |member: &MemberType| -> i32 {
                        let raw = split_signature_params(&member.detail);
                        let has_varargs = raw.last().is_some_and(|param| param.contains("..."));
                        let mut score = if has_varargs { -1 } else { 0 };
                        for (index, actual) in arg_types.iter().enumerate() {
                            let Some(actual) = actual.as_deref() else {
                                continue;
                            };
                            let Some(raw_param) = raw
                                .get(index)
                                .or_else(|| raw.last().filter(|_| has_varargs))
                            else {
                                continue;
                            };
                            let param = signature_param_type_display(raw_param);
                            let actual_base = split_type_display(actual).0;
                            let param_base = split_type_display(&param).0;
                            if actual_base == param_base || actual.trim() == param.trim() {
                                score += 4;
                            } else if param_base == "Object" {
                                score += 0;
                            } else {
                                score += 1;
                            }
                        }
                        score
                    };
                    let mut best: Option<(&MemberType, i32)> = None;
                    for member in candidates.iter().filter(|member| accepts(member)) {
                        let member_score = score(member);
                        if best.is_none_or(|(_, known)| member_score > known) {
                            best = Some((member, member_score));
                        }
                    }
                    best.map(|(member, _)| member.clone())
                        .or_else(|| candidates.iter().find(|member| arity_ok(member)).cloned())
                        .or_else(|| candidates.into_iter().next())
                };
                let method =
                    find_method(self.inherited_members_named(&receiver_display, &call.method.name))
                        .or_else(|| {
                            self.external_members_if_enabled(&receiver_display)
                                .and_then(&find_method)
                        })?;
                if method.type_name == "void" || method.type_name.is_empty() {
                    None
                } else {
                    // A fluent method declared inside a nested class often
                    // returns its own simple name (`Builder<E> add(...)`).
                    // Keep the enclosing qualifier so the next chained call is
                    // resolved in the right class instead of a JDK type that
                    // happens to share the simple name.
                    let receiver_base = qualified_type_head(&receiver_display);
                    let return_head = qualified_type_head(&method.type_display);
                    let qualified_return = if !return_head.contains('.')
                        && let Some((outer, _)) = receiver_base.rsplit_once('.')
                        && receiver_base.rsplit('.').next() == Some(return_head)
                    {
                        format!("{outer}.{}", method.type_display)
                    } else {
                        method.type_display.clone()
                    };
                    Some((method.type_name, qualified_return))
                }
            }
            Expr::Unary(unary) => match unary.op {
                java_lang::ast::UnaryOp::Not => Some(("boolean".to_owned(), "boolean".to_owned())),
                java_lang::ast::UnaryOp::Neg | java_lang::ast::UnaryOp::BitNot => {
                    let (base, display) = self.infer_expr_type(&unary.expr, owner)?;
                    if matches!(base.as_str(), "byte" | "short" | "char") {
                        Some(("int".to_owned(), "int".to_owned()))
                    } else {
                        Some((base, display))
                    }
                }
                _ => self.infer_expr_type(&unary.expr, owner),
            },
            Expr::Binary(binary) => {
                use java_lang::ast::BinOp;
                match binary.op.op {
                    BinOp::Eq
                    | BinOp::Ne
                    | BinOp::Lt
                    | BinOp::Gt
                    | BinOp::Le
                    | BinOp::Ge
                    | BinOp::LAnd
                    | BinOp::LOr => Some(("boolean".to_owned(), "boolean".to_owned())),
                    BinOp::Add => {
                        let left = self.infer_expr_type(&binary.left, owner)?;
                        let right = self.infer_expr_type(&binary.right, owner)?;
                        if left.0 == "String" || right.0 == "String" {
                            Some(("String".to_owned(), "String".to_owned()))
                        } else {
                            numeric_binary_display(&left.1, &right.1)
                        }
                    }
                    BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => {
                        let left = self.infer_expr_type(&binary.left, owner)?;
                        let right = self.infer_expr_type(&binary.right, owner)?;
                        numeric_binary_display(&left.1, &right.1)
                    }
                    BinOp::And | BinOp::Or | BinOp::Xor => {
                        let left = self.infer_expr_type(&binary.left, owner)?;
                        let right = self.infer_expr_type(&binary.right, owner)?;
                        if left.0 == "boolean" && right.0 == "boolean" {
                            Some(("boolean".to_owned(), "boolean".to_owned()))
                        } else {
                            numeric_binary_display(&left.1, &right.1)
                        }
                    }
                    BinOp::LShift | BinOp::RShift | BinOp::URShift => {
                        let (base, _) = self.infer_expr_type(&binary.left, owner)?;
                        let result = if base == "long" { "long" } else { "int" };
                        Some((result.to_owned(), result.to_owned()))
                    }
                }
            }
            Expr::Instanceof(_) => Some(("boolean".to_owned(), "boolean".to_owned())),
            Expr::Conditional(conditional) => {
                let then_type = self.infer_expr_type(&conditional.then_expr, owner);
                let else_type = self.infer_expr_type(&conditional.else_expr, owner);
                match (then_type, else_type) {
                    (Some((then_base, then_display)), Some((else_base, else_display))) => {
                        if then_base == else_base {
                            let normalize = |display: &str| {
                                let trimmed = display.trim();
                                match trimmed.strip_suffix("...") {
                                    Some(element) => format!("{}[]", element.trim()),
                                    None => trimmed.to_owned(),
                                }
                            };
                            let then_text = normalize(&then_display);
                            let else_text = normalize(&else_display);
                            let display = if then_text == else_text {
                                then_text
                            } else if then_text.ends_with("[]") && else_text.ends_with("[]") {
                                format!("{then_base}[]")
                            } else {
                                then_base.clone()
                            };
                            Some((then_base, display))
                        } else if let Some(numeric) = numeric_binary_display(&then_base, &else_base)
                        {
                            Some(numeric)
                        } else {
                            // The least upper bound of two branches: every link of both
                            // hierarchies must be known. Pick the most specific common
                            // ancestor (the one with the most transitive ancestors).
                            let then_ancestors = self.known_ancestors(&then_base);
                            let else_ancestors = self.known_ancestors(&else_base);
                            let common = then_ancestors.as_ref().and_then(|then_ancestors| {
                                let else_ancestors = else_ancestors.as_ref()?;
                                then_ancestors
                                    .iter()
                                    .filter(|ancestor| {
                                        else_ancestors.contains(ancestor)
                                            && ancestor.as_str() != "Object"
                                    })
                                    .max_by_key(|ancestor| {
                                        self.known_ancestors(ancestor)
                                            .map(|list| list.len())
                                            .unwrap_or(0)
                                    })
                                    .or_else(|| {
                                        then_ancestors
                                            .iter()
                                            .find(|ancestor| else_ancestors.contains(ancestor))
                                    })
                            });
                            common.map(|base| (base.clone(), base.clone()))
                        }
                    }
                    (Some(found), None) | (None, Some(found)) => Some(found),
                    (None, None) => None,
                }
            }
            Expr::Assign(assign) => {
                let target_display = match &assign.target {
                    java_lang::ast::AssignTarget::Ident(ident) => {
                        self.variable_type_display(&ident.name, ident.span.start())
                    }
                    java_lang::ast::AssignTarget::FieldAccess(access) => self
                        .infer_expr_type(&Expr::FieldAccess(access.clone()), owner)
                        .map(|(_, display)| display),
                    java_lang::ast::AssignTarget::ArrayAccess(access) => self
                        .infer_expr_type(&Expr::ArrayAccess(access.clone()), owner)
                        .map(|(_, display)| display),
                };
                if let Some(display) = target_display {
                    let base = split_type_display(&display).0.to_owned();
                    if !base.is_empty() {
                        return Some((base, display));
                    }
                }
                self.infer_expr_type(&assign.value, owner)
            }
            _ => None,
        }
    }

    fn visit_expr(&mut self, expr: &Expr, owner: &str, scope_start: usize, scope_end: usize) {
        match expr {
            Expr::Literal(_) | Expr::This(_) | Expr::Super(_) => {}
            Expr::Ident(ident) => self.record_ident_site(ident),
            Expr::ClassLit { type_expr, .. } => self.record_type(type_expr),
            Expr::Paren { expr, .. } => self.visit_expr(expr, owner, scope_start, scope_end),
            Expr::FieldAccess(access) => {
                if !matches!(access.field.name.as_str(), "this" | "super") {
                    let target = self.infer_expr_type(&access.target, owner);
                    self.field_sites.push(FieldSite {
                        name: access.field.name.clone(),
                        name_start: access.field.span.start(),
                        name_end: access.field.span.end(),
                        target_type: target.as_ref().map(|(base, _)| base.clone()),
                        target_display: target.map(|(_, display)| display),
                    });
                }
                self.visit_expr(&access.target, owner, scope_start, scope_end);
            }
            Expr::MethodCall(call) => {
                if let Some(type_args) = &call.type_args {
                    self.record_type_args(type_args);
                }
                if let Some(receiver) = &call.receiver {
                    self.visit_expr(receiver, owner, scope_start, scope_end);
                }
                let mut receiver_type = None;
                let mut receiver_display = None;
                if let Some(receiver) = &call.receiver
                    && let Some((base, display)) = self.infer_expr_type(receiver, owner)
                {
                    receiver_type = Some(base);
                    receiver_display = Some(display);
                }
                let receiver_chain = call
                    .receiver
                    .as_ref()
                    .and_then(|receiver| receiver_chain(receiver));
                let arg_types = call
                    .args
                    .iter()
                    .map(|arg| self.infer_expr_type(arg, owner).map(|(_, display)| display))
                    .collect();
                self.calls.push(CallSite {
                    name: call.method.name.clone(),
                    name_start: call.method.span.start(),
                    name_end: call.method.span.end(),
                    is_constructor: false,
                    target_type: receiver_type.or_else(|| {
                        if call.receiver.is_none() {
                            Some(owner.to_owned())
                        } else {
                            None
                        }
                    }),
                    target_display: receiver_display.clone().or_else(|| {
                        if call.receiver.is_none() {
                            Some(owner.to_owned())
                        } else {
                            None
                        }
                    }),
                    receiver_chain,
                    paren_start: call.paren_span.0.start(),
                    paren_end: call.paren_span.1.end(),
                    args: call
                        .args
                        .iter()
                        .map(|arg| {
                            let span = arg.span();
                            (span.start(), span.end())
                        })
                        .collect(),
                    arg_types,
                    in_catching_try: self.catching_try_depth > 0,
                });
                let lambda_arg_types = if call.args.iter().any(|arg| matches!(arg, Expr::Lambda(_)))
                {
                    let display = receiver_display.clone().or_else(|| {
                        if call.receiver.is_none() {
                            Some(owner.to_owned())
                        } else {
                            None
                        }
                    });
                    display
                        .map(|display| {
                            self.expected_lambda_arg_types(
                                &display,
                                &call.method.name,
                                call.args.len(),
                            )
                        })
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                for (index, arg) in call.args.iter().enumerate() {
                    if let Expr::Lambda(lambda) = arg {
                        let expected = lambda_arg_types
                            .get(index)
                            .and_then(|types| types.as_deref());
                        self.visit_lambda(owner, lambda, expected);
                    } else {
                        self.visit_expr(arg, owner, scope_start, scope_end);
                    }
                }
            }
            Expr::ArrayAccess(access) => {
                self.visit_expr(&access.array, owner, scope_start, scope_end);
                self.visit_expr(&access.index, owner, scope_start, scope_end);
            }
            Expr::MethodRef(method_ref) => {
                match &method_ref.target {
                    java_lang::ast::MethodRefTarget::Type(path)
                    | java_lang::ast::MethodRefTarget::SuperFromType {
                        type_name: path, ..
                    } => {
                        self.record_path(path);
                    }
                    java_lang::ast::MethodRefTarget::ArrayType(ty) => self.record_type(ty),
                    java_lang::ast::MethodRefTarget::Expr(target) => {
                        self.visit_expr(target, owner, scope_start, scope_end);
                    }
                    java_lang::ast::MethodRefTarget::Super(_) => {}
                }
                if let Some(type_args) = &method_ref.type_args {
                    self.record_type_args(type_args);
                }
            }
            Expr::ArrayNew(array) => {
                self.record_type(&array.elem_type);
                for dim in &array.dim_exprs {
                    self.visit_expr(&dim.expr, owner, scope_start, scope_end);
                }
                if let Some(initializer) = &array.initializer {
                    for element in &initializer.elements {
                        self.visit_expr(element, owner, scope_start, scope_end);
                    }
                }
            }
            Expr::Cast(cast) => {
                self.record_type(&cast.target_type);
                self.visit_expr(&cast.expr, owner, scope_start, scope_end);
            }
            Expr::Binary(binary) => {
                self.visit_expr(&binary.left, owner, scope_start, scope_end);
                self.visit_expr(&binary.right, owner, scope_start, scope_end);
            }
            Expr::Unary(unary) => self.visit_expr(&unary.expr, owner, scope_start, scope_end),
            Expr::Instanceof(instanceof) => {
                match &instanceof.pattern {
                    java_lang::ast::InstanceofPattern::Type(ty) => {
                        self.record_type(ty);
                    }
                    java_lang::ast::InstanceofPattern::Pattern(pattern) => {
                        self.has_pattern_locals = true;
                        self.record_pattern(pattern);
                    }
                }
                self.visit_expr(&instanceof.expr, owner, scope_start, scope_end);
            }
            Expr::Assign(assign) => {
                if matches!(assign.op.op, java_lang::ast::AssignOp::Assign) {
                    let expected = match &assign.target {
                        java_lang::ast::AssignTarget::Ident(ident) => {
                            self.variable_type_display(&ident.name, ident.span.start())
                        }
                        java_lang::ast::AssignTarget::FieldAccess(access) => self
                            .infer_expr_type(&Expr::FieldAccess(access.clone()), owner)
                            .map(|(_, display)| display),
                        java_lang::ast::AssignTarget::ArrayAccess(access) => self
                            .infer_expr_type(&Expr::ArrayAccess(access.clone()), owner)
                            .map(|(_, display)| display),
                    };
                    if let Some(expected) = expected
                        && let Some((_, actual_display)) =
                            self.infer_expr_type(&assign.value, owner)
                    {
                        let span = assign.value.span();
                        self.check_incompatible_types(&actual_display, &expected, span);
                    }
                }
                match &assign.target {
                    java_lang::ast::AssignTarget::Ident(ident) => self.record_ident_site(ident),
                    java_lang::ast::AssignTarget::FieldAccess(access) => {
                        self.visit_expr(&access.target, owner, scope_start, scope_end);
                    }
                    java_lang::ast::AssignTarget::ArrayAccess(access) => {
                        self.visit_expr(&access.array, owner, scope_start, scope_end);
                        self.visit_expr(&access.index, owner, scope_start, scope_end);
                    }
                }
                let lambda_expected = match (&assign.target, assign.value.as_ref()) {
                    (java_lang::ast::AssignTarget::Ident(ident), Expr::Lambda(_)) => self
                        .variable_type_display(&ident.name, ident.span.start())
                        .and_then(|display| self.lambda_param_types_for_functional_type(&display)),
                    _ => None,
                };
                if let Expr::Lambda(lambda) = assign.value.as_ref() {
                    self.visit_lambda(owner, lambda, lambda_expected.as_deref());
                } else {
                    self.visit_expr(&assign.value, owner, scope_start, scope_end);
                }
            }
            Expr::Conditional(conditional) => {
                self.visit_expr(&conditional.cond, owner, scope_start, scope_end);
                self.visit_expr(&conditional.then_expr, owner, scope_start, scope_end);
                self.visit_expr(&conditional.else_expr, owner, scope_start, scope_end);
            }
            Expr::Lambda(lambda) => {
                self.visit_lambda(owner, lambda, None);
            }
            Expr::Switch(switch) => {
                self.visit_expr(&switch.selector, owner, scope_start, scope_end);
                let switch_start = switch.brace_span.0.start();
                let switch_end = switch.brace_span.1.end();
                for arm in &switch.cases {
                    match arm {
                        SwitchArm::Expr(case, _, body) => {
                            self.visit_switch_case(case, owner, switch_start, switch_end);
                            self.visit_expr(body, owner, switch_start, switch_end);
                        }
                        SwitchArm::Block(case, _, block) => {
                            self.visit_switch_case(case, owner, switch_start, switch_end);
                            self.visit_block(owner, block, None);
                        }
                        SwitchArm::Throw(case, _, body) => {
                            self.visit_switch_case(case, owner, switch_start, switch_end);
                            self.visit_expr(body, owner, switch_start, switch_end);
                        }
                        SwitchArm::Colon(case, stmts) => {
                            self.visit_switch_case(case, owner, switch_start, switch_end);
                            for stmt in stmts {
                                self.visit_stmt(stmt, owner, switch_start, switch_end);
                            }
                        }
                    }
                }
            }
            Expr::NewClass(new_class) => {
                self.record_path(&new_class.class_type);
                if let Some(type_args) = &new_class.type_args {
                    self.record_type_args(type_args);
                }
                let class_display = path_display(&new_class.class_type);
                let (class_name, _) = split_type_display(&class_display);
                let class_name = class_name.to_owned();
                let name_span = new_class.class_type.last_ident().span();
                let arg_types = new_class
                    .args
                    .iter()
                    .map(|arg| self.infer_expr_type(arg, owner).map(|(_, display)| display))
                    .collect();
                self.calls.push(CallSite {
                    name: class_name.clone(),
                    name_start: name_span.start(),
                    name_end: name_span.end(),
                    is_constructor: true,
                    target_type: Some(class_name.clone()),
                    target_display: Some(class_display.clone()),
                    receiver_chain: None,
                    paren_start: new_class.paren_span.0.start(),
                    paren_end: new_class.paren_span.1.end(),
                    args: new_class
                        .args
                        .iter()
                        .map(|arg| {
                            let span = arg.span();
                            (span.start(), span.end())
                        })
                        .collect(),
                    arg_types,
                    in_catching_try: self.catching_try_depth > 0,
                });
                for arg in &new_class.args {
                    self.visit_expr(arg, owner, scope_start, scope_end);
                }
                if let Some(body) = &new_class.body {
                    let supertype = qualified_type_head(&class_display);
                    self.visit_anonymous_body(body, owner, supertype, scope_start, scope_end);
                }
            }
            Expr::ArrayInit(init) => {
                for element in &init.elements {
                    self.visit_expr(element, owner, scope_start, scope_end);
                }
            }
        }
    }

    fn visit_lambda(
        &mut self,
        owner: &str,
        lambda: &java_lang::ast::LambdaExpr,
        expected: Option<&[String]>,
    ) {
        let lambda_start = lambda.span.start();
        let lambda_end = lambda.span.end();
        match &lambda.params {
            java_lang::ast::LambdaParams::List { params, .. } => {
                for (index, param) in params.iter().enumerate() {
                    self.record_modifiers(&param.modifiers);
                    self.record_type(&param.ty);
                    if let java_lang::ast::LambdaParamName::Named(name) = &param.name {
                        let mut base = base_type_name(&param.ty);
                        let mut display = type_display(&param.ty);
                        if (base.is_empty() || base == "var")
                            && let Some(inferred) = expected.and_then(|types| types.get(index))
                        {
                            let (inferred_base, _) = split_type_display(inferred);
                            base = inferred_base.to_owned();
                            display = inferred.clone();
                        }
                        self.add_local(owner, name, base, display, lambda_start, lambda_end, "");
                    }
                }
            }
            java_lang::ast::LambdaParams::IdentList { idents, .. } => {
                for (index, name) in idents.iter().enumerate() {
                    if let java_lang::ast::LambdaParamName::Named(name) = name {
                        let (base, display) = expected
                            .and_then(|types| types.get(index))
                            .map(|inferred| {
                                (split_type_display(inferred).0.to_owned(), inferred.clone())
                            })
                            .unwrap_or_else(|| (String::new(), "var".to_owned()));
                        self.add_local(owner, name, base, display, lambda_start, lambda_end, "");
                    }
                }
            }
            java_lang::ast::LambdaParams::Single(name) => {
                if let java_lang::ast::LambdaParamName::Named(name) = name {
                    let (base, display) = expected
                        .and_then(|types| types.first())
                        .map(|inferred| {
                            (split_type_display(inferred).0.to_owned(), inferred.clone())
                        })
                        .unwrap_or_else(|| (String::new(), "var".to_owned()));
                    self.add_local(owner, name, base, display, lambda_start, lambda_end, "");
                }
            }
        }
        let saved_return = self.current_return.take();
        // Checked exceptions of a lambda body are checked against its target
        // functional interface, which is not tracked here; stay conservative.
        let saved_catching = self.catching_try_depth;
        self.catching_try_depth += 1;
        match &lambda.body {
            java_lang::ast::LambdaBody::Expr(body) => {
                self.visit_expr(body, owner, lambda_start, lambda_end);
            }
            java_lang::ast::LambdaBody::Block(block) => {
                self.visit_block(owner, block, None);
            }
        }
        self.catching_try_depth = saved_catching;
        self.current_return = saved_return;
    }

    /// Expected parameter types for lambda arguments of a call, derived from
    /// the target functional-interface parameter types of each overload.
    fn expected_lambda_arg_types(
        &self,
        receiver_display: &str,
        method_name: &str,
        arg_count: usize,
    ) -> Vec<Option<Vec<String>>> {
        let find = |members: Vec<MemberType>| -> Option<Vec<Option<Vec<String>>>> {
            let candidates: Vec<Vec<String>> = members
                .into_iter()
                .filter(|member| member.name == method_name && member.kind == SymbolKind::Method)
                .map(|member| split_signature_params(&member.detail))
                .collect();
            if candidates.is_empty() {
                return None;
            }
            let params = candidates
                .iter()
                .find(|params| {
                    let has_varargs = params.last().is_some_and(|param| param.contains("..."));
                    if has_varargs {
                        arg_count >= params.len().saturating_sub(1)
                    } else {
                        arg_count == params.len()
                    }
                })
                .cloned()
                .or_else(|| candidates.into_iter().next())?;
            Some(
                params
                    .iter()
                    .map(|param| {
                        let ty = signature_param_type_display(param);
                        self.lambda_param_types_for_functional_type(&ty)
                    })
                    .collect(),
            )
        };
        find(self.inherited_members_named(receiver_display, method_name))
            .or_else(|| {
                self.external_members_if_enabled(receiver_display)
                    .and_then(&find)
            })
            .unwrap_or_default()
    }

    fn lambda_param_types_for_functional_type(&self, type_display: &str) -> Option<Vec<String>> {
        let (base, _) = split_type_display(type_display);
        if base.is_empty() {
            return None;
        }
        let mut members = self.all_members_with_inherited_for(type_display);
        if !members
            .iter()
            .any(|member| member.kind == SymbolKind::Method)
        {
            if let Some(builtin) = self.external_members_if_enabled(type_display) {
                members = builtin;
            }
        }
        let known_method = match base {
            "Predicate" => Some("test"),
            "Consumer" | "BiConsumer" => Some("accept"),
            "Function" | "UnaryOperator" | "BinaryOperator" => Some("apply"),
            "Comparator" => Some("compare"),
            "Supplier" => Some("get"),
            "Runnable" => Some("run"),
            "Callable" => Some("call"),
            _ => None,
        };
        let method_name = if let Some(name) = known_method {
            name.to_owned()
        } else {
            let mut names: Vec<String> = Vec::new();
            for member in &members {
                if member.kind == SymbolKind::Method
                    && !member.is_static
                    && !names.contains(&member.name)
                {
                    names.push(member.name.clone());
                }
            }
            if names.len() == 1 {
                names.remove(0)
            } else {
                return None;
            }
        };
        let member = members
            .iter()
            .find(|member| member.kind == SymbolKind::Method && member.name == method_name)?;
        let params = split_signature_params(&member.detail);
        if params.is_empty() {
            return Some(Vec::new());
        }
        let mut result = Vec::new();
        for param in params {
            let display = signature_param_type_display(&param);
            result.push(unwrap_wildcard_type(&display)?);
        }
        Some(result)
    }

    fn visit_anonymous_body(
        &mut self,
        body: &ClassBodyDeclList,
        owner: &str,
        base: &str,
        scope_start: usize,
        scope_end: usize,
    ) {
        let synthetic = format!("{owner}$anonymous@{}", body.brace_span.0.start());
        let type_start = body.brace_span.0.start();
        let type_end = body.brace_span.1.end();
        let type_index = self.start_type(
            &synthetic,
            SymbolKind::Class,
            (type_start, type_start),
            (type_start, type_end),
            vec![base.to_owned()],
            vec![base.to_owned()],
            Vec::new(),
            Vec::new(),
        );
        for member in &body.declarations {
            let span = member.span();
            let _ = (scope_start, scope_end);
            let _ = span;
            self.visit_class_body_decl(&synthetic, type_index, member);
        }
    }

    fn visit_switch_case(
        &mut self,
        case: &SwitchCase,
        owner: &str,
        scope_start: usize,
        scope_end: usize,
    ) {
        match case {
            SwitchCase::CaseValues { values, .. } => {
                let previous = self.suppress_ident_sites;
                self.suppress_ident_sites = true;
                for value in values {
                    self.visit_expr(value, owner, scope_start, scope_end);
                }
                self.suppress_ident_sites = previous;
            }
            SwitchCase::CaseNull { .. } | SwitchCase::CaseNullDefault { .. } => {}
            SwitchCase::CasePattern { pattern, guard, .. } => {
                self.has_pattern_locals = true;
                self.record_pattern(pattern);
                if let Some(guard) = guard.as_ref() {
                    self.visit_expr(&guard.expr, owner, scope_start, scope_end);
                }
            }
            SwitchCase::Default { .. } => {}
        }
    }
}

fn type_is_resolved(universe: &mut crate::typeenv::Universe, ty: crate::types::TypeId) -> bool {
    match crate::types::get(ty) {
        crate::types::Ty::Unknown | crate::types::Ty::Null => false,
        crate::types::Ty::Prim(_) | crate::types::Ty::Void => true,
        crate::types::Ty::Class(class_ty) => {
            universe.class_exists(&class_ty.name)
                && class_ty
                    .args
                    .iter()
                    .all(|&arg| type_is_resolved(universe, arg))
        }
        crate::types::Ty::Array(element) => type_is_resolved(universe, element),
        crate::types::Ty::Var(var) => {
            let data = crate::types::var_data(var);
            data.bounds.iter().all(|&b| type_is_resolved(universe, b))
        }
        crate::types::Ty::Wildcard { bound, .. } => {
            bound.is_none_or(|bound| type_is_resolved(universe, bound))
        }
        crate::types::Ty::Intersection(parts) => {
            parts.iter().all(|&part| type_is_resolved(universe, part))
        }
    }
}

fn collect_type_vars(
    ty_id: crate::types::TypeId,
    out: &mut Vec<crate::types::TypeVarId>,
    seen: &mut std::collections::HashSet<crate::types::TypeId>,
) {
    use crate::types::Ty;
    if !seen.insert(ty_id) {
        return;
    }
    match crate::types::get(ty_id) {
        Ty::Var(var) => out.push(var),
        Ty::Class(class_ty) => {
            for &arg in &class_ty.args {
                collect_type_vars(arg, out, seen);
            }
            if let Some(enclosing) = class_ty.enclosing {
                collect_type_vars(enclosing, out, seen);
            }
        }
        Ty::Array(element) => collect_type_vars(element, out, seen),
        Ty::Wildcard {
            bound: Some(bound), ..
        } => collect_type_vars(bound, out, seen),
        Ty::Wildcard { bound: None, .. } => {}
        Ty::Intersection(parts) => {
            for part in parts {
                collect_type_vars(part, out, seen);
            }
        }
        _ => {}
    }
}

/// Replaces expected-side type variables with same-named variables from the
/// actual type so legacy expected text does not introduce fresh identities.
fn align_type_var_names(
    actual: crate::types::TypeId,
    expected: crate::types::TypeId,
) -> crate::types::TypeId {
    let mut actual_vars = Vec::new();
    let mut seen = std::collections::HashSet::new();
    collect_type_vars(actual, &mut actual_vars, &mut seen);
    let mut by_name: HashMap<String, crate::types::TypeId> = HashMap::new();
    for var in actual_vars {
        let data = crate::types::var_data(var);
        by_name
            .entry(data.name.to_string())
            .or_insert_with(|| crate::types::var_type(var));
    }
    let mut expected_vars = Vec::new();
    let mut seen = std::collections::HashSet::new();
    collect_type_vars(expected, &mut expected_vars, &mut seen);
    let mut subst = crate::types::Subst::new();
    for var in expected_vars {
        let data = crate::types::var_data(var);
        if let Some(&replacement) = by_name.get(data.name.as_ref()) {
            subst.insert(var, replacement);
        }
    }
    crate::types::substitute(expected, &subst)
}

fn normalize_legacy_type(text: &str) -> String {
    let mut value = text.trim().to_owned();
    value = value.replace(' ', "");
    value = value.replace("java.lang.", "");
    value
}

fn is_primitive_type(name: &str) -> bool {
    matches!(
        name,
        "byte" | "short" | "int" | "long" | "float" | "double" | "boolean" | "char" | "void"
    )
}

fn numeric_binary_display(left: &str, right: &str) -> Option<(String, String)> {
    const NUMERIC: &[&str] = &["byte", "short", "char", "int", "long", "float", "double"];
    let left_base = split_type_display(left).0;
    let right_base = split_type_display(right).0;
    if !NUMERIC.contains(&left_base) || !NUMERIC.contains(&right_base) {
        return None;
    }
    let result = if left_base == "double" || right_base == "double" {
        "double"
    } else if left_base == "float" || right_base == "float" {
        "float"
    } else if left_base == "long" || right_base == "long" {
        "long"
    } else {
        "int"
    };
    Some((result.to_owned(), result.to_owned()))
}

fn param_site(param: &FormalParameter) -> ParamSite {
    match param {
        FormalParameter::Normal { ty, name, .. } => {
            let display = type_display(ty);
            let base = base_type_name(ty);
            let dims = display.matches("[]").count();
            ParamSite {
                name: name
                    .as_ref()
                    .map(|name| name.name.clone())
                    .unwrap_or_default(),
                varargs: false,
                type_name: format!("{base}{}", "[]".repeat(dims)),
            }
        }
        FormalParameter::VarArgs { ty, name, .. } => {
            let display = type_display(ty);
            let base = base_type_name(ty);
            let dims = display.matches("[]").count() + 1;
            ParamSite {
                name: name
                    .as_ref()
                    .map(|name| name.name.clone())
                    .unwrap_or_default(),
                varargs: true,
                type_name: format!("{base}{}", "[]".repeat(dims)),
            }
        }
    }
}

fn span_tuple(span: Span) -> (usize, usize) {
    (span.start(), span.end())
}

fn expr_is_true_literal(expr: &Expr) -> bool {
    matches!(expr, Expr::Literal(java_lang::ast::Lit::Bool(lit)) if lit.value)
}

fn block_completes_normally(block: &Block) -> bool {
    block.stmts.iter().all(stmt_completes_normally)
}

fn collect_local_stmt_labels(stmt: &Stmt, labels: &mut std::collections::HashSet<String>) {
    match stmt {
        Stmt::Block(block) => {
            for stmt in &block.stmts {
                collect_local_stmt_labels(stmt, labels);
            }
        }
        Stmt::Labeled(labeled) => {
            labels.insert(labeled.label.name.clone());
            collect_local_stmt_labels(&labeled.stmt, labels);
        }
        Stmt::If(if_stmt) => {
            collect_local_stmt_labels(&if_stmt.then_stmt, labels);
            if let Some((_, else_stmt)) = &if_stmt.else_clause {
                collect_local_stmt_labels(else_stmt, labels);
            }
        }
        Stmt::Switch(switch) => {
            for group in &switch.cases {
                for stmt in &group.stmts {
                    collect_local_stmt_labels(stmt, labels);
                }
            }
        }
        Stmt::While(w) => collect_local_stmt_labels(&w.body, labels),
        Stmt::DoWhile(d) => collect_local_stmt_labels(&d.body, labels),
        Stmt::For(f) => collect_local_stmt_labels(&f.body, labels),
        Stmt::EnhancedFor(e) => collect_local_stmt_labels(&e.body, labels),
        Stmt::Synchronized(s) => {
            for stmt in &s.body.stmts {
                collect_local_stmt_labels(stmt, labels);
            }
        }
        Stmt::Try(t) => {
            let (block, catches, finally_block) = match t {
                TryStmt::Basic {
                    block,
                    catches,
                    finally_block,
                    ..
                }
                | TryStmt::TryWithResources {
                    block,
                    catches,
                    finally_block,
                    ..
                } => (block, catches, finally_block),
            };
            for stmt in &block.stmts {
                collect_local_stmt_labels(stmt, labels);
            }
            for catch in catches {
                for stmt in &catch.block.stmts {
                    collect_local_stmt_labels(stmt, labels);
                }
            }
            if let Some((_, block)) = finally_block {
                for stmt in &block.stmts {
                    collect_local_stmt_labels(stmt, labels);
                }
            }
        }
        _ => {}
    }
}

fn stmt_has_exiting_break(
    stmt: &Stmt,
    depth: u32,
    local_labels: &std::collections::HashSet<String>,
) -> bool {
    match stmt {
        Stmt::Break(jump) => match &jump.label {
            Some(label) => !local_labels.contains(&label.name),
            None => depth == 0,
        },
        Stmt::Continue(_) | Stmt::Empty(_) | Stmt::Assert(_) | Stmt::ClassDecl(_) => false,
        Stmt::Block(block) => block
            .stmts
            .iter()
            .any(|stmt| stmt_has_exiting_break(stmt, depth, local_labels)),
        Stmt::Labeled(labeled) => stmt_has_exiting_break(&labeled.stmt, depth, local_labels),
        Stmt::Expr(_)
        | Stmt::LocalVarDecl(_)
        | Stmt::Return(_)
        | Stmt::Throw(_)
        | Stmt::Yield(_) => false,
        Stmt::If(if_stmt) => {
            stmt_has_exiting_break(&if_stmt.then_stmt, depth, local_labels)
                || if_stmt
                    .else_clause
                    .as_ref()
                    .is_some_and(|(_, s)| stmt_has_exiting_break(s, depth, local_labels))
        }
        Stmt::Switch(switch) => switch.cases.iter().any(|group| {
            group
                .stmts
                .iter()
                .any(|stmt| stmt_has_exiting_break(stmt, depth + 1, local_labels))
        }),
        Stmt::While(w) => stmt_has_exiting_break(&w.body, depth + 1, local_labels),
        Stmt::DoWhile(d) => stmt_has_exiting_break(&d.body, depth + 1, local_labels),
        Stmt::For(f) => stmt_has_exiting_break(&f.body, depth + 1, local_labels),
        Stmt::EnhancedFor(e) => stmt_has_exiting_break(&e.body, depth + 1, local_labels),
        Stmt::Synchronized(s) => s
            .body
            .stmts
            .iter()
            .any(|stmt| stmt_has_exiting_break(stmt, depth, local_labels)),
        Stmt::Try(t) => {
            let (block, catches, finally_block) = match t {
                TryStmt::Basic {
                    block,
                    catches,
                    finally_block,
                    ..
                }
                | TryStmt::TryWithResources {
                    block,
                    catches,
                    finally_block,
                    ..
                } => (block, catches, finally_block),
            };
            block
                .stmts
                .iter()
                .any(|stmt| stmt_has_exiting_break(stmt, depth, local_labels))
                || catches.iter().any(|catch| {
                    catch
                        .block
                        .stmts
                        .iter()
                        .any(|stmt| stmt_has_exiting_break(stmt, depth, local_labels))
                })
                || finally_block.as_ref().is_some_and(|(_, block)| {
                    block
                        .stmts
                        .iter()
                        .any(|stmt| stmt_has_exiting_break(stmt, depth, local_labels))
                })
        }
    }
}

fn loop_body_has_exiting_break(body: &Stmt) -> bool {
    let mut labels = std::collections::HashSet::new();
    collect_local_stmt_labels(body, &mut labels);
    stmt_has_exiting_break(body, 0, &labels)
}

fn stmt_has_break_to_label(stmt: &Stmt, target: &str) -> bool {
    match stmt {
        Stmt::Break(jump) => jump
            .label
            .as_ref()
            .is_some_and(|label| label.name == target),
        Stmt::Block(block) => block
            .stmts
            .iter()
            .any(|stmt| stmt_has_break_to_label(stmt, target)),
        Stmt::Labeled(labeled) => {
            labeled.label.name == target || stmt_has_break_to_label(&labeled.stmt, target)
        }
        Stmt::If(if_stmt) => {
            stmt_has_break_to_label(&if_stmt.then_stmt, target)
                || if_stmt
                    .else_clause
                    .as_ref()
                    .is_some_and(|(_, s)| stmt_has_break_to_label(s, target))
        }
        Stmt::Switch(switch) => switch.cases.iter().any(|group| {
            group
                .stmts
                .iter()
                .any(|stmt| stmt_has_break_to_label(stmt, target))
        }),
        Stmt::While(w) => stmt_has_break_to_label(&w.body, target),
        Stmt::DoWhile(d) => stmt_has_break_to_label(&d.body, target),
        Stmt::For(f) => stmt_has_break_to_label(&f.body, target),
        Stmt::EnhancedFor(e) => stmt_has_break_to_label(&e.body, target),
        Stmt::Synchronized(s) => s
            .body
            .stmts
            .iter()
            .any(|stmt| stmt_has_break_to_label(stmt, target)),
        Stmt::Try(t) => {
            let (block, catches, finally_block) = match t {
                TryStmt::Basic {
                    block,
                    catches,
                    finally_block,
                    ..
                }
                | TryStmt::TryWithResources {
                    block,
                    catches,
                    finally_block,
                    ..
                } => (block, catches, finally_block),
            };
            block
                .stmts
                .iter()
                .any(|stmt| stmt_has_break_to_label(stmt, target))
                || catches.iter().any(|catch| {
                    catch
                        .block
                        .stmts
                        .iter()
                        .any(|stmt| stmt_has_break_to_label(stmt, target))
                })
                || finally_block.as_ref().is_some_and(|(_, block)| {
                    block
                        .stmts
                        .iter()
                        .any(|stmt| stmt_has_break_to_label(stmt, target))
                })
        }
        _ => false,
    }
}

fn stmt_completes_normally(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Return(_) | Stmt::Throw(_) | Stmt::Yield(_) | Stmt::Break(_) | Stmt::Continue(_) => {
            false
        }
        Stmt::Block(block) => block_completes_normally(block),
        Stmt::If(if_stmt) => match &if_stmt.else_clause {
            Some((_, else_stmt)) => {
                stmt_completes_normally(&if_stmt.then_stmt) || stmt_completes_normally(else_stmt)
            }
            None => true,
        },
        Stmt::While(while_stmt) => {
            !(expr_is_true_literal(&while_stmt.cond)
                && !loop_body_has_exiting_break(&while_stmt.body))
        }
        Stmt::DoWhile(do_while) => {
            !(expr_is_true_literal(&do_while.cond) && !loop_body_has_exiting_break(&do_while.body))
        }
        Stmt::For(for_stmt) => {
            let infinite = match &for_stmt.cond {
                None => true,
                Some(cond) => expr_is_true_literal(cond),
            };
            !(infinite && !loop_body_has_exiting_break(&for_stmt.body))
        }
        Stmt::EnhancedFor(_) => true,
        Stmt::Labeled(labeled) => {
            stmt_has_break_to_label(&labeled.stmt, &labeled.label.name)
                || stmt_completes_normally(&labeled.stmt)
        }
        Stmt::Synchronized(sync_stmt) => block_completes_normally(&sync_stmt.body),
        Stmt::Try(try_stmt) => {
            let (block, catches, finally_block) = match try_stmt {
                TryStmt::Basic {
                    block,
                    catches,
                    finally_block,
                    ..
                } => (block, catches, finally_block),
                TryStmt::TryWithResources {
                    block,
                    catches,
                    finally_block,
                    ..
                } => (block, catches, finally_block),
            };
            if let Some((_, finally)) = finally_block
                && !block_completes_normally(finally)
            {
                return false;
            }
            block_completes_normally(block)
                || catches
                    .iter()
                    .any(|catch| block_completes_normally(&catch.block))
        }
        _ => true,
    }
}

fn block_has_break(block: &Block) -> bool {
    block.stmts.iter().any(stmt_has_break)
}

fn stmt_has_break(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Break(_) => true,
        Stmt::Continue(_) => false,
        Stmt::Block(block) => block_has_break(block),
        Stmt::Labeled(labeled) => stmt_has_break(&labeled.stmt),
        Stmt::If(if_stmt) => {
            stmt_has_break(&if_stmt.then_stmt)
                || if_stmt
                    .else_clause
                    .as_ref()
                    .is_some_and(|(_, else_stmt)| stmt_has_break(else_stmt))
        }
        Stmt::While(_) | Stmt::DoWhile(_) | Stmt::For(_) | Stmt::EnhancedFor(_) => {
            stmt_has_labeled_break(stmt)
        }
        Stmt::Synchronized(sync_stmt) => block_has_break(&sync_stmt.body),
        Stmt::Try(try_stmt) => {
            let (block, catches, finally_block) = match try_stmt {
                TryStmt::Basic {
                    block,
                    catches,
                    finally_block,
                    ..
                } => (block, catches, finally_block),
                TryStmt::TryWithResources {
                    block,
                    catches,
                    finally_block,
                    ..
                } => (block, catches, finally_block),
            };
            block_has_break(block)
                || catches.iter().any(|catch| block_has_break(&catch.block))
                || finally_block
                    .as_ref()
                    .is_some_and(|(_, block)| block_has_break(block))
        }
        Stmt::Switch(_) => stmt_has_labeled_break(stmt),
        _ => false,
    }
}

/// A labeled break can jump out of an enclosing loop through nested loops and
/// switches; an unlabeled break stays in its own statement.
fn stmt_has_labeled_break(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Break(jump) => jump.label.is_some(),
        Stmt::Continue(_) | Stmt::Empty(_) | Stmt::Assert(_) | Stmt::ClassDecl(_) => false,
        Stmt::Block(block) => block.stmts.iter().any(stmt_has_labeled_break),
        Stmt::Labeled(labeled) => stmt_has_labeled_break(&labeled.stmt),
        Stmt::Expr(_)
        | Stmt::LocalVarDecl(_)
        | Stmt::Return(_)
        | Stmt::Throw(_)
        | Stmt::Yield(_) => false,
        Stmt::If(if_stmt) => {
            stmt_has_labeled_break(&if_stmt.then_stmt)
                || if_stmt
                    .else_clause
                    .as_ref()
                    .is_some_and(|(_, else_stmt)| stmt_has_labeled_break(else_stmt))
        }
        Stmt::While(while_stmt) => stmt_has_labeled_break(&while_stmt.body),
        Stmt::DoWhile(do_while) => stmt_has_labeled_break(&do_while.body),
        Stmt::For(for_stmt) => stmt_has_labeled_break(&for_stmt.body),
        Stmt::EnhancedFor(enhanced) => stmt_has_labeled_break(&enhanced.body),
        Stmt::Synchronized(sync_stmt) => sync_stmt.body.stmts.iter().any(stmt_has_labeled_break),
        Stmt::Try(try_stmt) => {
            let (block, catches, finally_block) = match try_stmt {
                TryStmt::Basic {
                    block,
                    catches,
                    finally_block,
                    ..
                }
                | TryStmt::TryWithResources {
                    block,
                    catches,
                    finally_block,
                    ..
                } => (block, catches, finally_block),
            };
            block.stmts.iter().any(stmt_has_labeled_break)
                || catches
                    .iter()
                    .any(|catch| catch.block.stmts.iter().any(stmt_has_labeled_break))
                || finally_block
                    .as_ref()
                    .is_some_and(|(_, block)| block.stmts.iter().any(stmt_has_labeled_break))
        }
        Stmt::Switch(switch_stmt) => switch_stmt
            .cases
            .iter()
            .any(|group| group.stmts.iter().any(stmt_has_labeled_break)),
    }
}

fn push_unique_member(out: &mut Vec<MemberType>, member: MemberType) {
    if !out.iter().any(|existing| {
        existing.name == member.name
            && existing.kind == member.kind
            && existing.detail == member.detail
    }) {
        out.push(member);
    }
}

fn object_member_types() -> Vec<MemberType> {
    const METHODS: &[(&str, &str, &str)] = &[
        ("equals", "boolean", "boolean equals(Object obj)"),
        ("hashCode", "int", "int hashCode()"),
        ("toString", "String", "String toString()"),
        ("getClass", "Class", "Class getClass()"),
        ("notify", "void", "void notify()"),
        ("notifyAll", "void", "void notifyAll()"),
        ("wait", "void", "void wait()"),
        ("wait", "void", "void wait(long timeout)"),
        ("wait", "void", "void wait(long timeout, int nanos)"),
        ("clone", "Object", "Object clone()"),
        ("finalize", "void", "void finalize()"),
    ];
    METHODS
        .iter()
        .map(|(name, type_name, detail)| MemberType {
            name: (*name).to_owned(),
            kind: SymbolKind::Method,
            type_name: (*type_name).to_owned(),
            type_display: (*type_name).to_owned(),
            detail: (*detail).to_owned(),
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
            is_public: !matches!(*name, "clone" | "finalize"),
            is_protected: matches!(*name, "clone" | "finalize"),
            is_deprecated: false,
            throws: Vec::new(),
        })
        .collect()
}

fn member_parameter_types(detail: &str) -> Vec<(String, bool)> {
    split_signature_params(detail)
        .into_iter()
        .map(|param| {
            let varargs = param.contains("...");
            (signature_param_type_display(&param), varargs)
        })
        .collect()
}

fn block_contains_switch(block: &Block) -> bool {
    block.stmts.iter().any(stmt_contains_switch)
}

fn stmt_contains_switch(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Switch(_) => true,
        Stmt::Block(block) => block_contains_switch(block),
        Stmt::Labeled(labeled) => stmt_contains_switch(&labeled.stmt),
        Stmt::If(if_stmt) => {
            stmt_contains_switch(&if_stmt.then_stmt)
                || if_stmt
                    .else_clause
                    .as_ref()
                    .is_some_and(|(_, else_stmt)| stmt_contains_switch(else_stmt))
        }
        Stmt::While(while_stmt) => stmt_contains_switch(&while_stmt.body),
        Stmt::DoWhile(do_while) => stmt_contains_switch(&do_while.body),
        Stmt::For(for_stmt) => stmt_contains_switch(&for_stmt.body),
        Stmt::EnhancedFor(enhanced) => stmt_contains_switch(&enhanced.body),
        Stmt::Synchronized(sync_stmt) => block_contains_switch(&sync_stmt.body),
        Stmt::Try(try_stmt) => {
            let (block, catches, finally_block) = match try_stmt {
                TryStmt::Basic {
                    block,
                    catches,
                    finally_block,
                    ..
                } => (block, catches, finally_block),
                TryStmt::TryWithResources {
                    block,
                    catches,
                    finally_block,
                    ..
                } => (block, catches, finally_block),
            };
            block_contains_switch(block)
                || catches
                    .iter()
                    .any(|catch| block_contains_switch(&catch.block))
                || finally_block
                    .as_ref()
                    .is_some_and(|(_, block)| block_contains_switch(block))
        }
        _ => false,
    }
}

fn split_signature_params(detail: &str) -> Vec<String> {
    let Some(open) = detail.find('(') else {
        return Vec::new();
    };
    let Some(close) = detail.rfind(')') else {
        return Vec::new();
    };
    if close <= open {
        return Vec::new();
    }
    let inner = &detail[open + 1..close];
    if inner.trim().is_empty() {
        return Vec::new();
    }
    let mut params = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (index, ch) in inner.char_indices() {
        match ch {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth = (depth - 1).max(0),
            ',' if depth == 0 => {
                params.push(inner[start..index].trim().to_owned());
                start = index + 1;
            }
            _ => {}
        }
    }
    let tail = inner[start..].trim();
    if !tail.is_empty() {
        params.push(tail.to_owned());
    }
    params
}

fn signature_param_type_display(param: &str) -> String {
    let trimmed = param.trim();
    let mut depth = 0i32;
    let mut split_at = None;
    for (index, ch) in trimmed.char_indices() {
        match ch {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth = (depth - 1).max(0),
            ch if ch.is_whitespace() && depth == 0 => split_at = Some(index),
            _ => {}
        }
    }
    let type_text = match split_at {
        Some(index) => trimmed[..index].trim(),
        None => trimmed,
    };
    type_text.trim_end_matches("...").trim().to_owned()
}

fn unwrap_wildcard_type(display: &str) -> Option<String> {
    let trimmed = display.trim();
    if let Some(rest) = trimmed.strip_prefix("? extends ") {
        return Some(rest.trim().to_owned());
    }
    if let Some(rest) = trimmed.strip_prefix("? super ") {
        return Some(rest.trim().to_owned());
    }
    if trimmed.is_empty() || trimmed == "?" {
        return None;
    }
    Some(trimmed.to_owned())
}

fn normalized_parameter_types(detail: &str) -> Option<Vec<String>> {
    let open = detail.find('(')?;
    let close = detail.rfind(')')?;
    if close < open {
        return None;
    }
    let inner = detail[open + 1..close].trim();
    if inner.is_empty() {
        return Some(Vec::new());
    }
    let mut params = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (index, ch) in inner.char_indices() {
        match ch {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth = (depth - 1).max(0),
            ',' if depth == 0 => {
                params.push(inner[start..index].trim());
                start = index + 1;
            }
            _ => {}
        }
    }
    params.push(inner[start..].trim());
    Some(params.into_iter().map(parameter_type_erasure).collect())
}

/// Reduces a rendered parameter such as `List<String> names` to its erased
/// type (`List`) so duplicate signatures can be compared.
fn parameter_type_erasure(param: &str) -> String {
    let trimmed = param.trim();
    let mut depth = 0i32;
    let mut split_at = None;
    for (index, ch) in trimmed.char_indices() {
        match ch {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth = (depth - 1).max(0),
            ch if ch.is_whitespace() && depth == 0 => split_at = Some(index),
            _ => {}
        }
    }
    let type_text = match split_at {
        Some(index) => trimmed[..index].trim(),
        None => trimmed,
    };
    let varargs = type_text.ends_with("...");
    let raw = type_text.trim_end_matches("...").trim();
    let mut erased = String::new();
    let mut angle = 0i32;
    for ch in raw.chars() {
        match ch {
            '<' => angle += 1,
            '>' => angle = (angle - 1).max(0),
            _ if angle == 0 && !ch.is_whitespace() => erased.push(ch),
            _ => {}
        }
    }
    if varargs {
        erased.push_str("[]");
    }
    erased
}

fn receiver_chain(expr: &Expr) -> Option<Vec<String>> {
    match expr {
        Expr::Ident(ident) => Some(vec![ident.name.clone()]),
        Expr::This(_) => Some(vec!["this".to_owned()]),
        Expr::FieldAccess(access) => {
            let mut chain = receiver_chain(&access.target)?;
            chain.push(access.field.name.clone());
            Some(chain)
        }
        _ => None,
    }
}

fn path_name(path: &java_lang::ast::Path) -> String {
    path.segments
        .iter()
        .map(|segment| segment.ident.name.as_str())
        .collect::<Vec<_>>()
        .join(".")
}

fn render_type_arguments(args: &java_lang::ast::TypeArguments) -> String {
    if args.args.is_empty() {
        return String::new();
    }
    let rendered = args
        .args
        .iter()
        .map(|arg| match arg {
            java_lang::ast::TypeArgument::Type(ty) => type_display(ty),
            java_lang::ast::TypeArgument::Wildcard(wildcard) => match &wildcard.bound {
                Some(java_lang::ast::WildcardBound::Extends(ty)) => {
                    format!("? extends {}", type_display(ty))
                }
                Some(java_lang::ast::WildcardBound::Super(ty)) => {
                    format!("? super {}", type_display(ty))
                }
                None => "?".to_owned(),
            },
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("<{rendered}>")
}

fn path_display(path: &java_lang::ast::Path) -> String {
    path.segments
        .iter()
        .map(|segment| {
            let mut text = segment.ident.name.clone();
            if let Some(args) = &segment.args {
                text.push_str(&render_type_arguments(args));
            }
            text
        })
        .collect::<Vec<_>>()
        .join(".")
}

fn last_segment(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

/// Simple source name of a stored type, stripping the disambiguating suffix
/// used for duplicate nested declarations (`RunnableExecutorPair#2`).
fn type_simple_name(name: &str) -> &str {
    let name = name.rsplit('.').next().unwrap_or(name);
    name.split_once('#').map(|(base, _)| base).unwrap_or(name)
}

fn import_name(import: &ImportDecl) -> String {
    match import {
        ImportDecl::SingleType { path, .. } => path_name(path),
        ImportDecl::TypeOnDemand { path, .. } => format!("{}.*", path_name(path)),
        ImportDecl::SingleStatic { path, member, .. } => {
            let _ = member;
            path_name(path)
        }
        ImportDecl::StaticOnDemand { path, .. } => format!("{}.*", path_name(path)),
        ImportDecl::Module { name, .. } => path_name(name),
    }
}

fn import_info(import: &ImportDecl) -> ImportInfo {
    let span = import.span();
    let (path, is_static, is_wildcard, is_module, simple_name) = match import {
        ImportDecl::SingleType { path, .. } => {
            let path = path_name(path);
            let simple = path.rsplit('.').next().unwrap_or_default().to_owned();
            (path, false, false, false, simple)
        }
        ImportDecl::TypeOnDemand { path, .. } => (
            format!("{}.*", path_name(path)),
            false,
            true,
            false,
            String::new(),
        ),
        ImportDecl::SingleStatic { path, member, .. } => {
            (path_name(path), true, false, false, member.name.clone())
        }
        ImportDecl::StaticOnDemand { path, .. } => (
            format!("{}.*", path_name(path)),
            true,
            true,
            false,
            String::new(),
        ),
        ImportDecl::Module { name, .. } => {
            let path = path_name(name);
            let simple = path.rsplit('.').next().unwrap_or_default().to_owned();
            (path, false, true, true, simple)
        }
    };
    ImportInfo {
        path,
        simple_name,
        is_static,
        is_wildcard,
        is_module,
        span_start: span.start(),
        span_end: span.end(),
    }
}

fn type_param_names(params: &Option<TypeParameters>) -> Vec<String> {
    params
        .as_ref()
        .map(|params| {
            params
                .params
                .iter()
                .map(|param| param.name.name.clone())
                .collect()
        })
        .unwrap_or_default()
}

fn type_param_bounds(params: &Option<TypeParameters>) -> Vec<Vec<String>> {
    params
        .as_ref()
        .map(|params| {
            params
                .params
                .iter()
                .map(|param| {
                    let mut bounds = Vec::new();
                    if let Some(bound) = &param.bound {
                        bounds.push(path_display(&bound.first));
                        for additional in &bound.additional {
                            bounds.push(path_display(additional));
                        }
                    }
                    bounds
                })
                .collect()
        })
        .unwrap_or_default()
}

fn type_display(ty: &Type) -> String {
    match ty {
        Type::Primitive(primitive) => primitive.kind.as_str().to_owned(),
        Type::Void(_) => "void".to_owned(),
        Type::Reference(reference) => match reference {
            ReferenceType::TypeVar(ident) => ident.name.clone(),
            ReferenceType::Array(array) => {
                let dims = "[]".repeat(array.dims.len().max(1));
                format!("{}{dims}", type_display(&array.elem_type))
            }
            ReferenceType::ClassOrInterfaceType(class_type) => path_display(&class_type.path),
        },
    }
}

fn base_type_name(ty: &Type) -> String {
    match ty {
        Type::Primitive(primitive) => primitive.kind.as_str().to_owned(),
        Type::Void(_) => "void".to_owned(),
        Type::Reference(reference) => match reference {
            ReferenceType::TypeVar(ident) => ident.name.clone(),
            ReferenceType::Array(array) => base_type_name(&array.elem_type),
            ReferenceType::ClassOrInterfaceType(class_type) => {
                class_type.path.last_ident().name.clone()
            }
        },
    }
}

fn param_display(param: &FormalParameter) -> String {
    match param {
        FormalParameter::Normal { ty, name, .. } => match name {
            Some(name) => format!("{} {}", type_display(ty), name.name),
            None => type_display(ty),
        },
        FormalParameter::VarArgs { ty, name, .. } => match name {
            Some(name) => format!("{}... {}", type_display(ty), name.name),
            None => format!("{}...", type_display(ty)),
        },
    }
}

#[allow(dead_code)]
fn _keep_variable_declarator(_: &VariableDeclarator) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn substitutes_generic_type_arguments() {
        let text = r#"
class Box<T> {
    T value;
    T get() { return value; }
    void set(T next) { value = next; }
}
class StringBox extends Box<String> {}
class Pair<A, B> {
    A first;
    B second;
}
"#;
        let model = SemanticModel::parse(text).expect("valid source");
        let members = model.members_with_inherited_for("StringBox");
        assert!(
            members
                .iter()
                .any(|member| member.name == "get" && member.detail == "String get()"),
            "{members:?}"
        );
        assert!(
            members
                .iter()
                .any(|member| member.name == "set" && member.detail == "void set(String next)"),
            "{members:?}"
        );
        assert!(
            members
                .iter()
                .any(|member| member.name == "value" && member.detail == "String value"),
            "{members:?}"
        );
        let pair = model.members_with_inherited_for("Pair<String, Integer>");
        assert!(
            pair.iter()
                .any(|member| member.name == "first" && member.detail == "String first"),
            "{pair:?}"
        );
        assert!(
            pair.iter()
                .any(|member| member.name == "second" && member.detail == "Integer second"),
            "{pair:?}"
        );
        let (base, args) = split_type_display("Map<String, List<Integer>>");
        assert_eq!(base, "Map");
        assert_eq!(args, ["String", "List<Integer>"]);
        let substitutions = HashMap::from([("T".to_owned(), "User".to_owned())]);
        assert_eq!(substitute_type("List<T>", &substitutions), "List<User>");
    }

    #[test]
    fn builds_locals_types_and_members_for_fixture() {
        let text = include_str!("../fixtures/demo/src/main/java/demo/Main.java");
        let model = SemanticModel::parse(text).expect("valid fixture");
        assert_eq!(model.package, "demo");
        assert_eq!(model.imports, ["java.util.List"]);
        let main_type = model.find_type("Main").unwrap();
        assert_eq!(main_type.kind, SymbolKind::Class);
        assert!(
            main_type
                .members
                .iter()
                .any(|member| member.name == "greeting" && member.type_name == "String")
        );
        assert!(main_type.members.iter().any(|member| {
            member.name == "print"
                && member.kind == SymbolKind::Method
                && member.type_name == "void"
        }));
        let app_usage = text.rfind("app.print").unwrap();
        let local = model.resolve_local("app", app_usage).unwrap();
        assert_eq!(local.type_name, "Main");
        assert_eq!(local.detail, "Main app");
        let greeting_usage = text.rfind("greeting +").unwrap();
        let typ = model.variable_type("greeting", greeting_usage).unwrap();
        assert_eq!(typ, "String");
        let name_usage = text.rfind("name);").unwrap();
        let name_local = model.resolve_local("name", name_usage).unwrap();
        assert_eq!(name_local.type_name, "String");
    }

    #[test]
    fn handles_supertypes_scopes_and_lambdas() {
        let text = r#"
package demo;
interface Named { String name(); }
class Base { protected int value; }
class Child extends Base implements Named {
    public String name() { return "x"; }
    void work(int count) {
        int x = count;
        if (count > 0) {
            String x = "shadow";
            Runnable r = () -> {
                int inside = x.length();
            };
        }
        for (String item : java.util.List.of("a")) {
            System.out.println(item);
        }
        try {
            int y = 1;
        } catch (RuntimeException ex) {
            ex.printStackTrace();
        }
    }
}
"#;
        let model = SemanticModel::parse(text).expect("valid source");
        let child = model.find_type("Child").unwrap();
        assert_eq!(child.supertypes, ["Base", "Named"]);
        let members = model.members_with_inherited_for("Child");
        assert!(
            members.iter().any(|member| member.name == "value"),
            "{members:?}"
        );
        assert!(members.iter().any(|member| member.name == "name"));
        let x_outer = text.find("int x = count").unwrap();
        let x_inner_use = text.find("x.length()").unwrap();
        let outer = model
            .resolve_local("x", x_outer + "int x = ".len())
            .unwrap();
        let inner = model.resolve_local("x", x_inner_use).unwrap();
        assert_eq!(outer.type_name, "int");
        assert_eq!(inner.type_name, "String");
        assert_ne!(outer.name_start, inner.name_start);
        let item_use = text.find("println(item)").unwrap() + "println(".len();
        assert_eq!(
            model.resolve_local("item", item_use).unwrap().type_name,
            "String"
        );
        let ex_use = text.find("ex.printStackTrace").unwrap();
        assert_eq!(
            model.resolve_local("ex", ex_use).unwrap().type_name,
            "RuntimeException"
        );
        assert_eq!(
            model
                .resolve_local("inside", text.find("inside = x").unwrap() + 1)
                .unwrap()
                .type_name,
            "int"
        );
        assert_eq!(
            model
                .resolve_local("r", text.find("r = ").unwrap() + 1)
                .unwrap()
                .type_name,
            "Runnable"
        );
        assert_eq!(
            model
                .find_type("Child")
                .unwrap()
                .members
                .iter()
                .find(|m| m.name == "work")
                .unwrap()
                .detail,
            "void work(int count)"
        );
    }

    #[test]
    fn records_static_import_metadata() {
        let model =
            SemanticModel::parse("import static java.lang.Math.max;\nclass A {}\n").unwrap();
        assert_eq!(model.import_decls.len(), 1);
        assert_eq!(model.import_decls[0].path, "java.lang.Math.max");
        assert_eq!(model.import_decls[0].simple_name, "max");
        assert!(model.import_decls[0].is_static);
        assert!(!model.import_decls[0].is_wildcard);
    }

    #[test]
    fn rejects_broken_source() {
        assert!(SemanticModel::parse("class A { void f( }").is_none());
    }

    #[test]
    fn closed_parser_keeps_repaired_semantics() {
        let model =
            SemanticModel::parse_closed("class A { int ok() { return 1; } void half() { foo. } }")
                .expect("repaired closed model");
        let ty = model.find_type("A").expect("type A");
        assert!(ty.members.iter().any(|member| member.name == "ok"));
        assert!(ty.members.iter().any(|member| member.name == "half"));
    }

    #[test]
    fn reports_duplicate_locals_and_import_problems() {
        let text = r#"
import java.util.List;
import java.util.List;
import java.util.Set;
import java.awt.List;
class A {
    void first(int x) {
        int y = x;
        int y = 2;
        { int z = 1; }
        { int z = 2; }
    }
    void second() {
        int y = 1;
    }
}
"#;
        let model = SemanticModel::parse(text).expect("parses");
        let messages: Vec<&str> = model.issues.iter().map(|i| i.message.as_str()).collect();
        assert!(
            messages
                .iter()
                .any(|m| m == &"duplicate import 'java.util.List'"),
            "{messages:?}"
        );
        assert!(
            messages.iter().any(|m| {
                m == &"conflicting import for 'List': 'java.util.List' and 'java.awt.List'"
            }),
            "{messages:?}"
        );
        assert!(
            messages.contains(&"duplicate local variable 'y'"),
            "{messages:?}"
        );
        assert!(
            !messages.contains(&"duplicate local variable 'z'"),
            "sibling blocks may reuse names: {messages:?}"
        );
        let dups: Vec<_> = model
            .issues
            .iter()
            .filter(|i| i.message == "duplicate local variable 'y'")
            .collect();
        assert_eq!(dups.len(), 1);
        assert_eq!(&text[dups[0].start..dups[0].end], "y");
        let imports: Vec<&str> = model.import_decls.iter().map(|i| i.path.as_str()).collect();
        assert_eq!(imports.len(), 4);
        assert!(model.import_decls[0].simple_name == "List");
        assert!(!model.import_decls[0].is_wildcard);
        assert!(model.import_decls[0].span_end > model.import_decls[0].span_start);
    }

    #[test]
    fn nested_subclasses_enum_bodies_and_overloads_have_no_false_errors() {
        let cases = [
            (
                "nested subclass",
                "class CharMatcher implements Predicate<Character> {\n  static CharMatcher anyOf(int n) {\n    return new AnyOf();\n  }\n  static final class AnyOf extends CharMatcher {}\n}\n",
            ),
            (
                "enum bodies",
                "enum CaseFormat {\n  A { String f(String s) { return s; } },\n  B { String f(String s) { return s; } };\n  abstract String f(String s);\n}\n",
            ),
            (
                "overloads",
                "class Ascii {\n  static String lower(CharSequence chars) {\n    char[] newChars = new char[chars.length()];\n    for (int i = 0; i < newChars.length; i++) {\n      newChars[i] = lower(chars.charAt(i));\n    }\n    return String.valueOf(newChars);\n  }\n  static String lower(String s) { return s; }\n  static char lower(char c) { return c; }\n}\n",
            ),
            (
                "anonymous init",
                "class PetType { void setName(String n) {} }\nclass Tests {\n  Object make() {\n    return new PetType() {\n      { setName(\"Dog\"); }\n    };\n  }\n}\n",
            ),
            (
                "ascii overloads",
                "class Ascii {\n  static String toLowerCase(String s) { return s; }\n  static String toLowerCase(CharSequence chars) { return \"\"; }\n  static char toLowerCase(char c) { return c; }\n  static void run(CharSequence chars) {\n    char[] newChars = new char[chars.length()];\n    for (int i = 0; i < newChars.length; i++) {\n      newChars[i] = toLowerCase(chars.charAt(i));\n    }\n    String.valueOf(newChars);\n  }\n}\n",
            ),
            (
                "if chain",
                "class More {\n  static boolean isEmpty(Object value) {\n    if (value instanceof String) {\n      return true;\n    } else if (value instanceof Integer) {\n      return true;\n    } else if (value instanceof Long) {\n      return true;\n    }\n    return false;\n  }\n}\n",
            ),
        ];
        let _ = crate::builtins::builtins();
        for (name, text) in cases {
            let model = with_builtin_fallback(|| SemanticModel::parse(text).expect("parses"));
            let messages: Vec<&str> = model.issues.iter().map(|i| i.message.as_str()).collect();
            assert!(messages.is_empty(), "{name}: {messages:?}");
        }
    }

    #[test]
    fn resolves_scoped_nested_types_and_fluent_nested_returns() {
        let _ = crate::builtins::builtins();
        let scoped = r#"
class Bench {
    static class Old {
        static class Entry {
            Entry(int a, int b) {}
        }
        void use() {
            Entry e = new Entry(1, 2);
        }
    }
    static class Fresh {
        static class Entry {
            int next;
            Entry(int a, int b, Entry next) {}
        }
        private Entry head;
        void use() {
            head = new Entry(1, 2, head);
            Entry e = new Entry(3, 4, head);
            int n = e.next;
        }
    }
}
"#;
        let model = with_builtin_fallback(|| SemanticModel::parse(scoped).expect("parses"));
        let messages: Vec<&str> = model.issues.iter().map(|i| i.message.as_str()).collect();
        assert!(messages.is_empty(), "{messages:?}");

        let fluent = r#"
class Box<E> {
    static class Builder<E> {
        Builder<E> add(E value) { return this; }
        Box<E> build() { return null; }
    }
    void make() {
        Box<String> box = new Box.Builder<String>().add("x").build();
    }
}
"#;
        let model = with_builtin_fallback(|| SemanticModel::parse(fluent).expect("parses"));
        let messages: Vec<&str> = model.issues.iter().map(|i| i.message.as_str()).collect();
        assert!(messages.is_empty(), "{messages:?}");
    }
}
