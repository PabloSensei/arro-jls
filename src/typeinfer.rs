//! AST-driven type inference for open documents: expression types, overload
//! resolution, generic method inference, lambdas, method references, pattern
//! variables and flow scoping. Results are compact records consumed by hover,
//! completion, signature help, inlay hints and navigation.
#![allow(
    dead_code,
    clippy::type_complexity,
    clippy::too_many_arguments,
    clippy::collapsible_if,
    clippy::if_same_then_else,
    clippy::map_entry,
    clippy::bind_instead_of_map,
    clippy::redundant_closure
)]

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use java_lang::ast::{
    AssignTarget, Block, ClassBodyDecl, ClassDecl, CompilationUnit, ConditionalExpr,
    ConstructorDecl, EnumDecl, Expr, FieldDecl, ForInit, FormalParameter, InterfaceDecl,
    InterfaceMemberDecl, LambdaBody, LambdaExpr, LambdaParamName, LambdaParams, LocalVarDeclStmt,
    LocalVarType, MethodDecl, MethodReturnType, Modifier, NewClassExpr, Pattern, RecordBodyDecl,
    RecordComponent, RecordDecl, ReferenceType, Stmt, SwitchArm, SwitchCase, TryStmt, Type,
    TypeArgument, TypeDecl, TypeParameters, WildcardBound,
};

use crate::java::SymbolKind;
use crate::model::{ImportInfo, SemanticModel};
use crate::resilient::OffsetMap;
use crate::typeenv::{
    ClassInfo, MemberInfo, MemberOrigin, ParseContext, ParseOrigin, ResolvedMember, TypeParam,
    Universe, Visibility,
};
use crate::types::{self as ty, Prim, Subst, TypeId, TypeVarId};

mod diagnostics;
use diagnostics::{
    ElementModifiers, SwitchState, block_completes_normally, is_statement_expression,
};

#[derive(Clone, Debug, Default)]
pub struct Analysis {
    pub locals: Vec<AnalyzedLocal>,
    pub calls: Vec<CallRecord>,
    pub fields: Vec<FieldRecord>,
    pub method_refs: Vec<MethodRefRecord>,
    pub exprs: Vec<ExprTypeRecord>,
    pub diagnostics: Vec<crate::diagnostics::Diagnostic>,
    pub(crate) cache: Option<Box<AnalysisCache>>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct AnalysisCache {
    pub decl_hash: u64,
    pub decl_masks: Vec<(usize, usize)>,
    pub structured: bool,
    pub decl_diagnostics: Vec<crate::diagnostics::Diagnostic>,
    pub annotation_types: HashMap<String, Vec<(String, TypeId, bool)>>,
    pub annotation_targets: HashMap<String, HashSet<String>>,
    pub repeatable_annotations: HashSet<String>,
    pub enum_constants: HashMap<String, Vec<String>>,
    pub units: HashMap<String, Arc<CachedUnit>>,
    pub finish_diagnostics: Option<Vec<crate::diagnostics::Diagnostic>>,
    pub universe: Option<Arc<Universe>>,
    pub certain_types: HashMap<TypeId, bool>,
    pub inference_free: HashMap<TypeId, bool>,
    pub hierarchy_cache: HashMap<String, bool>,
    pub constrain_cache: HashMap<(TypeId, TypeId, bool), bool>,
}

#[derive(Clone, Debug)]
pub(crate) struct CachedUnit {
    pub hash: u64,
    pub span: (usize, usize),
    pub locals: Vec<AnalyzedLocal>,
    pub calls: Vec<CallRecord>,
    pub fields: Vec<FieldRecord>,
    pub method_refs: Vec<MethodRefRecord>,
    pub exprs: Vec<ExprTypeRecord>,
    pub walk_diagnostics: Vec<crate::diagnostics::Diagnostic>,
    pub flow_diagnostics: Vec<crate::diagnostics::Diagnostic>,
    pub lambda_captures: Vec<(java_lang::Span, String, (usize, usize))>,
    pub throw_records: Vec<(usize, usize, TypeId)>,
    pub lambda_targets: HashMap<(usize, usize), TypeId>,
    pub local_assign_counts: HashMap<(usize, usize), u32>,
    pub local_assign_paths: HashMap<(usize, usize), Vec<Vec<u32>>>,
    pub local_assign_sites: HashMap<(usize, usize), HashSet<(usize, usize)>>,
    pub added_classes: Vec<(String, Arc<crate::typeenv::ClassInfo>)>,
    pub counter_delta: usize,
}

#[derive(Clone, Debug)]
struct OffsetShift {
    identity_all: bool,
    segments: Vec<(usize, usize, usize, usize)>,
    old_len: usize,
    new_len: usize,
}

fn split_line_spans(text: &str) -> Vec<(usize, usize)> {
    let mut lines = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0usize;
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'\n' {
            lines.push((start, index + 1));
            start = index + 1;
        }
    }
    if start < text.len() {
        lines.push((start, text.len()));
    }
    lines
}

fn line_diff_segments(old: &str, new: &str) -> Vec<(usize, usize, usize, usize)> {
    if old == new {
        return vec![(0, old.len(), 0, new.len())];
    }
    let a = split_line_spans(old);
    let b = split_line_spans(new);
    let n = a.len() as isize;
    let m = b.len() as isize;
    if n == 0 || m == 0 {
        return Vec::new();
    }
    let max = (n + m) as usize;
    let offset = max as isize;
    let mut v = vec![0isize; 2 * max + 1];
    let mut trace: Vec<Vec<isize>> = Vec::new();
    let mut found_d = None;
    let limit = max.min(400);
    'outer: for d in 0..=limit {
        trace.push(v.clone());
        let d_isize = d as isize;
        let mut k = -d_isize;
        while k <= d_isize {
            let idx = (k + offset) as usize;
            let mut x = if k == -d_isize || (k != d_isize && v[idx - 1] < v[idx + 1]) {
                v[idx + 1]
            } else {
                v[idx - 1] + 1
            };
            let mut y = x - k;
            while x < n && y < m {
                let (as_, ae) = a[x as usize];
                let (bs, be) = b[y as usize];
                if old.as_bytes()[as_..ae] != new.as_bytes()[bs..be] {
                    break;
                }
                x += 1;
                y += 1;
            }
            v[idx] = x;
            if x >= n && y >= m {
                found_d = Some(d_isize);
                break 'outer;
            }
            k += 2;
        }
    }
    let Some(d_end) = found_d else {
        return Vec::new();
    };
    let mut x = n;
    let mut y = m;
    let mut matched: Vec<(usize, usize)> = Vec::new();
    let mut d = d_end;
    while d > 0 {
        let vprev = &trace[d as usize];
        let k = x - y;
        let prev_k = if k == -d
            || (k != d && vprev[(k - 1 + offset) as usize] < vprev[(k + 1 + offset) as usize])
        {
            k + 1
        } else {
            k - 1
        };
        let prev_x = vprev[(prev_k + offset) as usize];
        let prev_y = prev_x - prev_k;
        while x > prev_x && y > prev_y {
            x -= 1;
            y -= 1;
            matched.push((x as usize, y as usize));
        }
        x = prev_x;
        y = prev_y;
        d -= 1;
    }
    while x > 0 && y > 0 {
        let (as_, ae) = a[(x - 1) as usize];
        let (bs, be) = b[(y - 1) as usize];
        if old.as_bytes()[as_..ae] != new.as_bytes()[bs..be] {
            break;
        }
        x -= 1;
        y -= 1;
        matched.push((x as usize, y as usize));
    }
    matched.reverse();
    let mut segments = Vec::new();
    let mut index = 0usize;
    while index < matched.len() {
        let (old_line, new_line) = matched[index];
        let mut end = index + 1;
        while end < matched.len()
            && matched[end].0 == matched[end - 1].0 + 1
            && matched[end].1 == matched[end - 1].1 + 1
        {
            end += 1;
        }
        let old_start = a[old_line].0;
        let old_end = a[matched[end - 1].0].1;
        let new_start = b[new_line].0;
        let new_end = b[matched[end - 1].1].1;
        if old_end > old_start || new_end > new_start {
            segments.push((old_start, old_end, new_start, new_end));
        }
        index = end;
    }
    segments
}

impl OffsetShift {
    fn identity() -> Self {
        Self {
            identity_all: true,
            segments: Vec::new(),
            old_len: 0,
            new_len: 0,
        }
    }
    fn preserves_old_offsets(&self) -> bool {
        self.identity_all
            || self
                .segments
                .iter()
                .all(|(old_start, _old_end, new_start, _new_end)| old_start == new_start)
    }
    fn between(old: &str, new: &str) -> Self {
        if old == new {
            return Self {
                identity_all: false,
                segments: vec![(0, old.len(), 0, new.len())],
                old_len: old.len(),
                new_len: new.len(),
            };
        }
        Self {
            identity_all: false,
            segments: line_diff_segments(old, new),
            old_len: old.len(),
            new_len: new.len(),
        }
    }
    fn map_opt(&self, offset: usize) -> Option<usize> {
        if self.identity_all {
            return Some(offset);
        }
        let index = self
            .segments
            .partition_point(|(old_start, _old_end, _new_start, _new_end)| *old_start <= offset);
        if index == 0 {
            return None;
        }
        let (old_start, old_end, new_start, _new_end) = self.segments[index - 1];
        if offset <= old_end {
            Some(new_start + (offset - old_start))
        } else {
            None
        }
    }
}

impl CachedUnit {
    fn shifted(&self, shift: &OffsetShift) -> Option<CachedUnit> {
        let map = |v: usize| shift.map_opt(v);
        let m = |a: usize, b: usize| -> Option<(usize, usize)> {
            let sa = map(a)?;
            let sb = map(b)?;
            Some((sa, sb))
        };
        let span = m(self.span.0, self.span.1)?;
        let mut locals = Vec::with_capacity(self.locals.len());
        for l in &self.locals {
            let mut l = l.clone();
            l.name_start = map(l.name_start)?;
            l.name_end = map(l.name_end)?;
            l.scope_start = map(l.scope_start)?;
            l.scope_end = map(l.scope_end)?;
            locals.push(l);
        }
        let mut calls = Vec::with_capacity(self.calls.len());
        for c in &self.calls {
            let mut c = c.clone();
            c.name_start = map(c.name_start)?;
            c.name_end = map(c.name_end)?;
            c.paren_start = map(c.paren_start)?;
            c.paren_end = map(c.paren_end)?;
            if c.source_uri.is_empty() {
                if let Some((s, e)) = c.decl_name_span {
                    c.decl_name_span = Some((map(s)?, map(e)?));
                }
            }
            calls.push(c);
        }
        let mut fields = Vec::with_capacity(self.fields.len());
        for f in &self.fields {
            let mut f = f.clone();
            f.name_start = map(f.name_start)?;
            f.name_end = map(f.name_end)?;
            if f.source_uri.is_empty() {
                if let Some((s, e)) = f.decl_name_span {
                    f.decl_name_span = Some((map(s)?, map(e)?));
                }
            }
            fields.push(f);
        }
        let mut method_refs = Vec::with_capacity(self.method_refs.len());
        for r in &self.method_refs {
            let mut r = r.clone();
            r.start = map(r.start)?;
            r.end = map(r.end)?;
            method_refs.push(r);
        }
        let mut exprs = Vec::with_capacity(self.exprs.len());
        for e in &self.exprs {
            let mut e = e.clone();
            let (s, en) = m(e.start, e.end)?;
            e.start = s;
            e.end = en;
            exprs.push(e);
        }
        let shift_diags = |list: &[crate::diagnostics::Diagnostic]| -> Option<Vec<_>> {
            let mut out = Vec::with_capacity(list.len());
            for d in list {
                let mut d = d.clone();
                let (s, e) = m(d.start, d.end)?;
                d.start = s;
                d.end = e;
                out.push(d);
            }
            Some(out)
        };
        let walk_diagnostics = shift_diags(&self.walk_diagnostics)?;
        let flow_diagnostics = shift_diags(&self.flow_diagnostics)?;
        let mut lambda_captures = Vec::with_capacity(self.lambda_captures.len());
        for (span, name, binding) in &self.lambda_captures {
            let (s, e) = m(span.start(), span.end())?;
            let (bs, be) = m(binding.0, binding.1)?;
            lambda_captures.push((java_lang::Span::new(s, e), name.clone(), (bs, be)));
        }
        let mut throw_records = Vec::with_capacity(self.throw_records.len());
        for (s, e, ty_id) in &self.throw_records {
            let (ss, ee) = m(*s, *e)?;
            throw_records.push((ss, ee, *ty_id));
        }
        let mut lambda_targets = HashMap::with_capacity(self.lambda_targets.len());
        for ((s, e), v) in &self.lambda_targets {
            lambda_targets.insert(m(*s, *e)?, *v);
        }
        let mut local_assign_counts = HashMap::with_capacity(self.local_assign_counts.len());
        for ((s, e), v) in &self.local_assign_counts {
            local_assign_counts.insert(m(*s, *e)?, *v);
        }
        let mut local_assign_paths = HashMap::with_capacity(self.local_assign_paths.len());
        for ((s, e), v) in &self.local_assign_paths {
            local_assign_paths.insert(m(*s, *e)?, v.clone());
        }
        let mut local_assign_sites = HashMap::with_capacity(self.local_assign_sites.len());
        for ((s, e), v) in &self.local_assign_sites {
            let mut sites = HashSet::with_capacity(v.len());
            for (ss, se) in v {
                sites.insert(m(*ss, *se)?);
            }
            local_assign_sites.insert(m(*s, *e)?, sites);
        }
        Some(CachedUnit {
            hash: self.hash,
            span,
            locals,
            calls,
            fields,
            method_refs,
            exprs,
            walk_diagnostics,
            flow_diagnostics,
            lambda_captures,
            throw_records,
            lambda_targets,
            local_assign_counts,
            local_assign_paths,
            local_assign_sites,
            added_classes: self.added_classes.clone(),
            counter_delta: self.counter_delta,
        })
    }
}

fn span_pair(span: java_lang::Span) -> (usize, usize) {
    (span.start(), span.end())
}

fn method_unit_span(method: &MethodDecl) -> (usize, usize) {
    (method.name.span().start(), method.span().end())
}

fn constructor_unit_span(constructor: &ConstructorDecl) -> (usize, usize) {
    (
        constructor.name.span().start(),
        constructor.body.brace_span.1.end(),
    )
}

fn field_unit_span(field: &FieldDecl) -> (usize, usize) {
    (field.ty.span().start(), field.semi_span.end())
}

fn init_block_unit_span(block: &Block) -> (usize, usize) {
    (block.brace_span.0.start(), block.brace_span.1.end())
}

fn unit_hash(source: &str, span: (usize, usize)) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    let start = span.0.min(source.len());
    let end = span.1.min(source.len()).max(start);
    for byte in source.as_bytes()[start..end].iter() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn declaration_hash(
    _unit: &CompilationUnit,
    _map: Option<&OffsetMap>,
    source: &str,
) -> (u64, Vec<(usize, usize)>) {
    let tokens = crate::java::tokenize(source);
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut index = 0usize;
    let mut paren_depth = 0i32;
    let mut boundary = 0usize;
    while index < tokens.len() {
        let token = tokens[index];
        match token.kind {
            crate::java::TokKind::LParen => paren_depth += 1,
            crate::java::TokKind::RParen => paren_depth = (paren_depth - 1).max(0),
            crate::java::TokKind::Semicolon | crate::java::TokKind::RBrace => {
                paren_depth = 0;
                boundary = index + 1;
            }
            _ => {}
        }
        if token.kind == crate::java::TokKind::LBrace {
            let header = &tokens[boundary..index];
            let mut is_type_body = false;
            let mut has_equal_or_arrow = false;
            let mut has_rparen = false;
            let mut all_static = !header.is_empty();
            for token in header {
                let text = &source[token.start.min(source.len())..token.end.min(source.len())];
                if token.kind == crate::java::TokKind::RParen {
                    has_rparen = true;
                }
                if !matches!(text, "static") {
                    all_static = false;
                }
                if matches!(text, "class" | "interface" | "enum" | "record") {
                    is_type_body = true;
                }
                if matches!(text, "=" | "->") {
                    has_equal_or_arrow = true;
                }
            }
            let is_body_header = has_rparen || header.is_empty() || all_static;
            if !is_type_body && !has_equal_or_arrow && paren_depth == 0 && is_body_header {
                let mut brace_depth = 0i32;
                let mut close = None;
                for (j, inner) in tokens.iter().enumerate().skip(index) {
                    match inner.kind {
                        crate::java::TokKind::LBrace => brace_depth += 1,
                        crate::java::TokKind::RBrace => {
                            brace_depth -= 1;
                            if brace_depth == 0 {
                                close = Some(j);
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(close) = close {
                    spans.push((token.start, tokens[close].end));
                    boundary = close + 1;
                    paren_depth = 0;
                    index = close + 1;
                    continue;
                }
            }
            boundary = index + 1;
        }
        index += 1;
    }
    spans.sort_by_key(|s| s.0);
    let hash = hash_tokens_outside(source, &tokens, &spans);
    (hash, spans)
}

fn hash_tokens_outside(
    source: &str,
    tokens: &[crate::java::Token],
    spans: &[(usize, usize)],
) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    let mut span_index = 0usize;
    for token in tokens {
        while span_index < spans.len() && spans[span_index].1 <= token.start {
            span_index += 1;
        }
        if span_index < spans.len()
            && token.start >= spans[span_index].0
            && token.end <= spans[span_index].1
        {
            continue;
        }
        let start = token.start.min(source.len());
        let end = token.end.min(source.len()).max(start);
        for byte in source.as_bytes()[start..end].iter() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MethodRefKind {
    Constructor,
    Static,
    Bound,
    Unbound,
}

#[derive(Clone, Debug)]
pub struct MethodRefRecord {
    pub start: usize,
    pub end: usize,
    pub owner_key: String,
    pub receiver_key: String,
    pub name: String,
    pub erased_params: Vec<TypeId>,
    pub is_static: bool,
    pub is_constructor: bool,
    pub kind: MethodRefKind,
}

#[derive(Clone, Debug)]
pub struct AnalyzedLocal {
    pub name: String,
    pub ty: TypeId,
    pub display: String,
    pub detail: String,
    pub name_start: usize,
    pub name_end: usize,
    pub scope_start: usize,
    pub scope_end: usize,
    pub owner_type: String,
}

#[derive(Clone, Debug)]
pub struct CallRecord {
    pub name: String,
    pub name_start: usize,
    pub name_end: usize,
    pub paren_start: usize,
    pub paren_end: usize,
    pub is_constructor: bool,
    pub receiver_ty: TypeId,
    pub receiver_is_type: bool,
    pub arg_types: Vec<TypeId>,
    pub chosen: Option<ResolvedMember>,
    pub method_subst: Subst,
    pub param_types: Vec<TypeId>,
    pub return_ty: TypeId,
    pub signature: String,
    pub owner_key: String,
    pub owner_name: String,
    pub owner_package: String,
    pub origin: MemberOrigin,
    pub source_uri: String,
    pub decl_name_span: Option<(usize, usize)>,
    pub param_names: Vec<String>,
    pub is_varargs: bool,
    pub is_static: bool,
    pub signature_from_member_params: bool,
    /// Checked exception types the resolved call may throw, after generic
    /// substitution. Empty for unresolved calls and unchecked exceptions.
    pub checked_throws: Vec<TypeId>,
    /// Innermost enclosing lambda span when the call was recorded.
    pub enclosing_lambda: Option<(usize, usize)>,
}

impl CallRecord {
    /// Full signature for display (hover, definition, signature help). Source
    /// parameter names for external methods are looked up here, lazily, rather
    /// than for every recorded call during analysis.
    pub fn display_signature(&self) -> String {
        let Some(chosen) = &self.chosen else {
            return self.signature.clone();
        };
        if self.signature_from_member_params {
            member_signature_with_params(chosen, &chosen.member.params, self.return_ty)
        } else {
            member_signature(chosen, self.return_ty)
        }
    }
}

#[derive(Clone, Debug)]
pub struct FieldRecord {
    pub name: String,
    pub name_start: usize,
    pub name_end: usize,
    pub ty: TypeId,
    pub owner_key: String,
    pub owner_name: String,
    pub owner_package: String,
    pub origin: MemberOrigin,
    pub source_uri: String,
    pub decl_name_span: Option<(usize, usize)>,
    pub is_static: bool,
    pub is_private: bool,
    pub is_final: bool,
}

#[derive(Clone, Debug)]
pub struct ExprTypeRecord {
    pub start: usize,
    pub end: usize,
    pub ty: TypeId,
    pub is_type: bool,
    /// True when the expression is evaluated in a static context (static
    /// method/initializer, static field initializer, or constructor arguments
    /// before an explicit this/super call).
    pub static_context: bool,
}

#[derive(Clone, Debug)]
struct Binding {
    ty: TypeId,
    name_span: (usize, usize),
    scope_start: usize,
    scope_end: usize,
    owner: String,
    is_final: bool,
    is_initialized: bool,
}

struct ScopeFrame {
    vars: HashMap<String, Binding>,
    local_classes: Vec<(String, String)>,
    end: usize,
}

struct ClassFrame {
    key: String,
    name: String,
    self_ty: TypeId,
}

struct CtxInfo {
    power: u32,
}

struct Engine<'a> {
    model: &'a SemanticModel,
    source: &'a str,
    package: String,
    imports: std::sync::Arc<Vec<ImportInfo>>,
    map: Option<&'a OffsetMap>,
    universe: Universe,
    analysis: Analysis,
    scopes: Vec<ScopeFrame>,
    classes: Vec<ClassFrame>,
    type_var_frames: Vec<HashMap<String, TypeId>>,
    return_targets: Vec<(TypeId, bool, bool)>,
    switch_yields: Vec<Vec<TypeId>>,
    yield_targets: Vec<Option<TypeId>>,
    record: bool,
    keep_candidate_diagnostics: bool,
    lambda_block_failures: Vec<bool>,
    method_ref_candidates_seen: bool,
    method_ref_arity_seen: bool,
    counter: usize,
    budget: u32,
    in_static: bool,
    in_explicit_ctor_args: bool,
    branch_depth: u32,
    final_context_owner: Option<String>,
    lambda_stack: Vec<java_lang::Span>,
    lambda_param_counts: Vec<usize>,
    lambda_captures: Vec<(java_lang::Span, String, (usize, usize))>,
    local_assign_counts: HashMap<(usize, usize), u32>,
    local_assign_paths: HashMap<(usize, usize), Vec<Vec<u32>>>,
    local_assign_sites: HashMap<(usize, usize), HashSet<(usize, usize)>>,
    branch_path: Vec<u32>,
    branch_counter: u32,
    throw_records: Vec<(usize, usize, TypeId)>,
    annotation_types: HashMap<String, Vec<(String, TypeId, bool)>>,
    annotation_targets: HashMap<String, HashSet<String>>,
    repeatable_annotations: HashSet<String>,
    catch_names: Vec<String>,
    enum_constants: HashMap<String, Vec<String>>,
    lambda_targets: HashMap<(usize, usize), TypeId>,
    last_ref_choice: Option<(ResolvedMember, RefKind)>,
    active_infer_vars: Vec<TypeVarId>,
    saw_generic_call: bool,
    certain_types: HashMap<TypeId, bool>,
    inference_free: HashMap<TypeId, bool>,
    hierarchy_cache: HashMap<String, bool>,
    constrain_cache: HashMap<(TypeId, TypeId, bool), bool>,
    constrain_stack: Vec<(TypeId, TypeId, bool)>,
    lombok: bool,
    previous_cache: Option<&'a AnalysisCache>,
    shift: OffsetShift,
    new_cache: AnalysisCache,
    declaration_diagnostics: Vec<crate::diagnostics::Diagnostic>,
    flow_diagnostics: Vec<crate::diagnostics::Diagnostic>,
    flow_target: bool,
    unit_depth: usize,
    universe_modified: bool,
    fresh_units: usize,
    captured_classes: Vec<(String, Arc<crate::typeenv::ClassInfo>)>,
    trial_cache: HashMap<(usize, usize, TypeId), bool>,
    cert_assign_skip: u64,
    cert_method_skip: u64,
    cert_call_skip: u64,
    cert_old_cross: u64,
    _ctx: CtxInfo,
}

pub fn analyze(
    unit: &CompilationUnit,
    model: &SemanticModel,
    map: Option<&OffsetMap>,
    source: &str,
) -> Analysis {
    analyze_incremental(unit, model, map, source, None, false)
}

pub fn analyze_incremental<'a>(
    unit: &'a CompilationUnit,
    model: &'a SemanticModel,
    map: Option<&'a OffsetMap>,
    source: &'a str,
    previous: Option<(&'a Analysis, &'a str)>,
    structured: bool,
) -> Analysis {
    let (shift, raw_previous_cache) = match previous {
        Some((previous_analysis, old_source)) => (
            OffsetShift::between(old_source, source),
            previous_analysis.cache.as_deref(),
        ),
        None => (OffsetShift::identity(), None),
    };
    let tokens = crate::java::tokenize(source);
    let mut mapped_masks = None;
    if let Some(cache) = raw_previous_cache
        && cache.structured == structured
        && !cache.decl_masks.is_empty()
    {
        let mut masks = Vec::with_capacity(cache.decl_masks.len());
        let mut ok = true;
        for (start, end) in &cache.decl_masks {
            let Some(ms) = shift.map_opt(*start) else {
                ok = false;
                break;
            };
            let Some(me) = shift.map_opt(*end) else {
                ok = false;
                break;
            };
            masks.push((ms, me));
        }
        if ok {
            masks.sort_by_key(|s| s.0);
            let hash = hash_tokens_outside(source, &tokens, &masks);
            if hash == cache.decl_hash {
                mapped_masks = Some(masks);
            }
        }
    }
    let (decl_hash, decl_masks, previous_cache) = if let Some(masks) = mapped_masks {
        (
            raw_previous_cache.unwrap().decl_hash,
            masks,
            raw_previous_cache.filter(|cache| cache.structured == structured),
        )
    } else {
        let (hash, masks) = declaration_hash(unit, map, source);
        (
            hash,
            masks,
            raw_previous_cache
                .filter(|cache| cache.decl_hash == hash && cache.structured == structured),
        )
    };
    let mut engine = Engine {
        model,
        source,
        package: model.package.clone(),
        imports: std::sync::Arc::new(model.import_decls.clone()),
        map,
        universe: Universe::new(&model.package),
        analysis: Analysis::default(),
        scopes: Vec::new(),
        classes: Vec::new(),
        type_var_frames: Vec::new(),
        return_targets: Vec::new(),
        switch_yields: Vec::new(),
        yield_targets: Vec::new(),
        record: true,
        keep_candidate_diagnostics: false,
        lambda_block_failures: Vec::new(),
        method_ref_candidates_seen: false,
        method_ref_arity_seen: false,
        counter: 0,
        budget: 50_000,
        in_static: false,
        in_explicit_ctor_args: false,
        branch_depth: 0,
        final_context_owner: None,
        lambda_stack: Vec::new(),
        lambda_param_counts: Vec::new(),
        lambda_captures: Vec::new(),
        local_assign_counts: HashMap::new(),
        local_assign_paths: HashMap::new(),
        local_assign_sites: HashMap::new(),
        branch_path: Vec::new(),
        branch_counter: 0,
        throw_records: Vec::new(),
        annotation_types: HashMap::new(),
        annotation_targets: HashMap::new(),
        repeatable_annotations: HashSet::new(),
        catch_names: Vec::new(),
        enum_constants: HashMap::new(),
        lambda_targets: HashMap::new(),
        last_ref_choice: None,
        active_infer_vars: Vec::new(),
        saw_generic_call: false,
        certain_types: HashMap::new(),
        inference_free: HashMap::new(),
        hierarchy_cache: HashMap::new(),
        constrain_cache: HashMap::new(),
        constrain_stack: Vec::new(),
        lombok: model.has_lombok,
        previous_cache: None,
        shift: shift.clone(),
        new_cache: AnalysisCache {
            decl_hash,
            decl_masks,
            structured,
            ..AnalysisCache::default()
        },
        declaration_diagnostics: Vec::new(),
        flow_diagnostics: Vec::new(),
        flow_target: false,
        unit_depth: 0,
        universe_modified: false,
        fresh_units: 0,
        captured_classes: Vec::new(),
        trial_cache: HashMap::new(),
        cert_assign_skip: 0,
        cert_method_skip: 0,
        cert_call_skip: 0,
        cert_old_cross: 0,
        _ctx: CtxInfo { power: 0 },
    };
    let mut reuse_decl = None;
    if let Some(cache) = previous_cache
        && cache.universe.is_some()
    {
        let mut mapped = Vec::with_capacity(cache.decl_diagnostics.len());
        let mut shift_ok = true;
        for diagnostic in &cache.decl_diagnostics {
            let mut d = diagnostic.clone();
            let Some(start) = shift.clone().map_opt(d.start) else {
                shift_ok = false;
                break;
            };
            let Some(end) = shift.clone().map_opt(d.end) else {
                shift_ok = false;
                break;
            };
            d.start = start;
            d.end = end;
            mapped.push(d);
        }
        if shift_ok {
            reuse_decl = Some((cache, mapped));
        }
    }
    if let Some((cache, mapped)) = reuse_decl {
        engine.previous_cache = Some(cache);
        engine.annotation_types = cache.annotation_types.clone();
        engine.annotation_targets = cache.annotation_targets.clone();
        engine.repeatable_annotations = cache.repeatable_annotations.clone();
        engine.enum_constants = cache.enum_constants.clone();
        engine.certain_types = cache.certain_types.clone();
        engine.inference_free = cache.inference_free.clone();
        engine.hierarchy_cache = cache.hierarchy_cache.clone();
        engine.constrain_cache = cache.constrain_cache.clone();
        engine.new_cache.certain_types = engine.certain_types.clone();
        engine.new_cache.inference_free = engine.inference_free.clone();
        engine.new_cache.hierarchy_cache = engine.hierarchy_cache.clone();
        engine.new_cache.constrain_cache = engine.constrain_cache.clone();
        if let Some(universe) = cache.universe.as_ref() {
            engine.universe = (**universe).clone();
            engine.new_cache.universe = Some(Arc::clone(universe));
        }
        engine.declaration_diagnostics = mapped;
        engine.new_cache.decl_diagnostics = engine.declaration_diagnostics.clone();
        engine.new_cache.annotation_types = engine.annotation_types.clone();
        engine.new_cache.annotation_targets = engine.annotation_targets.clone();
        engine.new_cache.repeatable_annotations = engine.repeatable_annotations.clone();
        engine.new_cache.enum_constants = engine.enum_constants.clone();
        engine.new_cache.certain_types = engine.certain_types.clone();
        engine.new_cache.inference_free = engine.inference_free.clone();
        engine.new_cache.hierarchy_cache = engine.hierarchy_cache.clone();
        engine.new_cache.constrain_cache = engine.constrain_cache.clone();
    } else {
        engine.register_placeholders(unit);
        engine.fill_declarations(unit);
        let fill_diagnostics = std::mem::take(&mut engine.analysis.diagnostics);
        engine.check_declarations(unit);
        engine.new_cache.universe = Some(Arc::new(engine.universe.clone()));
        let mut decl_diagnostics = fill_diagnostics;
        decl_diagnostics.extend(std::mem::take(&mut engine.analysis.diagnostics));
        engine.declaration_diagnostics = decl_diagnostics;
        engine.new_cache.decl_diagnostics = engine.declaration_diagnostics.clone();
        engine.new_cache.annotation_types = engine.annotation_types.clone();
        engine.new_cache.annotation_targets = engine.annotation_targets.clone();
        engine.new_cache.repeatable_annotations = engine.repeatable_annotations.clone();
        engine.new_cache.enum_constants = engine.enum_constants.clone();
    }
    engine.walk_unit(unit);
    let walk_diag_end = engine.analysis.diagnostics.len();
    let reused_finish = if engine.fresh_units == 0 {
        engine
            .previous_cache
            .and_then(|cache| cache.finish_diagnostics.as_ref())
            .map(|old| {
                old.iter()
                    .filter_map(|diagnostic| {
                        let mut d = diagnostic.clone();
                        d.start = engine.shift.map_opt(d.start)?;
                        d.end = engine.shift.map_opt(d.end)?;
                        Some(d)
                    })
                    .collect::<Vec<_>>()
            })
    } else {
        None
    };
    if let Some(old) = reused_finish {
        engine.new_cache.finish_diagnostics = Some(old.clone());
        engine.analysis.diagnostics.extend(old);
    } else {
        engine.finish_diagnostics(unit);
        let finish = engine.analysis.diagnostics.split_off(walk_diag_end);
        engine.new_cache.finish_diagnostics = Some(finish.clone());
        engine.analysis.diagnostics.extend(finish);
    }
    let mut diagnostics = std::mem::take(&mut engine.declaration_diagnostics);
    diagnostics.extend(std::mem::take(&mut engine.flow_diagnostics));
    diagnostics.extend(engine.analysis.diagnostics);
    engine.analysis.diagnostics = diagnostics;
    engine.new_cache.certain_types = engine.certain_types.clone();
    engine.new_cache.inference_free = engine.inference_free.clone();
    engine.new_cache.hierarchy_cache = engine.hierarchy_cache.clone();
    engine.new_cache.constrain_cache = engine.constrain_cache.clone();
    engine.analysis.cache = Some(Box::new(std::mem::take(&mut engine.new_cache)));
    engine.analysis
}

impl Engine<'_> {
    fn mapped(&self, start: usize, end: usize) -> (usize, usize) {
        match self.map {
            Some(map) => map.map_span(start, end),
            None => (start, end),
        }
    }

    fn synthetic(&self, start: usize, end: usize) -> bool {
        self.map.is_some_and(|map| map.is_synthetic(start, end))
    }

    fn push_scope(&mut self, end: usize) {
        self.scopes.push(ScopeFrame {
            vars: HashMap::new(),
            local_classes: Vec::new(),
            end,
        });
    }

    fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    fn current_class(&self) -> Option<&ClassFrame> {
        self.classes.last()
    }

    fn current_self_ty(&self) -> TypeId {
        self.classes
            .last()
            .map(|frame| frame.self_ty)
            .unwrap_or_else(ty::unknown)
    }

    fn current_class_name(&self) -> String {
        self.classes
            .last()
            .map(|frame| frame.name.clone())
            .unwrap_or_default()
    }

    fn parse_ctx(&self) -> ParseContext {
        let mut enclosing: Vec<String> = self.classes.iter().rev().map(|f| f.key.clone()).collect();
        if enclosing.is_empty() {
            // keep empty
        }
        let mut locals = Vec::new();
        for scope in &self.scopes {
            for binding in &scope.local_classes {
                locals.push(binding.clone());
            }
        }
        if enclosing.len() > 8 {
            enclosing.truncate(8);
        }
        ParseContext {
            package: self.package.clone(),
            imports: self.imports.clone(),
            origin: ParseOrigin::Doc,
            enclosing,
            local_classes: locals,
        }
    }

    fn parse_ctx_without_current_class(&self) -> ParseContext {
        let mut enclosing: Vec<String> = self
            .classes
            .iter()
            .rev()
            .skip(1)
            .map(|f| f.key.clone())
            .collect();
        let mut locals = Vec::new();
        for scope in &self.scopes {
            for binding in &scope.local_classes {
                locals.push(binding.clone());
            }
        }
        if enclosing.len() > 8 {
            enclosing.truncate(8);
        }
        ParseContext {
            package: self.package.clone(),
            imports: self.imports.clone(),
            origin: ParseOrigin::Doc,
            enclosing,
            local_classes: locals,
        }
    }

    fn parse_ctx_with(&self, enclosing: &[String], locals: &[(String, String)]) -> ParseContext {
        ParseContext {
            package: self.package.clone(),
            imports: self.imports.clone(),
            origin: ParseOrigin::Doc,
            enclosing: enclosing.to_vec(),
            local_classes: locals.to_vec(),
        }
    }

    fn type_var(&self, name: &str) -> Option<TypeId> {
        for frame in self.type_var_frames.iter().rev() {
            if let Some(&ty) = frame.get(name) {
                return Some(ty);
            }
        }
        None
    }

    fn current_type_vars(&self) -> HashMap<String, TypeId> {
        let mut result = HashMap::new();
        for frame in &self.type_var_frames {
            for (name, ty) in frame {
                result.insert(name.clone(), *ty);
            }
        }
        result
    }

    // ---------------------------------------------------------------------
    // Declarations

    fn register_placeholders(&mut self, unit: &CompilationUnit) {
        match &unit.kind {
            java_lang::ast::CompilationUnitKind::Ordinary { type_decls, .. } => {
                for decl in type_decls {
                    self.placeholder_decl(decl, None);
                }
            }
            java_lang::ast::CompilationUnitKind::Compact(compact) => {
                for member in &compact.members {
                    self.placeholder_member(member, None);
                }
            }
            _ => {}
        }
    }

    fn placeholder_decl(&mut self, decl: &TypeDecl, enclosing: Option<&str>) -> String {
        let private_decl = match decl {
            TypeDecl::Class(c) => c
                .modifiers
                .iter()
                .any(|m| matches!(m, java_lang::ast::Modifier::Private(_))),
            TypeDecl::Interface(i) => i
                .modifiers
                .iter()
                .any(|m| matches!(m, java_lang::ast::Modifier::Private(_))),
            TypeDecl::Enum(e) => e
                .modifiers
                .iter()
                .any(|m| matches!(m, java_lang::ast::Modifier::Private(_))),
            TypeDecl::Record(r) => r
                .modifiers
                .iter()
                .any(|m| matches!(m, java_lang::ast::Modifier::Private(_))),
            TypeDecl::AnnotationType(a) => a
                .modifiers
                .iter()
                .any(|m| matches!(m, java_lang::ast::Modifier::Private(_))),
            TypeDecl::Empty(_) => false,
        };
        let (name, kind, _span, nested) = match decl {
            TypeDecl::Class(c) => (
                &c.name,
                SymbolKind::Class,
                c.span(),
                NestedDecls::Class(&c.body.declarations),
            ),
            TypeDecl::Interface(i) => (
                &i.name,
                SymbolKind::Interface,
                i.span(),
                NestedDecls::Interface(&i.body.members),
            ),
            TypeDecl::Enum(e) => (
                &e.name,
                SymbolKind::Enum,
                e.span(),
                NestedDecls::Class(&e.body.members),
            ),
            TypeDecl::Record(r) => (
                &r.name,
                SymbolKind::Record,
                r.span(),
                NestedDecls::Record(&r.body.members),
            ),
            TypeDecl::AnnotationType(a) => (
                &a.name,
                SymbolKind::Interface,
                a.span(),
                NestedDecls::Annotation(&a.body.members),
            ),
            TypeDecl::Empty(_) => return String::new(),
        };
        let key = self.class_key(&name.name, enclosing);
        if private_decl && let Some(outer) = enclosing {
            self.universe
                .doc_private_nested
                .insert((outer.to_owned(), name.name.clone()));
        }
        if !self.universe.doc_classes.contains_key(&key) {
            let (ns, ne) = self.mapped(name.span.start(), name.span.end());
            let info = ClassInfo {
                key: key.clone(),
                name: name.name.clone(),
                package: self.package.clone(),
                kind,
                type_params: Vec::new(),
                superclass: None,
                interfaces: Vec::new(),
                members: Vec::new(),
                nested: HashMap::new(),
                inner_nested: HashSet::new(),
                source_uri: String::new(),
                origin: MemberOrigin::Doc,
                name_span: Some((ns, ne)),
                is_final: false,
                is_abstract: false,
                is_sealed: false,
                is_non_sealed: false,
                permits: Vec::new(),
            };
            let simple = info.name.clone();
            self.universe
                .doc_classes
                .insert(key.clone(), std::sync::Arc::new(info));
            if let Some(outer) = enclosing
                && self.universe.doc_classes.contains_key(outer)
            {
                self.universe
                    .doc_nested
                    .insert((outer.to_owned(), simple.clone()), key.clone());
            } else if !self.universe.doc_top_level.contains_key(&simple) {
                self.universe.doc_top_level.insert(simple, key.clone());
            }
        }
        let parent = key.clone();
        match nested {
            NestedDecls::Class(decls) => {
                for member in decls {
                    self.placeholder_member(member, Some(&parent));
                }
            }
            NestedDecls::Interface(members) => {
                for member in members {
                    match member {
                        InterfaceMemberDecl::Class(c) => {
                            self.placeholder_decl(&TypeDecl::Class(c.clone()), Some(&parent));
                        }
                        InterfaceMemberDecl::Interface(i) => {
                            self.placeholder_decl(&TypeDecl::Interface(i.clone()), Some(&parent));
                        }
                        InterfaceMemberDecl::Enum(e) => {
                            self.placeholder_decl(&TypeDecl::Enum(e.clone()), Some(&parent));
                        }
                        InterfaceMemberDecl::Record(r) => {
                            self.placeholder_decl(&TypeDecl::Record(r.clone()), Some(&parent));
                        }
                        InterfaceMemberDecl::AnnotationInterface(a) => {
                            self.placeholder_decl(
                                &TypeDecl::AnnotationType(a.clone()),
                                Some(&parent),
                            );
                        }
                        _ => {}
                    }
                }
            }
            NestedDecls::Record(members) => {
                for member in members {
                    match member {
                        RecordBodyDecl::Class(c) => {
                            self.placeholder_decl(&TypeDecl::Class(c.clone()), Some(&parent));
                        }
                        RecordBodyDecl::Interface(i) => {
                            self.placeholder_decl(&TypeDecl::Interface(i.clone()), Some(&parent));
                        }
                        RecordBodyDecl::Enum(e) => {
                            self.placeholder_decl(&TypeDecl::Enum(e.clone()), Some(&parent));
                        }
                        RecordBodyDecl::Record(r) => {
                            self.placeholder_decl(&TypeDecl::Record(r.clone()), Some(&parent));
                        }
                        _ => {}
                    }
                }
            }
            NestedDecls::Annotation(members) => {
                for member in members {
                    match member {
                        java_lang::ast::AnnotationInterfaceMember::Class(c) => {
                            self.placeholder_decl(&TypeDecl::Class(c.clone()), Some(&parent));
                        }
                        java_lang::ast::AnnotationInterfaceMember::Interface(i) => {
                            self.placeholder_decl(&TypeDecl::Interface(i.clone()), Some(&parent));
                        }
                        java_lang::ast::AnnotationInterfaceMember::Enum(e) => {
                            self.placeholder_decl(&TypeDecl::Enum(e.clone()), Some(&parent));
                        }
                        java_lang::ast::AnnotationInterfaceMember::Record(r) => {
                            self.placeholder_decl(&TypeDecl::Record(r.clone()), Some(&parent));
                        }
                        java_lang::ast::AnnotationInterfaceMember::AnnotationInterface(a) => {
                            self.placeholder_decl(
                                &TypeDecl::AnnotationType(a.clone()),
                                Some(&parent),
                            );
                        }
                        _ => {}
                    }
                }
            }
        }
        key
    }

    fn placeholder_member(&mut self, member: &ClassBodyDecl, enclosing: Option<&str>) {
        match member {
            ClassBodyDecl::Class(c) => {
                self.placeholder_decl(&TypeDecl::Class(c.clone()), enclosing);
            }
            ClassBodyDecl::Interface(i) => {
                self.placeholder_decl(&TypeDecl::Interface(i.clone()), enclosing);
            }
            ClassBodyDecl::Enum(e) => {
                self.placeholder_decl(&TypeDecl::Enum(e.clone()), enclosing);
            }
            ClassBodyDecl::Record(r) => {
                self.placeholder_decl(&TypeDecl::Record(r.clone()), enclosing);
            }
            ClassBodyDecl::AnnotationType(a) => {
                self.placeholder_decl(&TypeDecl::AnnotationType(a.clone()), enclosing);
            }
            _ => {}
        }
    }

    fn class_key(&self, name: &str, enclosing: Option<&str>) -> String {
        if let Some(outer) = enclosing {
            format!("{outer}.{name}")
        } else if self.package.is_empty() {
            name.to_owned()
        } else {
            format!("{}.{}", self.package, name)
        }
    }

    fn fill_declarations(&mut self, unit: &CompilationUnit) {
        match &unit.kind {
            java_lang::ast::CompilationUnitKind::Ordinary { type_decls, .. } => {
                for decl in type_decls {
                    self.fill_decl(decl, None);
                }
            }
            java_lang::ast::CompilationUnitKind::Compact(compact) => {
                let key = self.class_key("<compact>", None);
                let mut compact_ctx = self.parse_ctx_with(&[], &[]);
                compact_ctx.enclosing.push(key.clone());
                let info = ClassInfo {
                    key: key.clone(),
                    name: "<compact>".to_owned(),
                    package: self.package.clone(),
                    kind: SymbolKind::Class,
                    type_params: Vec::new(),
                    superclass: Some(self.universe.resolve_class_type(
                        "Object",
                        Vec::new(),
                        &compact_ctx,
                    )),
                    interfaces: Vec::new(),
                    members: self.collect_members(
                        &compact.members,
                        &key,
                        ty::unknown(),
                        &HashMap::new(),
                        &compact_ctx,
                    ),
                    nested: HashMap::new(),
                    inner_nested: HashSet::new(),
                    source_uri: String::new(),
                    origin: MemberOrigin::Doc,
                    name_span: None,
                    is_final: false,
                    is_abstract: false,
                    is_sealed: false,
                    is_non_sealed: false,
                    permits: Vec::new(),
                };
                self.universe
                    .doc_classes
                    .insert(key, std::sync::Arc::new(info));
                for member in &compact.members {
                    self.fill_nested_member(member, "<compact>");
                }
            }
            _ => {}
        }
        if self.model.has_lombok {
            self.merge_lombok_model();
        }
    }

    fn fill_decl(&mut self, decl: &TypeDecl, enclosing: Option<&str>) -> String {
        let key = match decl {
            TypeDecl::Empty(_) => return String::new(),
            _ => {
                let name = match decl {
                    TypeDecl::Class(c) => &c.name.name,
                    TypeDecl::Interface(i) => &i.name.name,
                    TypeDecl::Enum(e) => &e.name.name,
                    TypeDecl::Record(r) => &r.name.name,
                    TypeDecl::AnnotationType(a) => &a.name.name,
                    TypeDecl::Empty(_) => unreachable!(),
                };
                self.class_key(name, enclosing)
            }
        };
        let mut enclosing_chain: Vec<String> = Vec::new();
        if let Some(outer) = enclosing {
            let mut current = outer.to_owned();
            loop {
                enclosing_chain.push(current.clone());
                let Some((parent, _)) = current.rsplit_once('.') else {
                    break;
                };
                if self.universe.doc_classes.contains_key(parent) {
                    current = parent.to_owned();
                } else {
                    break;
                }
            }
        }
        let ctx = self.parse_ctx_with(&enclosing_chain, &[]);
        let mut member_ctx = ctx.clone();
        member_ctx.enclosing.insert(0, key.clone());
        let mut base_vars: HashMap<String, TypeId> = HashMap::new();
        let nested_is_static = match decl {
            TypeDecl::Class(c) => Self::has_static(&c.modifiers),
            TypeDecl::Interface(_)
            | TypeDecl::Enum(_)
            | TypeDecl::Record(_)
            | TypeDecl::AnnotationType(_) => true,
            TypeDecl::Empty(_) => false,
        };
        if !nested_is_static && let Some(outer) = enclosing {
            let mut current = Some(outer.to_owned());
            while let Some(key) = current {
                if let Some(outer_info) = self.universe.doc_classes.get(&key) {
                    for param in &outer_info.type_params {
                        base_vars
                            .entry(param.name.clone())
                            .or_insert_with(|| ty::var_type(param.var));
                    }
                }
                current = key
                    .rsplit_once('.')
                    .map(|(parent, _)| parent.to_owned())
                    .filter(|parent| self.universe.doc_classes.contains_key(parent));
            }
        }
        let (name, kind, span, type_params_decl, name_span, nested_names) = match decl {
            TypeDecl::Class(c) => (
                c.name.name.clone(),
                SymbolKind::Class,
                c.span(),
                c.type_params.clone(),
                (c.name.span.start(), c.name.span.end()),
                self.class_nested_names(&c.body.declarations),
            ),
            TypeDecl::Interface(i) => (
                i.name.name.clone(),
                SymbolKind::Interface,
                i.span(),
                i.type_params.clone(),
                (i.name.span.start(), i.name.span.end()),
                self.interface_nested_names(&i.body.members),
            ),
            TypeDecl::Enum(e) => (
                e.name.name.clone(),
                SymbolKind::Enum,
                e.span(),
                None,
                (e.name.span.start(), e.name.span.end()),
                self.class_nested_names(&e.body.members),
            ),
            TypeDecl::Record(r) => (
                r.name.name.clone(),
                SymbolKind::Record,
                r.span(),
                r.type_params.clone(),
                (r.name.span.start(), r.name.span.end()),
                self.record_nested_names(&r.body.members),
            ),
            TypeDecl::AnnotationType(a) => (
                a.name.name.clone(),
                SymbolKind::Interface,
                a.span(),
                None,
                (a.name.span.start(), a.name.span.end()),
                self.annotation_nested_names(&a.body.members),
            ),
            TypeDecl::Empty(_) => unreachable!(),
        };
        let (type_params, vars) = self.parse_type_params(&type_params_decl, &ctx, &base_vars);
        let class_self = ty::class(
            &key,
            type_params.iter().map(|p| ty::var_type(p.var)).collect(),
        );
        let mut nested: HashMap<String, String> = HashMap::new();
        for nested_name in &nested_names {
            nested.insert(nested_name.clone(), self.class_key(nested_name, Some(&key)));
        }
        let inner_nested = self.inner_class_names(decl);
        let (ns, ne) = self.mapped(name_span.0, name_span.1);
        let mut superclass = None;
        let mut interfaces = Vec::new();
        let mut members = Vec::new();
        match decl {
            TypeDecl::Class(c) => {
                if let Some(extends) = &c.extends_clause {
                    superclass = Some(self.ast_type_ctx(&extends.supertype, &ctx, &vars));
                }
                if let Some(implements) = &c.implements_clause {
                    for supertype in &implements.supertypes {
                        interfaces.push(self.ast_type_ctx(supertype, &ctx, &vars));
                    }
                }
                if superclass.is_none() && key != "java.lang.Object" {
                    superclass = Some(self.universe.resolve_class_type("Object", Vec::new(), &ctx));
                }
                self.insert_doc_placeholder(
                    &key,
                    &name,
                    kind,
                    &type_params,
                    superclass,
                    &interfaces,
                    &nested,
                    &inner_nested,
                    (ns, ne),
                );
                members = self.collect_members(
                    &c.body.declarations,
                    &key,
                    class_self,
                    &vars,
                    &member_ctx,
                );
            }
            TypeDecl::Interface(i) => {
                if let Some(extends) = &i.extends_clause {
                    for supertype in &extends.supertypes {
                        interfaces.push(self.ast_type_ctx(supertype, &ctx, &vars));
                    }
                }
                self.insert_doc_placeholder(
                    &key,
                    &name,
                    kind,
                    &type_params,
                    superclass,
                    &interfaces,
                    &nested,
                    &inner_nested,
                    (ns, ne),
                );
                for member in &i.body.members {
                    match member {
                        InterfaceMemberDecl::Field(field) => {
                            members.extend(self.collect_field(
                                field,
                                &key,
                                &member_ctx,
                                &vars,
                                true,
                            ));
                        }
                        InterfaceMemberDecl::Method(method) => {
                            if let Some(info) = self.collect_method(
                                method,
                                &key,
                                class_self,
                                &member_ctx,
                                &vars,
                                true,
                            ) {
                                members.push(info);
                            }
                        }
                        _ => {}
                    }
                }
            }
            TypeDecl::Enum(e) => {
                let enum_base = self.universe.resolve_class_type("Enum", Vec::new(), &ctx);
                superclass = Some(
                    if ty::class_name(enum_base).is_some_and(|n| n.contains("Enum")) {
                        if let Some(class_ty) = ty::class_of(enum_base) {
                            if class_ty.name.ends_with("Enum") {
                                ty::class_with_enclosing(
                                    &class_ty.name,
                                    vec![class_self],
                                    class_ty.enclosing,
                                )
                            } else {
                                enum_base
                            }
                        } else {
                            enum_base
                        }
                    } else {
                        ty::class("java.lang.Enum", vec![class_self])
                    },
                );
                if let Some(implements) = &e.implements_clause {
                    for supertype in &implements.supertypes {
                        interfaces.push(self.ast_type_ctx(supertype, &ctx, &vars));
                    }
                }
                self.insert_doc_placeholder(
                    &key,
                    &name,
                    kind,
                    &type_params,
                    superclass,
                    &interfaces,
                    &nested,
                    &inner_nested,
                    (ns, ne),
                );
                for constant in &e.body.constants {
                    let (s, en) = self.mapped(constant.name.span.start(), constant.name.span.end());
                    members.push(MemberInfo {
                        name: constant.name.name.clone(),
                        kind: SymbolKind::Field,
                        is_static: true,
                        is_final: true,
                        visibility: Visibility::Public,
                        is_abstract: false,
                        is_default: false,
                        is_deprecated: false,
                        is_varargs: false,
                        type_params: Vec::new(),
                        params: Vec::new(),
                        param_names: Vec::new(),
                        return_type: class_self,
                        erased_sig: format!("{}()", constant.name.name),
                        name_span: Some((s, en)),
                        source_uri: String::new(),
                        origin: MemberOrigin::Doc,
                        owner_key: key.clone(),
                        throws: Vec::new(),
                    });
                }
                let array_self = ty::array(class_self);
                members.push(self.synthetic_method(
                    "values",
                    array_self,
                    Vec::new(),
                    Vec::new(),
                    true,
                    &key,
                ));
                members.push(self.synthetic_method(
                    "valueOf",
                    class_self,
                    vec![ty::string_type()],
                    vec!["name".to_owned()],
                    true,
                    &key,
                ));
                members.extend(self.collect_members(
                    &e.body.members,
                    &key,
                    class_self,
                    &vars,
                    &member_ctx,
                ));
            }
            TypeDecl::Record(r) => {
                let record_base = self.universe.resolve_class_type("Record", Vec::new(), &ctx);
                superclass = Some(record_base);
                if let Some(implements) = &r.implements_clause {
                    for supertype in &implements.supertypes {
                        interfaces.push(self.ast_type_ctx(supertype, &ctx, &vars));
                    }
                }
                self.insert_doc_placeholder(
                    &key,
                    &name,
                    kind,
                    &type_params,
                    superclass,
                    &interfaces,
                    &nested,
                    &inner_nested,
                    (ns, ne),
                );
                let mut component_params = Vec::new();
                let mut component_names = Vec::new();
                for component in &r.components.components {
                    let (component_ty, name, annotations) = match component {
                        RecordComponent::Normal { ty, name, .. } => {
                            (self.ast_type_ctx(ty, &member_ctx, &vars), name, false)
                        }
                        RecordComponent::VarArgs { ty, name, .. } => (
                            ty::array(self.ast_type_ctx(ty, &member_ctx, &vars)),
                            name,
                            true,
                        ),
                    };
                    let (s, en) = self.mapped(name.span.start(), name.span.end());
                    members.push(MemberInfo {
                        name: name.name.clone(),
                        kind: SymbolKind::Field,
                        is_static: false,
                        is_final: true,
                        visibility: Visibility::Private,
                        is_abstract: false,
                        is_default: false,
                        is_deprecated: false,
                        is_varargs: annotations,
                        type_params: Vec::new(),
                        params: Vec::new(),
                        param_names: Vec::new(),
                        return_type: component_ty,
                        erased_sig: format!("{}()", name.name),
                        name_span: Some((s, en)),
                        source_uri: String::new(),
                        origin: MemberOrigin::Doc,
                        owner_key: key.clone(),
                        throws: Vec::new(),
                    });
                    members.push(MemberInfo {
                        name: name.name.clone(),
                        kind: SymbolKind::Method,
                        is_static: false,
                        is_final: false,
                        visibility: Visibility::Public,
                        is_abstract: false,
                        is_default: false,
                        is_deprecated: false,
                        is_varargs: annotations,
                        type_params: Vec::new(),
                        params: Vec::new(),
                        param_names: Vec::new(),
                        return_type: component_ty,
                        erased_sig: format!("{}()", name.name),
                        name_span: Some((s, en)),
                        source_uri: String::new(),
                        origin: MemberOrigin::Doc,
                        owner_key: key.clone(),
                        throws: Vec::new(),
                    });
                    component_params.push(component_ty);
                    component_names.push(name.name.clone());
                }
                let component_type_list = component_params.clone();
                let mut has_constructor_match = false;
                for member in &r.body.members {
                    match member {
                        RecordBodyDecl::Constructor(c) => {
                            if c.params.len() == component_params.len()
                                && c.params.iter().zip(component_type_list.iter()).all(
                                    |(param, component)| {
                                        let param_ty = match param {
                                            FormalParameter::Normal { ty, .. } => {
                                                self.ast_type_ctx(ty, &member_ctx, &vars)
                                            }
                                            FormalParameter::VarArgs { ty, .. } => {
                                                ty::array(self.ast_type_ctx(ty, &member_ctx, &vars))
                                            }
                                        };
                                        self.universe.is_subtype(param_ty, *component)
                                            && self.universe.is_subtype(*component, param_ty)
                                    },
                                )
                            {
                                has_constructor_match = true;
                            }
                        }
                        RecordBodyDecl::CompactConstructor(_) => {
                            has_constructor_match = true;
                        }
                        _ => {}
                    }
                }
                let has_canonical = has_constructor_match;
                if !has_canonical {
                    members.push(self.synthetic_constructor(
                        &name,
                        &key,
                        class_self,
                        component_params,
                        component_names,
                    ));
                }
                if r.body
                    .members
                    .iter()
                    .any(|m| matches!(m, RecordBodyDecl::CompactConstructor(_)))
                    && let Some(placeholder) = self.universe.doc_classes.get(&key).cloned()
                {
                    let mut updated = (*placeholder).clone();
                    updated.members = members.clone();
                    self.universe
                        .doc_classes
                        .insert(key.clone(), std::sync::Arc::new(updated));
                }
                members.extend(self.collect_record_members(
                    &r.body.members,
                    &key,
                    class_self,
                    &member_ctx,
                    &vars,
                ));
            }
            TypeDecl::AnnotationType(a) => {
                superclass = None;
                interfaces.push(ty::class("java.lang.annotation.Annotation", Vec::new()));
                self.insert_doc_placeholder(
                    &key,
                    &name,
                    kind,
                    &type_params,
                    superclass,
                    &interfaces,
                    &nested,
                    &inner_nested,
                    (ns, ne),
                );
                for member in &a.body.members {
                    match member {
                        java_lang::ast::AnnotationInterfaceMember::Element(element) => {
                            let ret = self.ast_type_ctx(&element.ty, &member_ctx, &vars);
                            let (s, en) =
                                self.mapped(element.name.span.start(), element.name.span.end());
                            members.push(MemberInfo {
                                name: element.name.name.clone(),
                                kind: SymbolKind::Method,
                                is_static: false,
                                is_final: false,
                                visibility: Visibility::Public,
                                is_abstract: true,
                                is_default: false,
                                is_deprecated: false,
                                is_varargs: false,
                                type_params: Vec::new(),
                                params: Vec::new(),
                                param_names: Vec::new(),
                                return_type: ret,
                                erased_sig: format!("{}()", element.name.name),
                                name_span: Some((s, en)),
                                source_uri: String::new(),
                                origin: MemberOrigin::Doc,
                                owner_key: key.clone(),
                                throws: Vec::new(),
                            });
                        }
                        java_lang::ast::AnnotationInterfaceMember::Field(field) => {
                            members.extend(self.collect_field(
                                field,
                                &key,
                                &member_ctx,
                                &vars,
                                true,
                            ));
                        }
                        _ => {}
                    }
                }
            }
            TypeDecl::Empty(_) => {}
        }
        if kind == SymbolKind::Class && !members.iter().any(|member| member.is_constructor()) {
            members.push(self.synthetic_constructor(
                &name,
                &key,
                class_self,
                Vec::new(),
                Vec::new(),
            ));
        }
        let _ = span;
        let (is_final, is_abstract, is_sealed, is_non_sealed) = Self::type_decl_modifiers(decl);
        let info = ClassInfo {
            key: key.clone(),
            name: name.clone(),
            package: self.package.clone(),
            kind,
            type_params,
            superclass,
            interfaces,
            members,
            nested,
            inner_nested: inner_nested.clone(),
            source_uri: String::new(),
            origin: MemberOrigin::Doc,
            name_span: Some((ns, ne)),
            is_final,
            is_abstract,
            is_sealed,
            is_non_sealed,
            permits: Vec::new(),
        };
        let key_for_children = key.clone();
        self.universe
            .doc_classes
            .insert(key.clone(), std::sync::Arc::new(info));
        // Fill nested declarations recursively.
        match decl {
            TypeDecl::Class(c) => {
                for member in &c.body.declarations {
                    self.fill_nested_member(member, &key_for_children);
                }
            }
            TypeDecl::Interface(i) => {
                for member in &i.body.members {
                    if let InterfaceMemberDecl::Class(c) = member {
                        self.fill_decl(&TypeDecl::Class(c.clone()), Some(&key_for_children));
                    } else if let InterfaceMemberDecl::Interface(x) = member {
                        self.fill_decl(&TypeDecl::Interface(x.clone()), Some(&key_for_children));
                    } else if let InterfaceMemberDecl::Enum(x) = member {
                        self.fill_decl(&TypeDecl::Enum(x.clone()), Some(&key_for_children));
                    } else if let InterfaceMemberDecl::Record(x) = member {
                        self.fill_decl(&TypeDecl::Record(x.clone()), Some(&key_for_children));
                    } else if let InterfaceMemberDecl::AnnotationInterface(x) = member {
                        self.fill_decl(
                            &TypeDecl::AnnotationType(x.clone()),
                            Some(&key_for_children),
                        );
                    }
                }
            }
            TypeDecl::Enum(e) => {
                for member in &e.body.members {
                    self.fill_nested_member(member, &key_for_children);
                }
            }
            TypeDecl::Record(r) => {
                for member in &r.body.members {
                    match member {
                        RecordBodyDecl::Class(c) => {
                            self.fill_decl(&TypeDecl::Class(c.clone()), Some(&key_for_children));
                        }
                        RecordBodyDecl::Interface(x) => {
                            self.fill_decl(
                                &TypeDecl::Interface(x.clone()),
                                Some(&key_for_children),
                            );
                        }
                        RecordBodyDecl::Enum(x) => {
                            self.fill_decl(&TypeDecl::Enum(x.clone()), Some(&key_for_children));
                        }
                        RecordBodyDecl::Record(x) => {
                            self.fill_decl(&TypeDecl::Record(x.clone()), Some(&key_for_children));
                        }
                        _ => {}
                    }
                }
            }
            TypeDecl::AnnotationType(a) => {
                for member in &a.body.members {
                    match member {
                        java_lang::ast::AnnotationInterfaceMember::Class(c) => {
                            self.fill_decl(&TypeDecl::Class(c.clone()), Some(&key_for_children));
                        }
                        java_lang::ast::AnnotationInterfaceMember::Interface(x) => {
                            self.fill_decl(
                                &TypeDecl::Interface(x.clone()),
                                Some(&key_for_children),
                            );
                        }
                        java_lang::ast::AnnotationInterfaceMember::Enum(x) => {
                            self.fill_decl(&TypeDecl::Enum(x.clone()), Some(&key_for_children));
                        }
                        java_lang::ast::AnnotationInterfaceMember::Record(x) => {
                            self.fill_decl(&TypeDecl::Record(x.clone()), Some(&key_for_children));
                        }
                        java_lang::ast::AnnotationInterfaceMember::AnnotationInterface(x) => {
                            self.fill_decl(
                                &TypeDecl::AnnotationType(x.clone()),
                                Some(&key_for_children),
                            );
                        }
                        _ => {}
                    }
                }
            }
            TypeDecl::Empty(_) => {}
        }
        key
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_doc_placeholder(
        &mut self,
        key: &str,
        name: &str,
        kind: SymbolKind,
        type_params: &[TypeParam],
        superclass: Option<TypeId>,
        interfaces: &[TypeId],
        nested: &HashMap<String, String>,
        inner_nested: &HashSet<String>,
        name_span: (usize, usize),
    ) {
        let info = ClassInfo {
            key: key.to_owned(),
            name: name.to_owned(),
            package: self.package.clone(),
            kind,
            type_params: type_params.to_vec(),
            superclass,
            interfaces: interfaces.to_vec(),
            members: Vec::new(),
            nested: nested.clone(),
            inner_nested: inner_nested.clone(),
            source_uri: String::new(),
            origin: MemberOrigin::Doc,
            name_span: Some(name_span),
            is_final: false,
            is_abstract: false,
            is_sealed: false,
            is_non_sealed: false,
            permits: Vec::new(),
        };
        self.universe
            .doc_classes
            .insert(key.to_owned(), std::sync::Arc::new(info));
    }

    fn fill_nested_member(&mut self, member: &ClassBodyDecl, owner_key: &str) {
        match member {
            ClassBodyDecl::Class(c) => {
                self.fill_decl(&TypeDecl::Class(c.clone()), Some(owner_key));
            }
            ClassBodyDecl::Interface(i) => {
                self.fill_decl(&TypeDecl::Interface(i.clone()), Some(owner_key));
            }
            ClassBodyDecl::Enum(e) => {
                self.fill_decl(&TypeDecl::Enum(e.clone()), Some(owner_key));
            }
            ClassBodyDecl::Record(r) => {
                self.fill_decl(&TypeDecl::Record(r.clone()), Some(owner_key));
            }
            ClassBodyDecl::AnnotationType(a) => {
                self.fill_decl(&TypeDecl::AnnotationType(a.clone()), Some(owner_key));
            }
            _ => {}
        }
    }

    fn inner_class_names(&self, decl: &TypeDecl) -> HashSet<String> {
        let mut names = HashSet::new();
        if let TypeDecl::Class(class) = decl {
            for member in &class.body.declarations {
                if let ClassBodyDecl::Class(inner) = member
                    && !Self::has_static(&inner.modifiers)
                {
                    names.insert(inner.name.name.clone());
                }
            }
        }
        names
    }

    fn class_nested_names(&self, decls: &[ClassBodyDecl]) -> Vec<String> {
        let mut names = Vec::new();
        for decl in decls {
            let name = match decl {
                ClassBodyDecl::Class(c) => Some(&c.name.name),
                ClassBodyDecl::Interface(i) => Some(&i.name.name),
                ClassBodyDecl::Enum(e) => Some(&e.name.name),
                ClassBodyDecl::Record(r) => Some(&r.name.name),
                ClassBodyDecl::AnnotationType(a) => Some(&a.name.name),
                _ => None,
            };
            if let Some(name) = name {
                names.push(name.clone());
            }
        }
        names
    }

    fn interface_nested_names(&self, members: &[InterfaceMemberDecl]) -> Vec<String> {
        let mut names = Vec::new();
        for member in members {
            let name = match member {
                InterfaceMemberDecl::Class(c) => Some(&c.name.name),
                InterfaceMemberDecl::Interface(i) => Some(&i.name.name),
                InterfaceMemberDecl::Enum(e) => Some(&e.name.name),
                InterfaceMemberDecl::Record(r) => Some(&r.name.name),
                InterfaceMemberDecl::AnnotationInterface(a) => Some(&a.name.name),
                _ => None,
            };
            if let Some(name) = name {
                names.push(name.clone());
            }
        }
        names
    }

    fn record_nested_names(&self, members: &[RecordBodyDecl]) -> Vec<String> {
        let mut names = Vec::new();
        for member in members {
            let name = match member {
                RecordBodyDecl::Class(c) => Some(&c.name.name),
                RecordBodyDecl::Interface(i) => Some(&i.name.name),
                RecordBodyDecl::Enum(e) => Some(&e.name.name),
                RecordBodyDecl::Record(r) => Some(&r.name.name),
                _ => None,
            };
            if let Some(name) = name {
                names.push(name.clone());
            }
        }
        names
    }

    fn annotation_nested_names(
        &self,
        members: &[java_lang::ast::AnnotationInterfaceMember],
    ) -> Vec<String> {
        let mut names = Vec::new();
        for member in members {
            let name = match member {
                java_lang::ast::AnnotationInterfaceMember::Class(c) => Some(&c.name.name),
                java_lang::ast::AnnotationInterfaceMember::Interface(i) => Some(&i.name.name),
                java_lang::ast::AnnotationInterfaceMember::Enum(e) => Some(&e.name.name),
                java_lang::ast::AnnotationInterfaceMember::Record(r) => Some(&r.name.name),
                java_lang::ast::AnnotationInterfaceMember::AnnotationInterface(a) => {
                    Some(&a.name.name)
                }
                _ => None,
            };
            if let Some(name) = name {
                names.push(name.clone());
            }
        }
        names
    }

    fn parse_type_params(
        &mut self,
        params: &Option<TypeParameters>,
        ctx: &ParseContext,
        outer: &HashMap<String, TypeId>,
    ) -> (Vec<TypeParam>, HashMap<String, TypeId>) {
        let mut scope = outer.clone();
        let mut result = Vec::new();
        let Some(params) = params else {
            return (result, scope);
        };
        for param in &params.params {
            let var = ty::alloc_var(&param.name.name);
            let var_ty = ty::var_type(var);
            scope.insert(param.name.name.clone(), var_ty);
            result.push(TypeParam {
                var,
                name: param.name.name.clone(),
                bounds: Vec::new(),
            });
        }
        for (index, param) in params.params.iter().enumerate() {
            let mut bounds = Vec::new();
            if let Some(bound) = &param.bound {
                bounds.push(self.path_to_type(&bound.first, ctx, &scope));
                for additional in &bound.additional {
                    bounds.push(self.path_to_type(additional, ctx, &scope));
                }
            }
            ty::set_var_bounds(result[index].var, bounds.clone());
            result[index].bounds = bounds;
        }
        (result, scope)
    }

    fn path_to_type(
        &mut self,
        path: &java_lang::ast::Path,
        ctx: &ParseContext,
        vars: &HashMap<String, TypeId>,
    ) -> TypeId {
        let full = path
            .segments
            .iter()
            .map(|segment| segment.ident.name.as_str())
            .collect::<Vec<_>>()
            .join(".");
        if !full.contains('.') && path.segments.iter().all(|s| s.args.is_none()) {
            if let Some(&var) = vars.get(&full) {
                return var;
            }
        }
        let mut final_args = Vec::new();
        let mut enclosing = None;
        for (index, segment) in path.segments.iter().enumerate() {
            let args: Vec<TypeId> = segment
                .args
                .as_ref()
                .map(|args| {
                    args.args
                        .iter()
                        .map(|arg| self.ast_type_arg(arg, ctx, vars))
                        .collect()
                })
                .unwrap_or_default();
            if index + 1 == path.segments.len() {
                final_args = args;
            } else if !args.is_empty() {
                let prefix = path.segments[..=index]
                    .iter()
                    .map(|s| s.ident.name.as_str())
                    .collect::<Vec<_>>()
                    .join(".");
                let key = self.universe.resolve_class_key(&prefix, ctx);
                enclosing = Some(ty::class(&key, args));
            }
        }
        if path.segments.len() > 1
            && let Some(first) = path.segments.first()
            && first.args.is_none()
            && path
                .segments
                .iter()
                .take(path.segments.len() - 1)
                .all(|s| s.args.is_none())
        {
            // Resolve the full dotted type name directly.
        }
        let key = if path.segments.iter().all(|s| s.args.is_none()) {
            if !full.contains('.') {
                if let Some(&var) = vars.get(&full) {
                    return var;
                }
            }
            self.universe.resolve_class_key(&full, ctx)
        } else {
            self.universe.resolve_class_key(&full, ctx)
        };
        if enclosing.is_none()
            && let Some((outer_key, simple)) = key.rsplit_once('.')
            && ctx.enclosing.iter().any(|enclosing| enclosing == outer_key)
        {
            let outer_info = self
                .universe
                .doc_classes
                .get(outer_key)
                .cloned()
                .or_else(|| self.universe.class_info(outer_key));
            if let Some(outer_info) = outer_info
                && outer_info.inner_nested.contains(simple)
            {
                let outer_args: Vec<TypeId> = outer_info
                    .type_params
                    .iter()
                    .map(|param| {
                        vars.get(&param.name)
                            .copied()
                            .unwrap_or_else(|| ty::erase(ty::var_type(param.var)))
                    })
                    .collect();
                enclosing = Some(ty::class(&outer_info.key, outer_args));
            }
        }
        ty::class_with_enclosing(&key, final_args, enclosing)
    }

    fn ast_type_arg(
        &mut self,
        arg: &TypeArgument,
        ctx: &ParseContext,
        vars: &HashMap<String, TypeId>,
    ) -> TypeId {
        match arg {
            TypeArgument::Type(inner) => self.ast_type_ctx(inner, ctx, vars),
            TypeArgument::Wildcard(wildcard) => match &wildcard.bound {
                None => ty::wildcard(ty::WildKind::Unbounded, None),
                Some(WildcardBound::Extends(bound)) => {
                    let inner = self.ast_type_ctx(bound, ctx, vars);
                    ty::wildcard(ty::WildKind::Extends, Some(inner))
                }
                Some(WildcardBound::Super(bound)) => {
                    let inner = self.ast_type_ctx(bound, ctx, vars);
                    ty::wildcard(ty::WildKind::Super, Some(inner))
                }
            },
        }
    }

    fn ast_type(&mut self, ast: &Type) -> TypeId {
        let ctx = self.parse_ctx();
        let vars = self.current_type_vars();
        self.ast_type_ctx(ast, &ctx, &vars)
    }

    fn ast_type_ctx(
        &mut self,
        ast: &Type,
        ctx: &ParseContext,
        vars: &HashMap<String, TypeId>,
    ) -> TypeId {
        match ast {
            Type::Primitive(primitive) => match primitive.kind {
                java_lang::ast::PrimitiveTypeKind::Boolean => ty::prim(Prim::Boolean),
                java_lang::ast::PrimitiveTypeKind::Byte => ty::prim(Prim::Byte),
                java_lang::ast::PrimitiveTypeKind::Short => ty::prim(Prim::Short),
                java_lang::ast::PrimitiveTypeKind::Char => ty::prim(Prim::Char),
                java_lang::ast::PrimitiveTypeKind::Int => ty::prim(Prim::Int),
                java_lang::ast::PrimitiveTypeKind::Long => ty::prim(Prim::Long),
                java_lang::ast::PrimitiveTypeKind::Float => ty::prim(Prim::Float),
                java_lang::ast::PrimitiveTypeKind::Double => ty::prim(Prim::Double),
            },
            Type::Void(_) => ty::void_type(),
            Type::Reference(reference) => match reference {
                ReferenceType::TypeVar(ident) => {
                    vars.get(&ident.name).copied().unwrap_or_else(ty::unknown)
                }
                ReferenceType::Array(array) => {
                    let element = self.ast_type_ctx(&array.elem_type, ctx, vars);
                    let dims = array.dims.len().max(1);
                    let mut result = element;
                    for _ in 0..dims {
                        result = ty::array(result);
                    }
                    result
                }
                ReferenceType::ClassOrInterfaceType(class_type) => {
                    if class_type.path.segments.len() == 1
                        && class_type.path.segments[0].args.is_none()
                    {
                        let name = &class_type.path.segments[0].ident.name;
                        if name == "var" {
                            return ty::unknown();
                        }
                        if let Some(&var) = vars.get(name) {
                            return var;
                        }
                    }
                    self.path_to_type(&class_type.path, ctx, vars)
                }
            },
        }
    }

    fn member_visibility(modifiers: &[Modifier]) -> Visibility {
        for modifier in modifiers {
            match modifier {
                Modifier::Private(_) => return Visibility::Private,
                Modifier::Protected(_) => return Visibility::Protected,
                Modifier::Public(_) => return Visibility::Public,
                _ => {}
            }
        }
        Visibility::Package
    }

    fn has_static(modifiers: &[Modifier]) -> bool {
        modifiers.iter().any(|m| matches!(m, Modifier::Static(_)))
    }

    fn has_final(modifiers: &[Modifier]) -> bool {
        modifiers.iter().any(|m| matches!(m, Modifier::Final(_)))
    }

    fn has_deprecated(modifiers: &[Modifier]) -> bool {
        modifiers.iter().any(|modifier| match modifier {
            Modifier::Annotation(annotation) => annotation
                .path()
                .segments
                .last()
                .is_some_and(|segment| segment.ident.name == "Deprecated"),
            _ => false,
        })
    }

    fn has_abstract(modifiers: &[Modifier]) -> bool {
        modifiers.iter().any(|m| matches!(m, Modifier::Abstract(_)))
    }

    fn has_default(modifiers: &[Modifier]) -> bool {
        modifiers.iter().any(|m| matches!(m, Modifier::Default(_)))
    }

    fn collect_members(
        &mut self,
        decls: &[ClassBodyDecl],
        owner_key: &str,
        class_self: TypeId,
        vars: &HashMap<String, TypeId>,
        ctx: &ParseContext,
    ) -> Vec<MemberInfo> {
        let mut members = Vec::new();
        for decl in decls {
            match decl {
                ClassBodyDecl::Field(field) => {
                    members.extend(self.collect_field(field, owner_key, ctx, vars, false));
                }
                ClassBodyDecl::Method(method) => {
                    if let Some(info) =
                        self.collect_method(method, owner_key, class_self, ctx, vars, false)
                    {
                        members.push(info);
                    }
                }
                ClassBodyDecl::Constructor(constructor) => {
                    members.push(self.collect_constructor(
                        constructor,
                        owner_key,
                        class_self,
                        ctx,
                        vars,
                        true,
                    ));
                }
                _ => {}
            }
        }
        members
    }

    fn collect_record_members(
        &mut self,
        members: &[RecordBodyDecl],
        owner_key: &str,
        class_self: TypeId,
        ctx: &ParseContext,
        vars: &HashMap<String, TypeId>,
    ) -> Vec<MemberInfo> {
        let mut result = Vec::new();
        for member in members {
            match member {
                RecordBodyDecl::Field(field) => {
                    result.extend(self.collect_field(field, owner_key, ctx, vars, false));
                }
                RecordBodyDecl::Method(method) => {
                    if let Some(info) =
                        self.collect_method(method, owner_key, class_self, ctx, vars, false)
                    {
                        result.push(info);
                    }
                }
                RecordBodyDecl::Constructor(constructor) => {
                    result.push(self.collect_constructor(
                        constructor,
                        owner_key,
                        class_self,
                        ctx,
                        vars,
                        false,
                    ));
                }
                RecordBodyDecl::CompactConstructor(constructor) => {
                    let info = self.collect_compact_constructor(
                        constructor,
                        owner_key,
                        class_self,
                        ctx,
                        vars,
                    );
                    result.push(info);
                }
                _ => {}
            }
        }
        result
    }

    fn collect_field(
        &mut self,
        field: &FieldDecl,
        owner_key: &str,
        ctx: &ParseContext,
        vars: &HashMap<String, TypeId>,
        interface_field: bool,
    ) -> Vec<MemberInfo> {
        let base = self.ast_type_ctx(&field.ty, ctx, vars);
        let mut result = Vec::new();
        for declarator in &field.declarators {
            let Some(name) = &declarator.name else {
                continue;
            };
            let mut field_ty = base;
            for _ in 0..declarator.dims.len() {
                field_ty = ty::array(field_ty);
            }
            let (s, en) = self.mapped(name.span.start(), name.span.end());
            result.push(MemberInfo {
                name: name.name.clone(),
                kind: SymbolKind::Field,
                is_static: interface_field || Self::has_static(&field.modifiers),
                is_final: interface_field || Self::has_final(&field.modifiers),
                visibility: if interface_field {
                    Visibility::Public
                } else {
                    Self::member_visibility(&field.modifiers)
                },
                is_abstract: false,
                is_default: false,
                is_deprecated: false,
                is_varargs: false,
                type_params: Vec::new(),
                params: Vec::new(),
                param_names: Vec::new(),
                return_type: field_ty,
                erased_sig: format!("{}()", name.name),
                name_span: Some((s, en)),
                source_uri: String::new(),
                origin: MemberOrigin::Doc,
                owner_key: owner_key.to_owned(),
                throws: Vec::new(),
            });
        }
        result
    }

    fn collect_method(
        &mut self,
        method: &MethodDecl,
        owner_key: &str,
        class_self_ty: TypeId,
        ctx: &ParseContext,
        class_vars: &HashMap<String, TypeId>,
        interface_method: bool,
    ) -> Option<MemberInfo> {
        let (method_params, vars) = self.parse_type_params(&method.type_params, ctx, class_vars);
        let return_type = match &method.return_type {
            MethodReturnType::Void(_) => ty::void_type(),
            MethodReturnType::Type(ast) => self.ast_type_ctx(ast, ctx, &vars),
        };
        let is_static = Self::has_static(&method.modifiers);
        let mut params = Vec::new();
        let mut param_names = Vec::new();
        let mut is_varargs = false;
        for param in &method.params {
            let (param_ty, name, varargs) = self.ast_param_type(param, ctx, &vars);
            if varargs {
                is_varargs = true;
            }
            params.push(param_ty);
            param_names.push(name.unwrap_or_else(|| format!("arg{}", params.len() - 1)));
        }
        let is_private = Self::member_visibility(&method.modifiers) == Visibility::Private;
        let method_visibility = if interface_method && !is_private {
            Visibility::Public
        } else {
            Self::member_visibility(&method.modifiers)
        };
        let is_default = Self::has_default(&method.modifiers)
            || (interface_method && method.body.is_some() && !is_static && !is_private);
        let is_abstract = Self::has_abstract(&method.modifiers)
            || (interface_method
                && method.body.is_none()
                && !is_default
                && !is_static
                && !is_private);
        let (s, en) = self.mapped(method.name.span.start(), method.name.span.end());
        let erased_sig = ty::erased_signature(&method.name.name, &params);
        let _ = class_self_ty;
        Some(MemberInfo {
            name: method.name.name.clone(),
            kind: SymbolKind::Method,
            is_static,
            is_final: Self::has_final(&method.modifiers),
            visibility: method_visibility,
            is_abstract,
            is_default,
            is_deprecated: Self::has_deprecated(&method.modifiers),
            is_varargs,
            type_params: method_params,
            params,
            param_names,
            return_type,
            erased_sig,
            name_span: Some((s, en)),
            source_uri: String::new(),
            origin: MemberOrigin::Doc,
            owner_key: owner_key.to_owned(),
            throws: method
                .throws_clause
                .as_ref()
                .map(|clause| {
                    clause
                        .types
                        .iter()
                        .map(|ty_ast| self.ast_type_ctx(ty_ast, ctx, &vars))
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    fn collect_constructor(
        &mut self,
        constructor: &ConstructorDecl,
        owner_key: &str,
        class_self: TypeId,
        ctx: &ParseContext,
        class_vars: &HashMap<String, TypeId>,
        use_owner_name: bool,
    ) -> MemberInfo {
        let (method_params, vars) =
            self.parse_type_params(&constructor.type_params, ctx, class_vars);
        let mut params = Vec::new();
        let mut param_names = Vec::new();
        let mut is_varargs = false;
        for param in &constructor.params {
            let (param_ty, name, varargs) = self.ast_param_type(param, ctx, &vars);
            if varargs {
                is_varargs = true;
            }
            params.push(param_ty);
            param_names.push(name.unwrap_or_else(|| format!("arg{}", params.len() - 1)));
        }
        let (s, en) = self.mapped(constructor.name.span.start(), constructor.name.span.end());
        let name = if use_owner_name {
            constructor.name.name.clone()
        } else {
            constructor.name.name.clone()
        };
        let erased_sig = ty::erased_signature(&name, &params);
        MemberInfo {
            name,
            kind: SymbolKind::Constructor,
            is_static: false,
            is_final: false,
            visibility: Self::member_visibility(&constructor.modifiers),
            is_abstract: false,
            is_default: false,
            is_deprecated: false,
            is_varargs,
            type_params: method_params,
            params,
            param_names,
            return_type: class_self,
            erased_sig,
            name_span: Some((s, en)),
            source_uri: String::new(),
            origin: MemberOrigin::Doc,
            owner_key: owner_key.to_owned(),
            throws: constructor
                .throws_clause
                .as_ref()
                .map(|clause| {
                    clause
                        .types
                        .iter()
                        .map(|ty_ast| self.ast_type_ctx(ty_ast, ctx, &vars))
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    fn collect_compact_constructor(
        &mut self,
        constructor: &java_lang::ast::CompactConstructorDecl,
        owner_key: &str,
        class_self: TypeId,
        ctx: &ParseContext,
        class_vars: &HashMap<String, TypeId>,
    ) -> MemberInfo {
        let _ = class_self;
        let info = self
            .universe
            .doc_classes
            .get(owner_key)
            .and_then(|info| {
                let components: Vec<(TypeId, String)> = info
                    .members
                    .iter()
                    .filter(|m| m.kind == SymbolKind::Field)
                    .map(|m| (m.return_type, m.name.clone()))
                    .collect();
                Some(components)
            })
            .unwrap_or_default();
        let _ = (ctx, class_vars);
        let params: Vec<TypeId> = info.iter().map(|(t, _)| *t).collect();
        let param_names: Vec<String> = info.iter().map(|(_, n)| n.clone()).collect();
        let (s, en) = self.mapped(constructor.name.span.start(), constructor.name.span.end());
        MemberInfo {
            name: constructor.name.name.clone(),
            kind: SymbolKind::Constructor,
            is_static: false,
            is_final: false,
            visibility: Self::member_visibility(&constructor.modifiers),
            is_abstract: false,
            is_default: false,
            is_deprecated: false,
            is_varargs: false,
            type_params: Vec::new(),
            params: params.clone(),
            param_names,
            return_type: class_self,
            erased_sig: ty::erased_signature(&constructor.name.name, &params),
            name_span: Some((s, en)),
            source_uri: String::new(),
            origin: MemberOrigin::Doc,
            owner_key: owner_key.to_owned(),
            throws: Vec::new(),
        }
    }

    fn ast_param_type(
        &mut self,
        param: &FormalParameter,
        ctx: &ParseContext,
        vars: &HashMap<String, TypeId>,
    ) -> (TypeId, Option<String>, bool) {
        match param {
            FormalParameter::Normal { ty, name, .. } => (
                self.ast_type_ctx(ty, ctx, vars),
                name.as_ref().map(|n| n.name.clone()),
                false,
            ),
            FormalParameter::VarArgs { ty, name, .. } => (
                ty::array(self.ast_type_ctx(ty, ctx, vars)),
                name.as_ref().map(|n| n.name.clone()),
                true,
            ),
        }
    }

    fn synthetic_method(
        &self,
        name: &str,
        return_type: TypeId,
        params: Vec<TypeId>,
        param_names: Vec<String>,
        is_static: bool,
        owner_key: &str,
    ) -> MemberInfo {
        MemberInfo {
            name: name.to_owned(),
            kind: SymbolKind::Method,
            is_static,
            is_final: false,
            visibility: Visibility::Public,
            is_abstract: false,
            is_default: false,
            is_deprecated: false,
            is_varargs: false,
            type_params: Vec::new(),
            params: params.clone(),
            param_names,
            return_type,
            erased_sig: ty::erased_signature(name, &params),
            name_span: None,
            source_uri: String::new(),
            origin: MemberOrigin::Doc,
            owner_key: owner_key.to_owned(),
            throws: Vec::new(),
        }
    }

    fn synthetic_constructor(
        &self,
        name: &str,
        owner_key: &str,
        class_self: TypeId,
        params: Vec<TypeId>,
        param_names: Vec<String>,
    ) -> MemberInfo {
        MemberInfo {
            name: name.to_owned(),
            kind: SymbolKind::Constructor,
            is_static: false,
            is_final: false,
            visibility: Visibility::Public,
            is_abstract: false,
            is_default: false,
            is_deprecated: false,
            is_varargs: false,
            type_params: Vec::new(),
            params: params.clone(),
            param_names,
            return_type: class_self,
            erased_sig: ty::erased_signature(name, &params),
            name_span: None,
            source_uri: String::new(),
            origin: MemberOrigin::Doc,
            owner_key: owner_key.to_owned(),
            throws: Vec::new(),
        }
    }

    // ---------------------------------------------------------------------
    // Walking bodies

    fn apply_cached_unit(&mut self, unit: &CachedUnit) {
        for (key, info) in &unit.added_classes {
            self.universe
                .doc_classes
                .insert(key.clone(), Arc::clone(info));
        }
        self.counter += unit.counter_delta;
        self.analysis.locals.extend(unit.locals.iter().cloned());
        self.analysis.calls.extend(unit.calls.iter().cloned());
        self.analysis.fields.extend(unit.fields.iter().cloned());
        self.analysis
            .method_refs
            .extend(unit.method_refs.iter().cloned());
        self.analysis.exprs.extend(unit.exprs.iter().cloned());
        self.analysis
            .diagnostics
            .extend(unit.walk_diagnostics.iter().cloned());
        self.flow_diagnostics
            .extend(unit.flow_diagnostics.iter().cloned());
        self.lambda_captures
            .extend(unit.lambda_captures.iter().cloned());
        self.throw_records
            .extend(unit.throw_records.iter().copied());
        self.lambda_targets
            .extend(unit.lambda_targets.iter().map(|(k, v)| (*k, *v)));
        self.local_assign_counts
            .extend(unit.local_assign_counts.iter().map(|(k, v)| (*k, *v)));
        self.local_assign_paths
            .extend(unit.local_assign_paths.iter().map(|(k, v)| (*k, v.clone())));
        self.local_assign_sites
            .extend(unit.local_assign_sites.iter().map(|(k, v)| (*k, v.clone())));
    }

    fn with_unit<F, W>(&mut self, key: String, span: (usize, usize), flow: F, walk: W)
    where
        F: FnOnce(&mut Self),
        W: FnOnce(&mut Self),
    {
        if self.unit_depth > 0 {
            self.unit_depth += 1;
            walk(self);
            self.unit_depth -= 1;
            return;
        }
        let span = self.mapped(span.0, span.1);
        let hash = unit_hash(self.source, span);
        if let Some(cache) = self.previous_cache {
            let mut found = cache.units.get(&key).cloned().filter(|old| {
                old.hash == hash
                    && self.shift.map_opt(old.span.0) == Some(span.0)
                    && self.shift.map_opt(old.span.1) == Some(span.1)
            });
            if found.is_none() {
                found = cache
                    .units
                    .values()
                    .find(|old| {
                        old.hash == hash
                            && self.shift.map_opt(old.span.0) == Some(span.0)
                            && self.shift.map_opt(old.span.1) == Some(span.1)
                    })
                    .cloned();
            }
            if let Some(old) = found {
                let arc = if self.shift.preserves_old_offsets() {
                    Some(Arc::clone(&old))
                } else {
                    old.shifted(&self.shift).map(Arc::new)
                };
                if let Some(arc) = arc {
                    self.apply_cached_unit(&arc);
                    self.new_cache.units.insert(key, arc);
                    return;
                }
            }
        }
        self.fresh_units += 1;
        let counter_start = self.counter;
        let classes_start = self.captured_classes.len();
        let locals_start = self.analysis.locals.len();
        let calls_start = self.analysis.calls.len();
        let fields_start = self.analysis.fields.len();
        let method_refs_start = self.analysis.method_refs.len();
        let exprs_start = self.analysis.exprs.len();
        let diag_start = self.analysis.diagnostics.len();
        let flow_start = self.flow_diagnostics.len();
        let captures_start = self.lambda_captures.len();
        let throws_start = self.throw_records.len();
        let saved_counts = std::mem::take(&mut self.local_assign_counts);
        let saved_paths = std::mem::take(&mut self.local_assign_paths);
        let saved_sites = std::mem::take(&mut self.local_assign_sites);
        let saved_targets = std::mem::take(&mut self.lambda_targets);
        let saved_universe = self.universe_modified;
        self.universe_modified = false;
        self.flow_target = true;
        flow(self);
        self.flow_target = false;
        self.unit_depth += 1;
        walk(self);
        self.unit_depth -= 1;
        let new_counts = std::mem::replace(&mut self.local_assign_counts, saved_counts);
        let new_paths = std::mem::replace(&mut self.local_assign_paths, saved_paths);
        let new_sites = std::mem::replace(&mut self.local_assign_sites, saved_sites);
        let new_targets = std::mem::replace(&mut self.lambda_targets, saved_targets);
        let modified = self.universe_modified;
        self.universe_modified = saved_universe || modified;
        for (k, v) in &new_counts {
            self.local_assign_counts.insert(*k, *v);
        }
        for (k, v) in &new_paths {
            self.local_assign_paths.insert(*k, v.clone());
        }
        for (k, v) in &new_sites {
            self.local_assign_sites.insert(*k, v.clone());
        }
        for (k, v) in &new_targets {
            self.lambda_targets.insert(*k, *v);
        }
        let added_classes = self.captured_classes[classes_start..].to_vec();
        let counter_delta = self.counter - counter_start;
        let _ = modified;
        {
            let cached = CachedUnit {
                hash,
                span,
                locals: self.analysis.locals[locals_start..].to_vec(),
                calls: self.analysis.calls[calls_start..].to_vec(),
                fields: self.analysis.fields[fields_start..].to_vec(),
                method_refs: self.analysis.method_refs[method_refs_start..].to_vec(),
                exprs: self.analysis.exprs[exprs_start..].to_vec(),
                walk_diagnostics: self.analysis.diagnostics[diag_start..].to_vec(),
                flow_diagnostics: self.flow_diagnostics[flow_start..].to_vec(),
                lambda_captures: self.lambda_captures[captures_start..].to_vec(),
                throw_records: self.throw_records[throws_start..].to_vec(),
                lambda_targets: new_targets,
                local_assign_counts: new_counts,
                local_assign_paths: new_paths,
                local_assign_sites: new_sites,
                added_classes,
                counter_delta,
            };
            self.new_cache.units.insert(key, Arc::new(cached));
        }
    }

    fn walk_unit(&mut self, unit: &CompilationUnit) {
        match &unit.kind {
            java_lang::ast::CompilationUnitKind::Ordinary { type_decls, .. } => {
                for decl in type_decls {
                    self.walk_decl(decl, None);
                }
            }
            java_lang::ast::CompilationUnitKind::Compact(compact) => {
                let key = self.class_key("<compact>", None);
                self.walk_class_body(&compact.members, &key, None, &[]);
            }
            _ => {}
        }
    }

    fn walk_modifiers(&mut self, modifiers: &[Modifier]) {
        for modifier in modifiers {
            if let Modifier::Annotation(annotation) = modifier {
                self.walk_annotation(annotation);
            }
        }
    }

    fn walk_annotation(&mut self, annotation: &java_lang::ast::Annotation) {
        match annotation {
            java_lang::ast::Annotation::Marker { .. } => {}
            java_lang::ast::Annotation::SingleElement { value, .. } => {
                self.walk_element_value(value);
            }
            java_lang::ast::Annotation::Normal { pairs, .. } => {
                for pair in pairs {
                    self.walk_element_value(&pair.value);
                }
            }
        }
    }

    fn walk_element_value(&mut self, value: &java_lang::ast::ElementValue) {
        match value {
            java_lang::ast::ElementValue::Expr(expr) => {
                self.infer_expr(expr, None);
            }
            java_lang::ast::ElementValue::Array { values, .. } => {
                for item in values {
                    self.walk_element_value(item);
                }
            }
            java_lang::ast::ElementValue::Annotation(annotation) => {
                self.walk_annotation(annotation);
            }
        }
    }

    fn walk_param_annotations(&mut self, param: &FormalParameter) {
        match param {
            FormalParameter::Normal { modifiers, .. }
            | FormalParameter::VarArgs { modifiers, .. } => self.walk_modifiers(modifiers),
        }
    }

    fn walk_decl(&mut self, decl: &TypeDecl, enclosing: Option<&str>) {
        match decl {
            TypeDecl::Class(c) => self.walk_class_decl(c, enclosing),
            TypeDecl::Interface(i) => self.walk_interface_decl(i, enclosing),
            TypeDecl::Enum(e) => self.walk_enum_decl(e, enclosing),
            TypeDecl::Record(r) => self.walk_record_decl(r, enclosing),
            TypeDecl::AnnotationType(a) => self.walk_annotation_decl(a, enclosing),
            TypeDecl::Empty(_) => {}
        }
    }

    fn push_class(&mut self, key: &str, name: &str, info: &ClassInfo) -> TypeId {
        let params = info
            .type_params
            .iter()
            .map(|p| (p.name.clone(), ty::var_type(p.var)))
            .collect::<HashMap<_, _>>();
        let self_ty = ty::class(
            key,
            info.type_params
                .iter()
                .map(|p| ty::var_type(p.var))
                .collect(),
        );
        self.classes.push(ClassFrame {
            key: key.to_owned(),
            name: name.to_owned(),
            self_ty,
        });
        self.type_var_frames.push(params);
        self_ty
    }

    fn pop_class(&mut self) {
        self.classes.pop();
        self.type_var_frames.pop();
    }

    fn class_info_for(&mut self, key: &str) -> ClassInfo {
        if let Some(info) = self.universe.doc_classes.get(key) {
            return (**info).clone();
        }
        self.universe
            .class_info(key)
            .map(|info| (*info).clone())
            .unwrap_or(ClassInfo {
                key: key.to_owned(),
                name: key.rsplit('.').next().unwrap_or(key).to_owned(),
                package: String::new(),
                kind: SymbolKind::Class,
                type_params: Vec::new(),
                superclass: None,
                interfaces: Vec::new(),
                members: Vec::new(),
                nested: HashMap::new(),
                inner_nested: HashSet::new(),
                source_uri: String::new(),
                origin: MemberOrigin::Builtin,
                name_span: None,
                is_final: false,
                is_abstract: false,
                is_sealed: false,
                is_non_sealed: false,
                permits: Vec::new(),
            })
    }

    fn walk_class_decl(&mut self, class: &ClassDecl, enclosing: Option<&str>) {
        self.walk_modifiers(&class.modifiers);
        let key = self.class_key(&class.name.name, enclosing);
        let info = self.class_info_for(&key);
        self.push_class(&key, &class.name.name, &info);
        self.walk_class_body(
            &class.body.declarations,
            &key,
            Some(&info),
            &info.type_params,
        );
        self.pop_class();
    }

    fn walk_interface_decl(&mut self, interface: &InterfaceDecl, enclosing: Option<&str>) {
        self.walk_modifiers(&interface.modifiers);
        let key = self.class_key(&interface.name.name, enclosing);
        let info = self.class_info_for(&key);
        self.push_class(&key, &interface.name.name, &info);
        let mut ordinals: HashMap<String, usize> = HashMap::new();
        for member in &interface.body.members {
            match member {
                InterfaceMemberDecl::Method(method) => {
                    let ord = *ordinals
                        .entry(format!("method|{}", method.name.name))
                        .and_modify(|v| *v += 1)
                        .or_insert(1);
                    let unit_key = format!("{key}|method|{}|{ord}", method.name.name);
                    let owner = info.package_class_name(&key);
                    self.with_unit(
                        unit_key,
                        method_unit_span(method),
                        |e| e.flow_method_decl(method),
                        |e| e.walk_method(method, &owner),
                    );
                }
                InterfaceMemberDecl::Class(c) => self.walk_class_decl(c, Some(&key)),
                InterfaceMemberDecl::Interface(i) => self.walk_interface_decl(i, Some(&key)),
                InterfaceMemberDecl::Enum(e) => self.walk_enum_decl(e, Some(&key)),
                InterfaceMemberDecl::Record(r) => self.walk_record_decl(r, Some(&key)),
                InterfaceMemberDecl::Field(field) => {
                    let ord = *ordinals
                        .entry("field".to_owned())
                        .and_modify(|v| *v += 1)
                        .or_insert(1);
                    let unit_key = format!("{key}|field|{ord}");
                    self.with_unit(
                        unit_key,
                        field_unit_span(field),
                        |_| {},
                        |e| e.walk_field_initializers(field),
                    );
                }
                InterfaceMemberDecl::AnnotationInterface(a) => {
                    self.walk_annotation_decl(a, Some(&key));
                }
                _ => {}
            }
        }
        self.pop_class();
    }

    fn walk_enum_decl(&mut self, e: &EnumDecl, enclosing: Option<&str>) {
        self.walk_modifiers(&e.modifiers);
        let key = self.class_key(&e.name.name, enclosing);
        let info = self.class_info_for(&key);
        self.push_class(&key, &e.name.name, &info);
        for constant in &e.body.constants {
            for annotation in &constant.annotations {
                self.walk_annotation(annotation);
            }
            for arg in &constant.args {
                self.budget = 50_000;
                self.infer_expr(arg, None);
            }
            if let Some(body) = &constant.body {
                let anon_key = format!("{key}${}$anon", constant.name.name);
                let base_ty = self.current_self_ty();
                self.add_anonymous_class(&anon_key, body, base_ty);
                let anon_info = self.class_info_for(&anon_key);
                self.push_class(&anon_key, &anon_info.name.clone(), &anon_info);
                self.walk_class_body(
                    &body.declarations,
                    &anon_key,
                    Some(&anon_info),
                    &anon_info.type_params,
                );
                self.pop_class();
            }
        }
        self.walk_class_body(&e.body.members, &key, Some(&info), &info.type_params);
        self.pop_class();
    }

    fn walk_record_decl(&mut self, r: &RecordDecl, enclosing: Option<&str>) {
        self.walk_modifiers(&r.modifiers);
        for component in &r.components.components {
            match component {
                RecordComponent::Normal { annotations, .. }
                | RecordComponent::VarArgs { annotations, .. } => {
                    for annotation in annotations {
                        self.walk_annotation(annotation);
                    }
                }
            }
        }
        let key = self.class_key(&r.name.name, enclosing);
        let info = self.class_info_for(&key);
        self.push_class(&key, &r.name.name, &info);
        let mut ordinals: HashMap<String, usize> = HashMap::new();
        for member in &r.body.members {
            match member {
                RecordBodyDecl::Field(field) => {
                    let ord = *ordinals
                        .entry("field".to_owned())
                        .and_modify(|v| *v += 1)
                        .or_insert(1);
                    let unit_key = format!("{key}|field|{ord}");
                    self.with_unit(
                        unit_key,
                        field_unit_span(field),
                        |_| {},
                        |e| e.walk_field_initializers(field),
                    );
                }
                RecordBodyDecl::Method(method) => {
                    let ord = *ordinals
                        .entry(format!("method|{}", method.name.name))
                        .and_modify(|v| *v += 1)
                        .or_insert(1);
                    let unit_key = format!("{key}|method|{}|{ord}", method.name.name);
                    let owner = info.package_class_name(&key);
                    self.with_unit(
                        unit_key,
                        method_unit_span(method),
                        |e| e.flow_method_decl(method),
                        |e| e.walk_method(method, &owner),
                    );
                }
                RecordBodyDecl::Constructor(constructor) => {
                    let ord = *ordinals
                        .entry("ctor".to_owned())
                        .and_modify(|v| *v += 1)
                        .or_insert(1);
                    let unit_key = format!("{key}|ctor|{ord}");
                    let info_ref = info.clone();
                    self.with_unit(
                        unit_key,
                        (
                            constructor.name.span().start(),
                            constructor.body.brace_span.1.end(),
                        ),
                        |e| e.flow_constructor_body(&constructor.body),
                        |e| e.walk_constructor(constructor, &key, &info_ref, None),
                    );
                }
                RecordBodyDecl::CompactConstructor(constructor) => {
                    let ord = *ordinals
                        .entry("compact-ctor".to_owned())
                        .and_modify(|v| *v += 1)
                        .or_insert(1);
                    let unit_key = format!("{key}|compact-ctor|{ord}");
                    let components: Vec<(IdentLike, TypeId)> = info
                        .members
                        .iter()
                        .filter(|m| m.kind == SymbolKind::Field)
                        .map(|m| {
                            (
                                IdentLike::new(m.name.clone(), m.name_span.unwrap_or((0, 0))),
                                m.return_type,
                            )
                        })
                        .collect();
                    let info_ref = info.clone();
                    self.with_unit(
                        unit_key,
                        (
                            constructor.name.span().start(),
                            constructor.body.brace_span.1.end(),
                        ),
                        |e| e.flow_constructor_body(&constructor.body),
                        |e| {
                            e.walk_modifiers(&constructor.modifiers);
                            e.walk_constructor_body(
                                &constructor.body,
                                &key,
                                &info_ref,
                                components
                                    .into_iter()
                                    .map(|(n, t)| (n.name, n.span, t))
                                    .collect(),
                                constructor.name.span(),
                            );
                        },
                    );
                }
                RecordBodyDecl::InstanceInit(init) => {
                    let ord = *ordinals
                        .entry("instance-init".to_owned())
                        .and_modify(|v| *v += 1)
                        .or_insert(1);
                    let unit_key = format!("{key}|instance-init|{ord}");
                    self.with_unit(
                        unit_key,
                        init_block_unit_span(&init.block),
                        |e| e.flow_block_decl(&init.block),
                        |e| {
                            let saved = e.in_static;
                            let saved_final = e.final_context_owner.replace(key.to_owned());
                            e.in_static = false;
                            e.walk_block(&init.block);
                            e.in_static = saved;
                            e.final_context_owner = saved_final;
                        },
                    );
                }
                RecordBodyDecl::StaticInit(init) => {
                    let ord = *ordinals
                        .entry("static-init".to_owned())
                        .and_modify(|v| *v += 1)
                        .or_insert(1);
                    let unit_key = format!("{key}|static-init|{ord}");
                    self.with_unit(
                        unit_key,
                        init_block_unit_span(&init.block),
                        |e| e.flow_block_decl(&init.block),
                        |e| {
                            let saved = e.in_static;
                            let saved_final = e.final_context_owner.replace(key.to_owned());
                            e.in_static = true;
                            e.walk_block(&init.block);
                            e.in_static = saved;
                            e.final_context_owner = saved_final;
                        },
                    );
                }
                RecordBodyDecl::Class(c) => self.walk_class_decl(c, Some(&key)),
                RecordBodyDecl::Interface(i) => self.walk_interface_decl(i, Some(&key)),
                RecordBodyDecl::Enum(e) => self.walk_enum_decl(e, Some(&key)),
                RecordBodyDecl::Record(inner) => self.walk_record_decl(inner, Some(&key)),
                _ => {}
            }
        }
        self.pop_class();
    }

    fn walk_annotation_decl(
        &mut self,
        annotation: &java_lang::ast::AnnotationInterfaceDecl,
        enclosing: Option<&str>,
    ) {
        self.walk_modifiers(&annotation.modifiers);
        let key = self.class_key(&annotation.name.name, enclosing);
        let info = self.class_info_for(&key);
        self.push_class(&key, &annotation.name.name, &info);
        for member in &annotation.body.members {
            match member {
                java_lang::ast::AnnotationInterfaceMember::Element(element) => {
                    self.walk_modifiers(&element.modifiers);
                    if let Some((_, value)) = &element.default_value {
                        self.walk_element_value(value);
                    }
                }
                java_lang::ast::AnnotationInterfaceMember::Field(field) => {
                    self.walk_field_initializers(field);
                }
                java_lang::ast::AnnotationInterfaceMember::Class(c) => {
                    self.walk_class_decl(c, Some(&key));
                }
                java_lang::ast::AnnotationInterfaceMember::Interface(i) => {
                    self.walk_interface_decl(i, Some(&key));
                }
                java_lang::ast::AnnotationInterfaceMember::Enum(e) => {
                    self.walk_enum_decl(e, Some(&key));
                }
                java_lang::ast::AnnotationInterfaceMember::Record(r) => {
                    self.walk_record_decl(r, Some(&key));
                }
                java_lang::ast::AnnotationInterfaceMember::AnnotationInterface(a) => {
                    self.walk_annotation_decl(a, Some(&key));
                }
                java_lang::ast::AnnotationInterfaceMember::Empty(_) => {}
            }
        }
        self.pop_class();
    }

    fn walk_class_body(
        &mut self,
        decls: &[ClassBodyDecl],
        key: &str,
        info: Option<&ClassInfo>,
        _type_params: &[TypeParam],
    ) {
        let owner_name = info
            .map(|i| i.name.clone())
            .unwrap_or_else(|| key.rsplit('.').next().unwrap_or(key).to_owned());
        let mut class_info: Option<ClassInfo> = info.cloned();
        let mut ordinals: HashMap<String, usize> = HashMap::new();
        for member in decls {
            match member {
                ClassBodyDecl::Field(field) => {
                    let ord = *ordinals
                        .entry("field".to_owned())
                        .and_modify(|v| *v += 1)
                        .or_insert(1);
                    let unit_key = format!("{key}|field|{ord}");
                    self.with_unit(
                        unit_key,
                        field_unit_span(field),
                        |_| {},
                        |e| e.walk_field_initializers(field),
                    );
                }
                ClassBodyDecl::Method(method) => {
                    let ord = *ordinals
                        .entry(format!("method|{}", method.name.name))
                        .and_modify(|v| *v += 1)
                        .or_insert(1);
                    let unit_key = format!("{key}|method|{}|{ord}", method.name.name);
                    let owner = owner_name.clone();
                    self.with_unit(
                        unit_key,
                        method_unit_span(method),
                        |e| e.flow_method_decl(method),
                        |e| e.walk_method(method, &owner),
                    );
                }
                ClassBodyDecl::Constructor(constructor) => {
                    let ord = *ordinals
                        .entry("ctor".to_owned())
                        .and_modify(|v| *v += 1)
                        .or_insert(1);
                    let unit_key = format!("{key}|ctor|{ord}");
                    if class_info.is_none() {
                        class_info = Some(self.class_info_for(key));
                    }
                    if let Some(info) = class_info.clone() {
                        self.with_unit(
                            unit_key,
                            constructor_unit_span(constructor),
                            |e| e.flow_constructor_body(&constructor.body),
                            |e| e.walk_constructor(constructor, key, &info, None),
                        );
                    }
                }
                ClassBodyDecl::StaticInit(init) => {
                    let ord = *ordinals
                        .entry("static-init".to_owned())
                        .and_modify(|v| *v += 1)
                        .or_insert(1);
                    let unit_key = format!("{key}|static-init|{ord}");
                    self.with_unit(
                        unit_key,
                        init_block_unit_span(&init.block),
                        |e| e.flow_block_decl(&init.block),
                        |e| {
                            let saved = e.in_static;
                            let saved_final = e.final_context_owner.replace(key.to_owned());
                            e.in_static = true;
                            e.walk_block(&init.block);
                            e.in_static = saved;
                            e.final_context_owner = saved_final;
                        },
                    );
                }
                ClassBodyDecl::InstanceInit(init) => {
                    let ord = *ordinals
                        .entry("instance-init".to_owned())
                        .and_modify(|v| *v += 1)
                        .or_insert(1);
                    let unit_key = format!("{key}|instance-init|{ord}");
                    self.with_unit(
                        unit_key,
                        init_block_unit_span(&init.block),
                        |e| e.flow_block_decl(&init.block),
                        |e| {
                            let saved = e.in_static;
                            let saved_final = e.final_context_owner.replace(key.to_owned());
                            e.in_static = false;
                            e.walk_block(&init.block);
                            e.in_static = saved;
                            e.final_context_owner = saved_final;
                        },
                    );
                }
                ClassBodyDecl::Class(c) => self.walk_class_decl(c, Some(key)),
                ClassBodyDecl::Interface(i) => self.walk_interface_decl(i, Some(key)),
                ClassBodyDecl::Enum(e) => self.walk_enum_decl(e, Some(key)),
                ClassBodyDecl::Record(r) => self.walk_record_decl(r, Some(key)),
                ClassBodyDecl::AnnotationType(a) => {
                    self.walk_annotation_decl(a, Some(key));
                }
                ClassBodyDecl::Empty(_) => {}
            }
        }
    }

    fn walk_field_initializers(&mut self, field: &FieldDecl) {
        self.walk_modifiers(&field.modifiers);
        let saved_static = self.in_static;
        self.in_static = ElementModifiers::has_static(&field.modifiers);
        for declarator in &field.declarators {
            if let Some(init) = &declarator.initializer {
                self.budget = 50_000;
                let expected = self.ast_type(&field.ty);
                let expected = if declarator.dims.is_empty() {
                    expected
                } else {
                    let mut t = expected;
                    for _ in 0..declarator.dims.len() {
                        t = ty::array(t);
                    }
                    t
                };
                let actual = self.infer_expr(init, Some(expected));
                self.check_initializer(init, actual, expected);
            }
        }
        self.in_static = saved_static;
    }

    fn walk_method(&mut self, method: &MethodDecl, owner: &str) {
        self.walk_modifiers(&method.modifiers);
        for param in &method.params {
            self.walk_param_annotations(param);
        }
        let ctx = self.parse_ctx();
        let class_vars = self.current_type_vars();
        let (method_params, method_vars) =
            self.parse_type_params(&method.type_params, &ctx, &class_vars);
        self.type_var_frames.push(method_vars.clone());
        let return_type = match &method.return_type {
            MethodReturnType::Void(_) => ty::void_type(),
            MethodReturnType::Type(ast) => self.ast_type_ctx(ast, &ctx, &method_vars),
        };
        let body_end = method
            .body
            .as_ref()
            .map(|b| b.brace_span.1.end())
            .unwrap_or_else(|| method.span().end());
        let name_end = method.name.span.end();
        self.push_scope(body_end);
        for param in &method.params {
            let (param_ty, name, _) = self.ast_param_type(param, &ctx, &method_vars);
            if let Some(name) = name {
                let ident = match param {
                    FormalParameter::Normal { name: Some(n), .. }
                    | FormalParameter::VarArgs { name: Some(n), .. } => n.clone(),
                    _ => continue,
                };
                let _ = name;
                let _ = ident;
            }
            if let Some(ident) = param_name_ident(param) {
                let is_final = match param {
                    FormalParameter::Normal { modifiers, .. }
                    | FormalParameter::VarArgs { modifiers, .. } => Self::has_final(modifiers),
                };
                self.declare_local_ident_opts(
                    ident,
                    param_ty,
                    method.name.span.start(),
                    body_end,
                    owner,
                    is_final,
                    true,
                );
            }
        }
        let _ = (method_params, name_end);
        if let Some(body) = &method.body {
            let saved_static = self.in_static;
            self.in_static = ElementModifiers::has_static(&method.modifiers);
            self.return_targets.push((return_type, false, false));
            self.walk_block_inner(body);
            self.return_targets.pop();
            self.in_static = saved_static;
        }
        self.pop_scope();
        self.type_var_frames.pop();
    }

    fn walk_constructor(
        &mut self,
        constructor: &ConstructorDecl,
        key: &str,
        info: &ClassInfo,
        extra_params: Option<Vec<(String, (usize, usize), TypeId)>>,
    ) {
        self.walk_constructor_with_params(constructor, key, info, extra_params.unwrap_or_default());
    }

    fn walk_constructor_body(
        &mut self,
        body: &java_lang::ast::ConstructorBody,
        owner_key: &str,
        info: &ClassInfo,
        extra_params: Vec<(String, (usize, usize), TypeId)>,
        _decl_span: java_lang::Span,
    ) {
        let ctx = self.parse_ctx();
        let class_vars = self.current_type_vars();
        let self_ty = self.current_self_ty();
        let body_end = body.brace_span.1.end();
        self.push_scope(body_end);
        // Declare parameters from AST is done by caller? We re-derive from constructor info
        // is expensive; constructors call walk_constructor which has AST. Handle there.
        for (name, span, ty) in extra_params {
            let (s, en) = self.mapped(span.0, span.1);
            self.declare_named_local(&name, ty, s, en, body_end, &info.name);
        }
        let _ = (ctx, class_vars, self_ty, owner_key);
        let saved_static = self.in_static;
        let saved_final_context = self.final_context_owner.replace(owner_key.to_owned());
        self.in_static = false;
        self.return_targets.push((ty::void_type(), false, false));
        if let Some(call) = &body.explicit_constructor_call {
            let self_ty = self.current_self_ty();
            self.handle_explicit_constructor(call, owner_key, info, self_ty);
        }
        for stmt in &body.stmts {
            self.walk_stmt(stmt);
        }
        self.final_context_owner = saved_final_context;
        self.in_static = saved_static;
        self.return_targets.pop();
        self.pop_scope();
    }

    fn walk_constructor_with_params(
        &mut self,
        constructor: &ConstructorDecl,
        owner_key: &str,
        info: &ClassInfo,
        extra_params: Vec<(String, (usize, usize), TypeId)>,
    ) {
        self.walk_modifiers(&constructor.modifiers);
        for param in &constructor.params {
            self.walk_param_annotations(param);
        }
        let ctx = self.parse_ctx();
        let class_vars = self.current_type_vars();
        let (method_params, method_vars) =
            self.parse_type_params(&constructor.type_params, &ctx, &class_vars);
        self.type_var_frames.push(method_vars.clone());
        let body_end = constructor.body.brace_span.1.end();
        let owner = info.package_class_name(owner_key);
        self.push_scope(body_end);
        for param in &constructor.params {
            let (param_ty, _name, _) = self.ast_param_type(param, &ctx, &method_vars);
            if let Some(ident) = param_name_ident(param) {
                let is_final = match param {
                    FormalParameter::Normal { modifiers, .. }
                    | FormalParameter::VarArgs { modifiers, .. } => Self::has_final(modifiers),
                };
                self.declare_local_ident_opts(
                    ident,
                    param_ty,
                    constructor.name.span.start(),
                    body_end,
                    &owner,
                    is_final,
                    true,
                );
            }
        }
        for (name, span, ty) in extra_params {
            let (s, en) = self.mapped(span.0, span.1);
            self.declare_named_local(&name, ty, s, en, body_end, &owner);
        }
        self.return_targets.push((ty::void_type(), false, false));
        let saved_static = self.in_static;
        let saved_final_context = self.final_context_owner.replace(owner_key.to_owned());
        self.in_static = false;
        if let Some(call) = &constructor.body.explicit_constructor_call {
            let self_ty = self.current_self_ty();
            self.handle_explicit_constructor(call, owner_key, info, self_ty);
        }
        for stmt in &constructor.body.stmts {
            self.walk_stmt(stmt);
        }
        self.final_context_owner = saved_final_context;
        self.in_static = saved_static;
        self.return_targets.pop();
        self.pop_scope();
        self.type_var_frames.pop();
        let _ = method_params;
    }

    fn next_branch_arm(&mut self) -> u32 {
        let id = self.branch_counter;
        self.branch_counter = self.branch_counter.wrapping_add(1);
        id
    }

    fn push_branch_arm(&mut self) -> u32 {
        let id = self.next_branch_arm();
        self.branch_path.push(id);
        id
    }

    fn local_is_effectively_final(&self, key: (usize, usize)) -> bool {
        let Some(paths) = self.local_assign_paths.get(&key) else {
            let count = self.local_assign_counts.get(&key).copied().unwrap_or(0);
            return count <= 1;
        };
        if paths.len() <= 1 {
            return true;
        }
        for i in 0..paths.len() {
            for j in (i + 1)..paths.len() {
                if paths[i] == paths[j] {
                    return false;
                }
            }
        }
        true
    }

    fn declare_local_ident(
        &mut self,
        ident: &java_lang::Ident,
        ty_id: TypeId,
        scope_start: usize,
        scope_end: usize,
        owner: &str,
    ) {
        self.declare_local_ident_opts(ident, ty_id, scope_start, scope_end, owner, false, false);
    }

    fn declare_local_ident_opts(
        &mut self,
        ident: &java_lang::Ident,
        ty_id: TypeId,
        scope_start: usize,
        scope_end: usize,
        owner: &str,
        is_final: bool,
        is_initialized: bool,
    ) {
        let (s, e) = self.mapped(ident.span.start(), ident.span.end());
        let _ = scope_start;
        if is_initialized {
            self.local_assign_counts
                .entry((s, e))
                .and_modify(|count| *count = (*count).max(1))
                .or_insert(1);
            self.local_assign_paths
                .insert((s, e), vec![self.branch_path.clone()]);
            self.local_assign_sites
                .entry((s, e))
                .or_default()
                .insert((s, e));
        } else {
            self.local_assign_counts.entry((s, e)).or_insert(0);
        }
        self.declare_named_local_flags(
            &ident.name,
            ty_id,
            s,
            e,
            scope_end,
            owner,
            is_final,
            is_initialized,
        );
    }

    fn declare_named_local(
        &mut self,
        name: &str,
        ty_id: TypeId,
        name_start: usize,
        name_end: usize,
        scope_end: usize,
        owner: &str,
    ) {
        self.declare_named_local_flags(
            name, ty_id, name_start, name_end, scope_end, owner, false, true,
        );
    }

    fn declare_named_local_flags(
        &mut self,
        name: &str,
        ty_id: TypeId,
        name_start: usize,
        name_end: usize,
        scope_end: usize,
        owner: &str,
        is_final: bool,
        is_initialized: bool,
    ) {
        let binding = Binding {
            ty: ty_id,
            name_span: (name_start, name_end),
            scope_start: name_start,
            scope_end,
            owner: owner.to_owned(),
            is_final,
            is_initialized,
        };
        if let Some(scope) = self.scopes.last_mut() {
            scope.vars.insert(name.to_owned(), binding);
        }
        if self.record {
            let display = ty::render_type(ty_id);
            if display != "unknown" {
                self.analysis.locals.push(AnalyzedLocal {
                    name: name.to_owned(),
                    ty: ty_id,
                    display: display.clone(),
                    detail: format!("{display} {name}"),
                    name_start,
                    name_end,
                    scope_start: name_start,
                    scope_end,
                    owner_type: owner.to_owned(),
                });
            }
        }
    }

    fn add_local_record(
        &mut self,
        name: &str,
        ty_id: TypeId,
        span: (usize, usize),
        scope: (usize, usize),
        owner: &str,
    ) {
        let (s, e) = self.mapped(span.0, span.1);
        let (ss, se) = self.mapped(scope.0, scope.1);
        self.local_assign_counts.entry((s, e)).or_insert(1);
        self.local_assign_paths
            .entry((s, e))
            .or_insert_with(|| vec![self.branch_path.clone()]);
        self.local_assign_sites
            .entry((s, e))
            .or_default()
            .insert((s, e));
        let binding = Binding {
            ty: ty_id,
            name_span: (s, e),
            scope_start: ss,
            scope_end: se,
            owner: owner.to_owned(),
            is_final: false,
            is_initialized: true,
        };
        if let Some(frame) = self.scopes.last_mut() {
            frame.vars.insert(name.to_owned(), binding);
        }
        if self.record {
            let display = ty::render_type(ty_id);
            if display != "unknown" {
                self.analysis.locals.push(AnalyzedLocal {
                    name: name.to_owned(),
                    ty: ty_id,
                    display: display.clone(),
                    detail: format!("{display} {name}"),
                    name_start: s,
                    name_end: e,
                    scope_start: ss,
                    scope_end: se,
                    owner_type: owner.to_owned(),
                });
            }
        }
    }

    // ---------------------------------------------------------------------
    // Statements

    fn walk_block(&mut self, block: &Block) {
        self.push_scope(block.brace_span.1.end());
        self.walk_block_inner(block);
        self.pop_scope();
    }

    fn walk_block_inner(&mut self, block: &Block) {
        for stmt in &block.stmts {
            self.walk_stmt(stmt);
        }
    }

    fn walk_stmt(&mut self, stmt: &Stmt) {
        self.budget = 50_000;
        match stmt {
            Stmt::Empty(_) | Stmt::Break(_) | Stmt::Continue(_) => {}
            Stmt::Block(block) => self.walk_block(block),
            Stmt::Labeled(labeled) => self.walk_stmt(&labeled.stmt),
            Stmt::Expr(expr_stmt) => {
                self.infer_expr(&expr_stmt.expr, None);
                if !is_statement_expression(&expr_stmt.expr) {
                    self.report_span(
                        expr_stmt.expr.span(),
                        "not-a-statement",
                        "not a statement".to_owned(),
                    );
                }
            }
            Stmt::LocalVarDecl(decl) => self.walk_local_decl(decl, false),
            Stmt::If(if_stmt) => {
                let flow = self.infer_condition(&if_stmt.cond);
                let then_end = if_stmt.then_stmt.span().end();
                let else_end = if_stmt
                    .else_clause
                    .as_ref()
                    .map(|(_, s)| s.span().end())
                    .unwrap_or(then_end);
                self.branch_depth += 1;
                let then_arm = self.next_branch_arm();
                self.branch_path.push(then_arm);
                if !flow.true_vars.is_empty() {
                    self.push_scope(then_end);
                    for (name, ty_id, span) in &flow.true_vars {
                        self.add_local_record(
                            name,
                            *ty_id,
                            *span,
                            (span.0, then_end),
                            &self.current_class_name(),
                        );
                    }
                    self.walk_stmt(&if_stmt.then_stmt);
                    self.pop_scope();
                } else {
                    self.walk_stmt(&if_stmt.then_stmt);
                }
                self.branch_path.pop();
                if let Some((_, else_stmt)) = &if_stmt.else_clause {
                    let else_arm = self.next_branch_arm();
                    self.branch_path.push(else_arm);
                    if !flow.false_vars.is_empty() {
                        self.push_scope(else_end);
                        for (name, ty_id, span) in &flow.false_vars {
                            self.add_local_record(
                                name,
                                *ty_id,
                                *span,
                                (span.0, else_end),
                                &self.current_class_name(),
                            );
                        }
                        self.walk_stmt(else_stmt);
                        self.pop_scope();
                    } else {
                        self.walk_stmt(else_stmt);
                    }
                    self.branch_path.pop();
                }
                self.branch_depth = self.branch_depth.saturating_sub(1);
                if if_stmt.else_clause.is_none()
                    && !flow.false_vars.is_empty()
                    && !stmt_completes_normally(&if_stmt.then_stmt)
                {
                    // Pattern variables from a negated condition stay in scope
                    // after an early exit.
                    let scope_end = self.scopes.last().map(|s| s.end).unwrap_or(usize::MAX);
                    for (name, ty_id, span) in &flow.false_vars {
                        self.add_local_record(
                            name,
                            *ty_id,
                            *span,
                            (span.0, scope_end),
                            &self.current_class_name(),
                        );
                    }
                }
            }
            Stmt::Assert(assert_stmt) => {
                let cond_ty = self.infer_expr(&assert_stmt.cond, Some(ty::prim(Prim::Boolean)));
                self.check_condition(&assert_stmt.cond, cond_ty);
                if let Some((_, detail)) = &assert_stmt.detail {
                    let detail_ty = self.infer_expr(detail, None);
                    self.check_assert_detail(detail, detail_ty);
                }
            }
            Stmt::Switch(switch_stmt) => {
                let selector_ty = self.infer_expr(&switch_stmt.selector, None);
                self.check_switch_selector(switch_stmt.switch_span, selector_ty);
                let mut switch_state = SwitchState::default();
                let switch_end = switch_stmt.span().end();
                self.push_scope(switch_end);
                for group in &switch_stmt.cases {
                    let mut flow_vars = Vec::new();
                    for label in &group.labels {
                        self.process_switch_case_label(label, selector_ty, &mut switch_state);
                        self.collect_case_patterns(label, &mut flow_vars);
                    }
                    let end = group
                        .stmts
                        .last()
                        .map(|s| s.span().end())
                        .unwrap_or_else(|| group.colon_span.end());
                    for (name, ty_id, span) in flow_vars {
                        self.add_local_record(
                            &name,
                            ty_id,
                            span,
                            (span.0, end),
                            &self.current_class_name(),
                        );
                    }
                    self.branch_depth += 1;
                    let arm = self.next_branch_arm();
                    self.branch_path.push(arm);
                    for stmt in &group.stmts {
                        self.walk_stmt(stmt);
                    }
                    self.branch_path.pop();
                    self.branch_depth = self.branch_depth.saturating_sub(1);
                }
                self.pop_scope();
            }
            Stmt::While(while_stmt) => {
                let flow = self.infer_condition(&while_stmt.cond);
                self.check_while_false(&while_stmt.cond, &while_stmt.body);
                let end = while_stmt.body.span().end();
                if !flow.true_vars.is_empty() {
                    self.push_scope(end);
                    for (name, ty_id, span) in &flow.true_vars {
                        self.add_local_record(
                            name,
                            *ty_id,
                            *span,
                            (span.0, end),
                            &self.current_class_name(),
                        );
                    }
                    self.branch_depth += 1;
                    self.walk_stmt(&while_stmt.body);
                    self.branch_depth = self.branch_depth.saturating_sub(1);
                    self.pop_scope();
                } else {
                    self.branch_depth += 1;
                    self.walk_stmt(&while_stmt.body);
                    self.branch_depth = self.branch_depth.saturating_sub(1);
                }
            }
            Stmt::DoWhile(do_while) => {
                self.branch_depth += 1;
                self.walk_stmt(&do_while.body);
                self.branch_depth = self.branch_depth.saturating_sub(1);
                self.infer_condition(&do_while.cond);
            }
            Stmt::For(for_stmt) => {
                let end = for_stmt.span().end();
                self.push_scope(end);
                match &for_stmt.init {
                    ForInit::Exprs(exprs) => {
                        for expr in exprs {
                            self.infer_expr(expr, None);
                        }
                    }
                    ForInit::LocalVarDecl(decl) => self.walk_local_decl(decl, false),
                }
                if let Some(cond) = &for_stmt.cond {
                    let cond_ty = self.infer_expr(cond, Some(ty::prim(Prim::Boolean)));
                    self.check_condition(cond, cond_ty);
                }
                for update in &for_stmt.update {
                    self.infer_expr(update, None);
                }
                self.branch_depth += 1;
                self.walk_stmt(&for_stmt.body);
                self.branch_depth = self.branch_depth.saturating_sub(1);
                self.pop_scope();
            }
            Stmt::EnhancedFor(enhanced) => {
                let end = enhanced.span().end();
                let iterable_ty = self.infer_expr(&enhanced.iterable, None);
                self.push_scope(end);
                let element_ty = self.iterable_element_type(iterable_ty);
                if let LocalVarType::Type(ast) = &enhanced.var_decl.ty
                    && !ty::is_unknown(element_ty)
                    && !ty::is_unknown(iterable_ty)
                    && self.type_is_certain(element_ty)
                    && !type_contains_open_var(element_ty)
                {
                    let declared = self.ast_type(ast);
                    if !ty::is_unknown(declared)
                        && self.type_is_certain(declared)
                        && !type_contains_open_var(declared)
                        && !self.is_assignable_value(None, element_ty, declared)
                    {
                        self.report_conversion_span(
                            ast.span(),
                            element_ty,
                            declared,
                            crate::diagnostics::ConversionContext::Initializer,
                        );
                    }
                }
                for declarator in &enhanced.var_decl.declarators {
                    if let Some(name) = &declarator.name {
                        let ty_id = match &enhanced.var_decl.ty {
                            LocalVarType::Var(_) => element_ty,
                            LocalVarType::Type(ast) => self.ast_type(ast),
                        };
                        let owner = self.current_class_name();
                        let is_final = Self::has_final(&enhanced.var_decl.modifiers);
                        self.declare_local_ident_opts(
                            name,
                            ty_id,
                            enhanced.body.span().start(),
                            end,
                            &owner,
                            is_final,
                            true,
                        );
                    }
                }
                self.branch_depth += 1;
                self.walk_stmt(&enhanced.body);
                self.branch_depth = self.branch_depth.saturating_sub(1);
                self.pop_scope();
            }
            Stmt::Return(return_stmt) => {
                let target = self.return_targets.last().copied();
                if target.is_none() {
                    self.report_span(
                        return_stmt.return_span,
                        "return-outside-method",
                        "return outside method".to_owned(),
                    );
                }
                if let Some(value) = &return_stmt.value {
                    let expected = target.map(|(t, _, _)| t);
                    let actual = self.infer_expr_with_expected(value, expected);
                    if let Some((expected, constrain, in_lambda)) = target {
                        if constrain && !ty::is_void(expected) {
                            self.constrain(actual, expected, false, 0);
                        }
                        self.check_return(
                            return_stmt.return_span,
                            Some((value, actual)),
                            expected,
                            in_lambda,
                        );
                    }
                } else if let Some((expected, _, in_lambda)) = target {
                    self.check_return(return_stmt.return_span, None, expected, in_lambda);
                }
            }
            Stmt::Throw(throw_stmt) => {
                let actual = self.infer_expr(&throw_stmt.expr, None);
                self.check_throw(&throw_stmt.expr, actual);
                let precise_rethrow = matches!(
                    &throw_stmt.expr,
                    Expr::Ident(ident) if self.catch_names.iter().any(|name| name == &ident.name)
                );
                if !precise_rethrow {
                    self.throw_records.push((
                        throw_stmt.throw_span.start(),
                        throw_stmt.span().end(),
                        actual,
                    ));
                }
            }
            Stmt::Synchronized(sync_stmt) => {
                let lock_ty = self.infer_expr(&sync_stmt.lock, None);
                self.check_synchronized(&sync_stmt.lock, lock_ty);
                self.walk_block(&sync_stmt.body);
            }
            Stmt::Try(try_stmt) => self.walk_try(try_stmt),
            Stmt::Yield(yield_stmt) => {
                if self.switch_yields.is_empty() {
                    self.report_span(
                        yield_stmt.yield_span,
                        "yield-outside-switch",
                        "yield outside of switch expression".to_owned(),
                    );
                }
                let expected = self.yield_targets.last().copied().flatten().or_else(|| {
                    self.switch_yields
                        .last()
                        .and_then(|list| list.first().copied())
                });
                let ty_id = self.infer_expr_with_expected(&yield_stmt.value, expected);
                if let Some(list) = self.switch_yields.last_mut() {
                    list.push(ty_id);
                }
            }
            Stmt::ClassDecl(decl) => self.walk_local_class_decl(decl),
        }
    }

    fn walk_try(&mut self, try_stmt: &TryStmt) {
        match try_stmt {
            TryStmt::Basic {
                try_span,
                block,
                catches,
                finally_block,
                ..
            } => {
                if catches.is_empty() && finally_block.is_none() {
                    self.report_span(
                        *try_span,
                        "try-without-catch",
                        "'try' without 'catch', 'finally' or resource declarations".to_owned(),
                    );
                }
                self.walk_block(block);
                for catch in catches {
                    self.walk_catch(catch);
                }
                if let Some((_, finally)) = finally_block {
                    self.walk_block(finally);
                }
            }
            TryStmt::TryWithResources {
                resources,
                block,
                catches,
                finally_block,
                ..
            } => {
                let end = try_stmt.span().end();
                self.push_scope(end);
                for resource in resources {
                    match resource {
                        java_lang::ast::TryResource::Decl(decl) => {
                            let mut decl = decl.clone();
                            if !decl
                                .modifiers
                                .iter()
                                .any(|m| matches!(m, Modifier::Final(_)))
                            {
                                decl.modifiers.push(Modifier::Final(decl.span()));
                            }
                            self.walk_local_decl(&decl, false);
                        }
                        java_lang::ast::TryResource::VarRef(ident) => {
                            let _ = self.lookup_local(&ident.name);
                        }
                    }
                }
                self.walk_block(block);
                self.pop_scope();
                for catch in catches {
                    self.walk_catch(catch);
                }
                if let Some((_, finally)) = finally_block {
                    self.walk_block(finally);
                }
            }
        }
    }

    fn walk_catch(&mut self, catch: &java_lang::ast::CatchClause) {
        let ctx = self.parse_ctx();
        let vars = self.current_type_vars();
        let end = catch.block.brace_span.1.end();
        self.push_scope(end);
        self.walk_modifiers(&catch.param.modifiers);
        let mut types_list = Vec::new();
        for ast_ty in &catch.param.ty.types {
            types_list.push(self.ast_type_ctx(ast_ty, &ctx, &vars));
        }
        let catch_ty = if types_list.len() == 1 {
            types_list[0]
        } else if types_list.is_empty() {
            ty::unknown()
        } else {
            ty::intern(ty::Ty::Intersection(types_list))
        };
        let pushed_catch = if let Some(name) = &catch.param.name {
            let owner = self.current_class_name();
            let is_final = catch
                .param
                .modifiers
                .iter()
                .any(|m| matches!(m, java_lang::ast::Modifier::Final(_)));
            self.declare_local_ident_opts(
                name,
                catch_ty,
                catch.catch_span.start(),
                end,
                &owner,
                is_final,
                true,
            );
            self.catch_names.push(name.name.clone());
            true
        } else {
            false
        };
        self.walk_block(&catch.block);
        if pushed_catch {
            self.catch_names.pop();
        }
        self.pop_scope();
    }

    fn walk_local_decl(&mut self, decl: &LocalVarDeclStmt, _implicit: bool) {
        self.walk_modifiers(&decl.modifiers);
        self.check_annotations(&decl.modifiers, "LOCAL_VARIABLE");
        let ctx = self.parse_ctx();
        let vars = self.current_type_vars();
        let lombok_val = self.lombok
            && matches!(
                &decl.ty,
                LocalVarType::Type(Type::Reference(ReferenceType::ClassOrInterfaceType(class)))
                    if class.path.segments.len() == 1
                        && class.path.segments[0].args.is_none()
                        && crate::lombok::is_lombok_var(&class.path.segments[0].ident.name)
            );
        let is_var = matches!(decl.ty, LocalVarType::Var(_)) || lombok_val;
        let explicit_base = match &decl.ty {
            LocalVarType::Type(_) if lombok_val => None,
            LocalVarType::Type(ast) => {
                if matches!(ast, Type::Void(_)) {
                    self.report_span(ast.span(), "void-type", "unexpected type: void".to_owned());
                }
                self.check_type_ast(ast);
                Some(self.ast_type_ctx(ast, &ctx, &vars))
            }
            LocalVarType::Var(_) => None,
        };
        let scope_end = self.scopes.last().map(|s| s.end).unwrap_or(usize::MAX);
        for declarator in &decl.declarators {
            let Some(name) = &declarator.name else {
                continue;
            };
            let mut dims_target = explicit_base;
            if let Some(mut t) = dims_target {
                for _ in 0..declarator.dims.len() {
                    t = ty::array(t);
                }
                dims_target = Some(t);
            }
            let expected = dims_target;
            let init_ty = declarator.initializer.as_ref().map(|init| {
                let inferred =
                    self.infer_expr_with_expected(init, expected.filter(|_| !is_var || true));
                if is_var {
                    let mut t = inferred;
                    for _ in 0..declarator.dims.len() {
                        t = ty::array(t);
                    }
                    t
                } else {
                    inferred
                }
            });
            if let Some(init) = &declarator.initializer {
                if is_var {
                    self.check_var_initializer(decl, init, init_ty.unwrap_or_else(ty::unknown));
                } else if let Some(expected) = expected {
                    self.check_initializer_with_name(
                        init,
                        init_ty.unwrap_or_else(ty::unknown),
                        expected,
                        Some(name.name.as_str()),
                    );
                }
            } else if is_var {
                self.report_span(
                    name.span(),
                    "var-no-initializer",
                    "cannot infer type for local variable".to_owned(),
                );
            }
            if is_var && decl.declarators.len() > 1 {
                self.report_span(
                    match &decl.ty {
                        LocalVarType::Var(span) => *span,
                        _ => name.span(),
                    },
                    "var-compound",
                    "'var' is not allowed in a compound declaration".to_owned(),
                );
            }
            let local_ty = if is_var {
                init_ty.unwrap_or_else(ty::unknown)
            } else {
                expected.unwrap_or_else(ty::unknown)
            };
            let owner = self.current_class_name();
            let is_final = Self::has_final(&decl.modifiers);
            self.declare_local_ident_opts(
                name,
                local_ty,
                name.span.start(),
                scope_end,
                &owner,
                is_final,
                declarator.initializer.is_some(),
            );
        }
    }

    fn walk_local_class_decl(&mut self, decl: &TypeDecl) {
        let name = match decl {
            TypeDecl::Class(c) => c.name.name.clone(),
            TypeDecl::Interface(i) => i.name.name.clone(),
            TypeDecl::Enum(e) => e.name.name.clone(),
            TypeDecl::Record(r) => r.name.name.clone(),
            _ => return,
        };
        self.counter += 1;
        let parent = self
            .classes
            .last()
            .map(|c| c.key.clone())
            .unwrap_or_default();
        let key = if parent.is_empty() {
            format!("{}${}${}", self.package, self.counter, name)
        } else {
            format!("{parent}${}${}", self.counter, name)
        };
        // Register a fresh document class so type resolution by local name works.
        self.register_local_class(decl, &key);
        if let Some(frame) = self.scopes.last_mut() {
            frame.local_classes.push((name, key.clone()));
        }
        let info = self.class_info_for(&key);
        self.push_class(&key, &info.name.clone(), &info);
        match decl {
            TypeDecl::Class(c) => {
                self.walk_class_body(&c.body.declarations, &key, Some(&info), &info.type_params);
            }
            TypeDecl::Interface(i) => {
                for member in &i.body.members {
                    if let InterfaceMemberDecl::Method(method) = member {
                        self.walk_method(method, &info.name.clone());
                    }
                }
            }
            TypeDecl::Enum(e) => {
                self.walk_class_body(&e.body.members, &key, Some(&info), &info.type_params);
            }
            TypeDecl::Record(r) => {
                for member in &r.body.members {
                    match member {
                        RecordBodyDecl::Method(method) => {
                            self.walk_method(method, &info.name.clone())
                        }
                        RecordBodyDecl::Constructor(constructor) => {
                            self.walk_constructor(constructor, &key, &info, None)
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        self.pop_class();
    }

    fn register_local_class(&mut self, decl: &TypeDecl, key: &str) {
        let name = match decl {
            TypeDecl::Class(c) => c.name.name.clone(),
            TypeDecl::Interface(i) => i.name.name.clone(),
            TypeDecl::Enum(e) => e.name.name.clone(),
            TypeDecl::Record(r) => r.name.name.clone(),
            _ => return,
        };
        let kind = match decl {
            TypeDecl::Class(_) => SymbolKind::Class,
            TypeDecl::Interface(_) => SymbolKind::Interface,
            TypeDecl::Enum(_) => SymbolKind::Enum,
            TypeDecl::Record(_) => SymbolKind::Record,
            _ => SymbolKind::Class,
        };
        let (ns, ne) = match decl {
            TypeDecl::Class(c) => self.mapped(c.name.span.start(), c.name.span.end()),
            TypeDecl::Interface(i) => self.mapped(i.name.span.start(), i.name.span.end()),
            TypeDecl::Enum(e) => self.mapped(e.name.span.start(), e.name.span.end()),
            TypeDecl::Record(r) => self.mapped(r.name.span.start(), r.name.span.end()),
            _ => (0, 0),
        };
        let inner_nested = self.inner_class_names(decl);
        let placeholder = ClassInfo {
            key: key.to_owned(),
            name: name.clone(),
            package: self.package.clone(),
            kind,
            type_params: Vec::new(),
            superclass: None,
            interfaces: Vec::new(),
            members: Vec::new(),
            nested: HashMap::new(),
            inner_nested: inner_nested.clone(),
            source_uri: String::new(),
            origin: MemberOrigin::Doc,
            name_span: Some((ns, ne)),
            is_final: false,
            is_abstract: false,
            is_sealed: false,
            is_non_sealed: false,
            permits: Vec::new(),
        };
        self.universe
            .doc_classes
            .insert(key.to_owned(), std::sync::Arc::new(placeholder));
        self.universe_modified = true;
        // Fill its declaration using an enclosing context that includes the
        // local class itself and its outer classes.
        let enclosing_chain: Vec<String> = self
            .classes
            .iter()
            .rev()
            .map(|f| f.key.clone())
            .chain(std::iter::once(key.to_owned()))
            .collect();
        let mut local_classes: Vec<(String, String)> = self
            .scopes
            .iter()
            .flat_map(|scope| scope.local_classes.iter().cloned())
            .collect();
        local_classes.push((name.clone(), key.to_owned()));
        let ctx = self.parse_ctx_with(&enclosing_chain, &local_classes);
        let vars = self.current_type_vars();
        let (name2, type_params_decl, nested_names) = match decl {
            TypeDecl::Class(c) => (
                c.name.name.clone(),
                c.type_params.clone(),
                self.class_nested_names(&c.body.declarations),
            ),
            TypeDecl::Interface(i) => (
                i.name.name.clone(),
                i.type_params.clone(),
                self.interface_nested_names(&i.body.members),
            ),
            TypeDecl::Enum(e) => (
                e.name.name.clone(),
                None,
                self.class_nested_names(&e.body.members),
            ),
            TypeDecl::Record(r) => (
                r.name.name.clone(),
                r.type_params.clone(),
                self.record_nested_names(&r.body.members),
            ),
            _ => return,
        };
        let (type_params, scope) = self.parse_type_params(&type_params_decl, &ctx, &vars);
        let self_ty = ty::class(
            key,
            type_params.iter().map(|p| ty::var_type(p.var)).collect(),
        );
        let mut superclass = None;
        let mut interfaces = Vec::new();
        let mut members = Vec::new();
        match decl {
            TypeDecl::Class(c) => {
                if let Some(extends) = &c.extends_clause {
                    superclass = Some(self.ast_type_ctx(&extends.supertype, &ctx, &scope));
                }
                if let Some(implements) = &c.implements_clause {
                    for supertype in &implements.supertypes {
                        interfaces.push(self.ast_type_ctx(supertype, &ctx, &scope));
                    }
                }
                if superclass.is_none() && key != "java.lang.Object" {
                    superclass = Some(self.universe.resolve_class_type("Object", Vec::new(), &ctx));
                }
                members = self.collect_members(&c.body.declarations, key, self_ty, &scope, &ctx);
            }
            TypeDecl::Interface(i) => {
                if let Some(extends) = &i.extends_clause {
                    for supertype in &extends.supertypes {
                        interfaces.push(self.ast_type_ctx(supertype, &ctx, &scope));
                    }
                }
                for member in &i.body.members {
                    match member {
                        InterfaceMemberDecl::Field(field) => {
                            members.extend(self.collect_field(field, key, &ctx, &scope, true));
                        }
                        InterfaceMemberDecl::Method(method) => {
                            if let Some(info) =
                                self.collect_method(method, key, self_ty, &ctx, &scope, true)
                            {
                                members.push(info);
                            }
                        }
                        _ => {}
                    }
                }
            }
            TypeDecl::Enum(e) => {
                superclass = Some(ty::class("java.lang.Enum", vec![self_ty]));
                for constant in &e.body.constants {
                    let (s, en) = self.mapped(constant.name.span.start(), constant.name.span.end());
                    members.push(MemberInfo {
                        name: constant.name.name.clone(),
                        kind: SymbolKind::Field,
                        is_static: true,
                        is_final: true,
                        visibility: Visibility::Public,
                        is_abstract: false,
                        is_default: false,
                        is_deprecated: false,
                        is_varargs: false,
                        type_params: Vec::new(),
                        params: Vec::new(),
                        param_names: Vec::new(),
                        return_type: self_ty,
                        erased_sig: format!("{}()", constant.name.name),
                        name_span: Some((s, en)),
                        source_uri: String::new(),
                        origin: MemberOrigin::Doc,
                        owner_key: key.to_owned(),
                        throws: Vec::new(),
                    });
                }
                let array_self = ty::array(self_ty);
                members.push(self.synthetic_method(
                    "values",
                    array_self,
                    Vec::new(),
                    Vec::new(),
                    true,
                    key,
                ));
                members.push(self.synthetic_method(
                    "valueOf",
                    self_ty,
                    vec![ty::string_type()],
                    vec!["name".to_owned()],
                    true,
                    key,
                ));
                members.extend(self.collect_members(&e.body.members, key, self_ty, &scope, &ctx));
            }
            TypeDecl::Record(r) => {
                superclass = Some(self.universe.resolve_class_type("Record", Vec::new(), &ctx));
                if let Some(implements) = &r.implements_clause {
                    for supertype in &implements.supertypes {
                        interfaces.push(self.ast_type_ctx(supertype, &ctx, &scope));
                    }
                }
                let mut component_params = Vec::new();
                let mut component_names = Vec::new();
                for component in &r.components.components {
                    let (component_ty, name, annotations) = match component {
                        RecordComponent::Normal { ty, name, .. } => {
                            (self.ast_type_ctx(ty, &ctx, &scope), name, false)
                        }
                        RecordComponent::VarArgs { ty, name, .. } => {
                            (ty::array(self.ast_type_ctx(ty, &ctx, &scope)), name, true)
                        }
                    };
                    let (s, en) = self.mapped(name.span.start(), name.span.end());
                    members.push(MemberInfo {
                        name: name.name.clone(),
                        kind: SymbolKind::Field,
                        is_static: false,
                        is_final: true,
                        visibility: Visibility::Private,
                        is_abstract: false,
                        is_default: false,
                        is_deprecated: false,
                        is_varargs: annotations,
                        type_params: Vec::new(),
                        params: Vec::new(),
                        param_names: Vec::new(),
                        return_type: component_ty,
                        erased_sig: format!("{}()", name.name),
                        name_span: Some((s, en)),
                        source_uri: String::new(),
                        origin: MemberOrigin::Doc,
                        owner_key: key.to_owned(),
                        throws: Vec::new(),
                    });
                    members.push(MemberInfo {
                        name: name.name.clone(),
                        kind: SymbolKind::Method,
                        is_static: false,
                        is_final: false,
                        visibility: Visibility::Public,
                        is_abstract: false,
                        is_default: false,
                        is_deprecated: false,
                        is_varargs: annotations,
                        type_params: Vec::new(),
                        params: Vec::new(),
                        param_names: Vec::new(),
                        return_type: component_ty,
                        erased_sig: format!("{}()", name.name),
                        name_span: Some((s, en)),
                        source_uri: String::new(),
                        origin: MemberOrigin::Doc,
                        owner_key: key.to_owned(),
                        throws: Vec::new(),
                    });
                    component_params.push(component_ty);
                    component_names.push(name.name.clone());
                }
                let mut has_canonical = false;
                for member in &r.body.members {
                    match member {
                        RecordBodyDecl::Constructor(c) => {
                            if c.params.len() == component_params.len()
                                && c.params.iter().zip(component_params.iter()).all(
                                    |(param, component)| {
                                        let param_ty = match param {
                                            FormalParameter::Normal { ty, .. } => {
                                                self.ast_type_ctx(ty, &ctx, &scope)
                                            }
                                            FormalParameter::VarArgs { ty, .. } => {
                                                ty::array(self.ast_type_ctx(ty, &ctx, &scope))
                                            }
                                        };
                                        self.universe.is_subtype(param_ty, *component)
                                            && self.universe.is_subtype(*component, param_ty)
                                    },
                                )
                            {
                                has_canonical = true;
                            }
                        }
                        RecordBodyDecl::CompactConstructor(_) => has_canonical = true,
                        _ => {}
                    }
                }
                if !has_canonical {
                    members.push(self.synthetic_constructor(
                        &name2,
                        key,
                        self_ty,
                        component_params,
                        component_names,
                    ));
                }
                members.extend(self.collect_record_members(
                    &r.body.members,
                    key,
                    self_ty,
                    &ctx,
                    &scope,
                ));
            }
            _ => {}
        }
        if kind == SymbolKind::Class && !members.iter().any(|member| member.is_constructor()) {
            members.push(self.synthetic_constructor(&name2, key, self_ty, Vec::new(), Vec::new()));
        }
        let mut nested = HashMap::new();
        for nested_name in nested_names {
            nested.insert(nested_name.clone(), self.class_key(&nested_name, Some(key)));
        }
        let info = ClassInfo {
            key: key.to_owned(),
            name: name2,
            package: self.package.clone(),
            kind,
            type_params,
            superclass,
            interfaces,
            members,
            nested,
            inner_nested: inner_nested.clone(),
            source_uri: String::new(),
            origin: MemberOrigin::Doc,
            name_span: Some((ns, ne)),
            is_final: false,
            is_abstract: false,
            is_sealed: false,
            is_non_sealed: false,
            permits: Vec::new(),
        };
        let info = std::sync::Arc::new(info);
        self.universe
            .doc_classes
            .insert(key.to_owned(), Arc::clone(&info));
        self.captured_classes.push((key.to_owned(), info));
        self.universe_modified = true;
    }

    fn add_anonymous_class(
        &mut self,
        key: &str,
        body: &java_lang::ast::ClassBodyDeclList,
        base: TypeId,
    ) {
        self.counter += 1;
        let mut ctx = self.parse_ctx();
        if let Some(base_class) = ty::class_name(base) {
            ctx.enclosing.insert(0, base_class.to_string());
        }
        let vars = self.current_type_vars();
        let members = self.collect_members(&body.declarations, key, base, &vars, &ctx);
        let info = ClassInfo {
            key: key.to_owned(),
            name: key.rsplit('$').next().unwrap_or(key).to_owned(),
            package: self.package.clone(),
            kind: SymbolKind::Class,
            type_params: Vec::new(),
            superclass: Some(base),
            interfaces: Vec::new(),
            members,
            nested: HashMap::new(),
            inner_nested: HashSet::new(),
            source_uri: String::new(),
            origin: MemberOrigin::Doc,
            name_span: None,
            is_final: false,
            is_abstract: false,
            is_sealed: false,
            is_non_sealed: false,
            permits: Vec::new(),
        };
        let _ = ctx;
        let info = std::sync::Arc::new(info);
        self.universe
            .doc_classes
            .insert(key.to_owned(), Arc::clone(&info));
        self.captured_classes.push((key.to_owned(), info));
        self.universe_modified = true;
    }

    // ---------------------------------------------------------------------
    // Variables and expressions

    fn lookup_local(&self, name: &str) -> Option<&Binding> {
        for scope in self.scopes.iter().rev() {
            if let Some(binding) = scope.vars.get(name) {
                return Some(binding);
            }
        }
        None
    }

    fn iterable_element_type(&mut self, iterable: TypeId) -> TypeId {
        if let Some(element) = ty::array_element(iterable) {
            return element;
        }
        let members = self.universe.find_members(iterable, "iterator");
        if let Some(method) = members.into_iter().find(|m| m.member.is_method()) {
            let ret = method.return_type();
            let next = self.universe.find_members(ret, "next");
            if let Some(next) = next.into_iter().find(|m| m.member.is_method()) {
                return next.return_type();
            }
        }
        // Enhanced for over an Iterable: look at Iterable<T> supertype.
        if let Some(iterable_class) = ty::class_of(iterable) {
            let info = self.universe.class_info(&iterable_class.name);
            if let Some(info) = info {
                for interface in &info.interfaces {
                    let subst = info.type_vars_subst(&iterable_class.args);
                    let resolved = ty::substitute(*interface, &subst);
                    if let Some(class_ty) = ty::class_of(resolved)
                        && class_ty.name.ends_with("Iterable")
                        && let Some(&first) = class_ty.args.first()
                    {
                        return first;
                    }
                }
            }
        }
        ty::unknown()
    }

    fn lookup_value(&mut self, name: &str, span: (usize, usize)) -> Option<TypeId> {
        if let Some(binding) = self.lookup_local(name).cloned() {
            self.note_local_capture(name, &binding);
            return Some(binding.ty);
        }
        // Fields of the current and enclosing classes. An inaccessible
        // inherited field does not hide an accessible field of an enclosing
        // class in a different package.
        let classes: Vec<TypeId> = self.classes.iter().rev().map(|f| f.self_ty).collect();
        let mut inaccessible: Option<(ResolvedMember, TypeId)> = None;
        for self_ty in classes {
            let members = self.universe.find_members(self_ty, name);
            let Some(field) = members.into_iter().find(|m| m.member.is_field()) else {
                continue;
            };
            let allowed = self.member_access_allowed(
                &field.owner_key,
                &field.owner_package,
                field
                    .owner_key
                    .rsplit('.')
                    .next()
                    .unwrap_or(&field.owner_key),
                field.member.visibility,
                &field.member.name,
                None,
            );
            if allowed {
                self.check_unqualified_field_static(&field, java_lang::Span::new(span.0, span.1));
                self.check_resolved_field(
                    &field,
                    java_lang::Span::new(span.0, span.1),
                    Some(self_ty),
                    false,
                );
                self.record_field(name, span, &field);
                return Some(field.field_type());
            }
            if inaccessible.is_none() {
                inaccessible = Some((field, self_ty));
            }
        }
        if let Some((field, self_ty)) = inaccessible {
            self.check_resolved_field(
                &field,
                java_lang::Span::new(span.0, span.1),
                Some(self_ty),
                false,
            );
            self.record_field(name, span, &field);
            return Some(field.field_type());
        }
        // Static imports.
        if let Some(field) = self.static_import_field(name) {
            self.record_field(name, span, &field);
            return Some(field.field_type());
        }
        None
    }

    fn static_import_field(&mut self, name: &str) -> Option<ResolvedMember> {
        let imports = self.imports.clone();
        let ctx = self.parse_ctx();
        let mut wildcard_found = None;
        for import in imports.iter() {
            if !import.is_static {
                continue;
            }
            if !import.is_wildcard && import.simple_name != name {
                continue;
            }
            if import.is_wildcard && wildcard_found.is_some() {
                continue;
            }
            let owner = if import.is_wildcard {
                import
                    .path
                    .strip_suffix(".*")
                    .unwrap_or(&import.path)
                    .to_owned()
            } else {
                import
                    .path
                    .strip_suffix(&format!(".{}", import.simple_name))
                    .map(str::to_owned)
                    .unwrap_or_else(|| import.path.clone())
            };
            let class_key = self.universe.resolve_class_key(&owner, &ctx);
            let class_ty = ty::class(&class_key, Vec::new());
            let field = self
                .universe
                .find_members(class_ty, name)
                .into_iter()
                .find(|m| m.member.is_field() && m.member.is_static);
            if let Some(field) = field {
                if import.is_wildcard {
                    wildcard_found = Some(field);
                } else {
                    return Some(field);
                }
            }
        }
        wildcard_found
    }

    fn static_import_methods(&mut self, name: &str) -> Vec<ResolvedMember> {
        let imports = self.imports.clone();
        let ctx = self.parse_ctx();
        let mut wildcard_result = Vec::new();
        let mut result = Vec::new();
        for import in imports.iter() {
            if !import.is_static {
                continue;
            }
            if !import.is_wildcard && import.simple_name != name {
                continue;
            }
            let owner = if import.is_wildcard {
                import
                    .path
                    .strip_suffix(".*")
                    .unwrap_or(&import.path)
                    .to_owned()
            } else {
                import
                    .path
                    .strip_suffix(&format!(".{}", import.simple_name))
                    .map(str::to_owned)
                    .unwrap_or_else(|| import.path.clone())
            };
            let class_key = self.universe.resolve_class_key(&owner, &ctx);
            let class_ty = ty::class(&class_key, Vec::new());
            let target = if import.is_wildcard {
                &mut wildcard_result
            } else {
                &mut result
            };
            for member in self.universe.find_members(class_ty, name) {
                if member.member.is_method() && member.member.is_static {
                    target.push(member);
                }
            }
        }
        if result.is_empty() {
            wildcard_result
        } else {
            result
        }
    }

    fn record_field(&mut self, name: &str, span: (usize, usize), field: &ResolvedMember) {
        if !self.record || self.synthetic(span.0, span.1) {
            return;
        }
        let (s, e) = self.mapped(span.0, span.1);
        let owner_name = field
            .owner_key
            .rsplit('.')
            .next()
            .unwrap_or(&field.owner_key)
            .to_owned();
        self.analysis.fields.push(FieldRecord {
            name: name.to_owned(),
            name_start: s,
            name_end: e,
            ty: field.field_type(),
            owner_key: field.owner_key.clone(),
            owner_name,
            owner_package: field.owner_package.clone(),
            origin: field.member.origin,
            source_uri: field.member.source_uri.clone(),
            decl_name_span: field.member.name_span,
            is_static: field.member.is_static,
            is_private: field.member.visibility.is_private(),
            is_final: field.member.is_final,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn record_synthetic_field(
        &mut self,
        name: &str,
        span: (usize, usize),
        ty_id: TypeId,
        owner_key: &str,
        owner_name: &str,
        owner_package: &str,
        origin: MemberOrigin,
    ) {
        if !self.record || self.synthetic(span.0, span.1) {
            return;
        }
        let (s, e) = self.mapped(span.0, span.1);
        self.analysis.fields.push(FieldRecord {
            name: name.to_owned(),
            name_start: s,
            name_end: e,
            ty: ty_id,
            owner_key: owner_key.to_owned(),
            owner_name: owner_name.to_owned(),
            owner_package: owner_package.to_owned(),
            origin,
            source_uri: String::new(),
            decl_name_span: None,
            is_static: false,
            is_private: false,
            is_final: false,
        });
    }

    fn record_expr(&mut self, span: java_lang::Span, ty_id: TypeId, is_type: bool) {
        if !self.record || self.synthetic(span.start(), span.end()) {
            return;
        }
        let (s, e) = self.mapped(span.start(), span.end());
        self.analysis.exprs.push(ExprTypeRecord {
            start: s,
            end: e,
            ty: ty_id,
            is_type,
            static_context: self.in_static || self.in_explicit_ctor_args,
        });
    }

    fn expr_type_name(&mut self, expr: &Expr) -> Option<String> {
        match expr {
            Expr::Ident(ident) => {
                if self.lookup_local(&ident.name).is_some() {
                    return None;
                }
                if self.lookup_field_silent(&ident.name).is_some() {
                    return None;
                }
                if self.type_var(&ident.name).is_some() {
                    return None;
                }
                let ctx = self.parse_ctx();
                let key = self.universe.resolve_class_key(&ident.name, &ctx);
                if self.universe.class_exists(&key) {
                    // A static-imported field obscures a same-named class in
                    // expression position (`UTF_8.name()`).
                    if self.static_import_field(&ident.name).is_some() {
                        return None;
                    }
                    Some(key)
                } else {
                    None
                }
            }
            Expr::FieldAccess(_) => {
                let prefix = self.type_path_of_expr(expr)?;
                let ctx = self.parse_ctx();
                let key = self.universe.resolve_class_key(&prefix, &ctx);
                if self.universe.class_exists(&key) {
                    Some(key)
                } else {
                    // Could be a nested type of a qualified name.
                    None
                }
            }
            _ => None,
        }
    }

    fn type_path_of_expr(&self, expr: &Expr) -> Option<String> {
        match expr {
            Expr::Ident(ident) => Some(ident.name.clone()),
            Expr::FieldAccess(access) => {
                let prefix = self.type_path_of_expr(&access.target)?;
                Some(format!("{prefix}.{}", access.field.name))
            }
            _ => None,
        }
    }

    fn lookup_field_silent(&mut self, name: &str) -> Option<TypeId> {
        let classes: Vec<TypeId> = self.classes.iter().rev().map(|f| f.self_ty).collect();
        for self_ty in classes {
            let members = self.universe.find_members(self_ty, name);
            if let Some(field) = members.into_iter().find(|m| m.member.is_field()) {
                return Some(field.field_type());
            }
        }
        None
    }

    fn infer_expr(&mut self, expr: &Expr, expected: Option<TypeId>) -> TypeId {
        self.infer_expr_with_expected(expr, expected)
    }

    fn infer_expr_with_expected(&mut self, expr: &Expr, expected: Option<TypeId>) -> TypeId {
        if self.budget == 0 {
            return ty::unknown();
        }
        self.budget -= 1;
        let result = self.infer_expr_inner(expr, expected);
        self.record_expr(expr.span(), result, false);
        result
    }

    fn infer_expr_inner(&mut self, expr: &Expr, expected: Option<TypeId>) -> TypeId {
        match expr {
            Expr::Literal(lit) => match lit {
                java_lang::ast::Lit::Str(_) => ty::string_type(),
                java_lang::ast::Lit::Bool(_) => ty::prim(Prim::Boolean),
                java_lang::ast::Lit::Char(_) => ty::prim(Prim::Char),
                java_lang::ast::Lit::Int(int) => {
                    if int.value.ends_with(['l', 'L']) {
                        ty::prim(Prim::Long)
                    } else {
                        ty::prim(Prim::Int)
                    }
                }
                java_lang::ast::Lit::Float(float) => {
                    if float.value.ends_with(['f', 'F']) {
                        ty::prim(Prim::Float)
                    } else {
                        ty::prim(Prim::Double)
                    }
                }
                java_lang::ast::Lit::Null(_) => ty::null_type(),
            },
            Expr::Ident(ident) => {
                let span = (ident.span.start(), ident.span.end());
                if let Some(ty_id) = self.lookup_value(&ident.name, span) {
                    return ty_id;
                }
                if let Some(key) = self.expr_type_name(expr) {
                    let class_ty = ty::class(&key, Vec::new());
                    self.record_expr(ident.span, class_ty, true);
                    return class_ty;
                }
                self.check_unresolved_ident(ident);
                ty::unknown()
            }
            Expr::This(span) => {
                self.check_this_or_super(*span, "this");
                self.current_self_ty()
            }
            Expr::Super(span) => {
                self.check_this_or_super(*span, "super");
                let self_ty = self.current_self_ty();
                if let Some(class_ty) = ty::class_of(self_ty)
                    && let Some(info) = self.universe.class_info(&class_ty.name)
                {
                    let subst = info.type_vars_subst(&class_ty.args);
                    if let Some(superclass) = info.superclass {
                        return ty::substitute(superclass, &subst);
                    }
                }
                ty::unknown()
            }
            Expr::Paren { expr, .. } => self.infer_expr_with_expected(expr, expected),
            Expr::ClassLit { type_expr, .. } => {
                self.check_class_literal(type_expr);
                let ctx = self.parse_ctx();
                let vars = self.current_type_vars();
                let inner = self.ast_type_ctx(type_expr, &ctx, &vars);
                let boxed = if ty::is_primitive(inner) {
                    ty::boxed_type(inner).unwrap_or(inner)
                } else if ty::is_void(inner) {
                    ty::class("java.lang.Void", Vec::new())
                } else {
                    inner
                };
                ty::class("java.lang.Class", vec![boxed])
            }
            Expr::FieldAccess(access) => self.infer_field_access(access, expected),
            Expr::MethodCall(call) => self.infer_method_call(call, expected),
            Expr::ArrayAccess(access) => {
                let array_ty = self.infer_expr(&access.array, None);
                let index_ty = self.infer_expr(&access.index, Some(ty::prim(Prim::Int)));
                self.check_array_access(&access.array, array_ty);
                self.check_array_index(&access.index, index_ty);
                if let Some(element) = ty::array_element(array_ty) {
                    element
                } else {
                    ty::unknown()
                }
            }
            Expr::MethodRef(method_ref) => {
                let target = expected.unwrap_or_else(ty::unknown);
                self.adapt_method_ref(method_ref, target);
                target
            }
            Expr::ArrayNew(array) => self.infer_array_new(array),
            Expr::Cast(cast) => {
                self.check_type_ast(&cast.target_type);
                let target = self.ast_type(&cast.target_type);
                let expected = if expr_needs_cast_target(&cast.expr) {
                    Some(target)
                } else {
                    None
                };
                let source = self.infer_expr_with_expected(&cast.expr, expected);
                self.check_cast(cast, source, target);
                target
            }
            Expr::Binary(binary)
                if matches!(
                    binary.op.op,
                    java_lang::ast::BinOp::LAnd | java_lang::ast::BinOp::LOr
                ) =>
            {
                let _ = self.infer_condition(&Expr::Binary(binary.clone()));
                ty::prim(Prim::Boolean)
            }
            Expr::Binary(binary) => self.infer_binary(binary),
            Expr::Unary(unary) => self.infer_unary(unary),
            Expr::Instanceof(instanceof) => {
                let source = self.infer_expr(&instanceof.expr, None);
                match &instanceof.pattern {
                    java_lang::ast::InstanceofPattern::Type(ty_ast) => self.check_type_ast(ty_ast),
                    java_lang::ast::InstanceofPattern::Pattern(Pattern::TypePattern(tp)) => {
                        self.check_type_ast(&tp.ty)
                    }
                    java_lang::ast::InstanceofPattern::Pattern(Pattern::RecordPattern(rp)) => {
                        self.check_type_ast(&rp.record_type)
                    }
                    _ => {}
                }
                self.check_instanceof(instanceof, source);
                self.record_pattern_types(&instanceof.pattern);
                ty::prim(Prim::Boolean)
            }
            Expr::Assign(assign) => self.infer_assign(assign),
            Expr::Conditional(conditional) => self.infer_conditional(conditional, expected),
            Expr::Lambda(lambda) => {
                let target = expected.unwrap_or_else(ty::unknown);
                self.adapt_lambda(lambda, target);
                target
            }
            Expr::Switch(switch) => self.infer_switch_expr(switch, expected),
            Expr::NewClass(new_class) => self.infer_new_class(new_class, expected),
            Expr::ArrayInit(init) => {
                let expected_elem = expected.and_then(ty::array_element);
                let mut types = Vec::new();
                for element in &init.elements {
                    let ty_id = self.infer_expr_with_expected(element, expected_elem);
                    if let Some(expected_elem) = expected_elem {
                        self.check_initializer(element, ty_id, expected_elem);
                    }
                    types.push(ty_id);
                }
                if let Some(expected) = expected {
                    expected
                } else {
                    let element = self.universe.lub(&types);
                    ty::array(element)
                }
            }
        }
    }

    fn infer_field_access(
        &mut self,
        access: &java_lang::ast::FieldAccessExpr,
        _expected: Option<TypeId>,
    ) -> TypeId {
        if access.field.name == "this" {
            self.check_this_or_super(access.span(), "this");
            if let Some(key) = self.expr_type_name(&access.target) {
                let frame = self.classes.iter().rev().find(|frame| {
                    frame.key == key || frame.key.rsplit('.').next() == key.rsplit('.').next()
                });
                if let Some(frame) = frame {
                    let self_ty = frame.self_ty;
                    let key = frame.key.clone();
                    let name = frame.name.clone();
                    let package = self.package.clone();
                    self.record_synthetic_field(
                        "this",
                        (access.field.span.start(), access.field.span.end()),
                        self_ty,
                        &key,
                        &name,
                        &package,
                        MemberOrigin::Doc,
                    );
                    return self_ty;
                }
            }
            return self.infer_expr(&access.target, None);
        }
        if access.field.name == "super" {
            self.check_this_or_super(access.span(), "super");
            let base = self.infer_expr(&access.target, None);
            let is_interface = ty::class_of(base)
                .and_then(|class_ty| self.universe.class_info(&class_ty.name))
                .is_some_and(|info| info.kind == SymbolKind::Interface);
            let super_ty = if is_interface {
                base
            } else {
                self.super_type_of(base)
            };
            let (owner_key, owner_name) = ty::class_of(base)
                .map(|class_ty| {
                    (
                        class_ty.name.to_string(),
                        class_ty
                            .name
                            .rsplit('.')
                            .next()
                            .unwrap_or(&class_ty.name)
                            .to_owned(),
                    )
                })
                .unwrap_or_else(|| (String::new(), String::new()));
            let package = self.package.clone();
            self.record_synthetic_field(
                "super",
                (access.field.span.start(), access.field.span.end()),
                super_ty,
                &owner_key,
                &owner_name,
                &package,
                MemberOrigin::Doc,
            );
            return super_ty;
        }
        // Type-qualified static field access (including nested type paths).
        if let Some(key) = self.expr_type_name(&Expr::FieldAccess(access.clone())) {
            let class_ty = ty::class(&key, Vec::new());
            if let Some(field) = self
                .universe
                .find_members(class_ty, &access.field.name)
                .into_iter()
                .find(|m| m.member.is_field())
            {
                self.check_resolved_field(&field, access.field.span(), Some(class_ty), true);
                self.record_field(
                    &access.field.name,
                    (access.field.span.start(), access.field.span.end()),
                    &field,
                );
                return field.field_type();
            }
            self.record_expr(access.span(), class_ty, true);
            return class_ty;
        }
        if let Some(target_key) = self.expr_type_name(&access.target) {
            let class_ty = ty::class(&target_key, Vec::new());
            self.record_expr(access.target.span(), class_ty, true);
            if let Some(field) = self
                .universe
                .find_members(class_ty, &access.field.name)
                .into_iter()
                .find(|m| m.member.is_field())
            {
                self.check_resolved_field(&field, access.field.span(), Some(class_ty), true);
                self.record_field(
                    &access.field.name,
                    (access.field.span.start(), access.field.span.end()),
                    &field,
                );
                return field.field_type();
            }
            let unresolved_import = if let Expr::Ident(ident) = access.target.as_ref() {
                self.imports.iter().any(|import| {
                    !import.is_static
                        && !import.is_wildcard
                        && import.simple_name == ident.name
                        && crate::semantic::resolve_fqn_type(&import.path).is_none()
                        && {
                            let index = crate::builtins::builtins();
                            index.find_fqn(&import.path).is_none()
                                && index.find_external_fqn(&import.path).is_none()
                        }
                })
            } else {
                false
            };
            if !unresolved_import && self.receiver_is_known(class_ty) {
                self.report_span(
                    access.field.span(),
                    "unresolved-field",
                    format!("cannot find symbol: variable {}", access.field.name),
                );
            }
        }
        let receiver = self.infer_expr(&access.target, None);
        if access.field.name == "length" && ty::array_element(receiver).is_some() {
            let int_ty = ty::prim(Prim::Int);
            self.record_synthetic_field(
                "length",
                (access.field.span.start(), access.field.span.end()),
                int_ty,
                "",
                "",
                "",
                MemberOrigin::Builtin,
            );
            return int_ty;
        }
        if let Some(field) = self
            .universe
            .find_members(receiver, &access.field.name)
            .into_iter()
            .find(|m| m.member.is_field())
        {
            if ty::is_primitive(receiver) || ty::is_void(receiver) {
                self.check_dereference(&access.target, receiver);
            } else {
                self.check_resolved_field(&field, access.field.span(), Some(receiver), false);
            }
            self.record_field(
                &access.field.name,
                (access.field.span.start(), access.field.span.end()),
                &field,
            );
            return field.field_type();
        }
        if ty::is_primitive(receiver) || ty::is_void(receiver) {
            self.check_dereference(&access.target, receiver);
        } else {
            self.check_unresolved_field(
                &access.target,
                receiver,
                &access.field.name,
                access.field.span(),
            );
        }
        ty::unknown()
    }

    fn infer_array_new(&mut self, array: &java_lang::ast::ArrayNewExpr) -> TypeId {
        let ctx = self.parse_ctx();
        let vars = self.current_type_vars();
        self.check_type_ast(&array.elem_type);
        let base = self.ast_type_ctx(&array.elem_type, &ctx, &vars);
        self.check_generic_array_creation(&array.elem_type, base);
        let mut element = base;
        let dims = array.dim_exprs.len() + array.dims.len();
        let total = dims.max(1);
        for _ in 0..total {
            element = ty::array(element);
        }
        for dim in &array.dim_exprs {
            let dim_ty = self.infer_expr(&dim.expr, Some(ty::prim(Prim::Int)));
            self.check_array_index(&dim.expr, dim_ty);
        }
        if let Some(init) = &array.initializer {
            let elem_ty = ty::array_element(element).unwrap_or_else(ty::unknown);
            for expr in &init.elements {
                let value_ty = self.infer_expr_with_expected(expr, Some(elem_ty));
                self.check_initializer(expr, value_ty, elem_ty);
            }
        }
        element
    }

    fn infer_binary(&mut self, binary: &java_lang::ast::BinaryExpr) -> TypeId {
        use java_lang::ast::BinOp;
        let left = self.infer_expr(&binary.left, None);
        let right = self.infer_expr(&binary.right, None);
        self.check_binary(binary, left, right);
        match binary.op.op {
            BinOp::Eq
            | BinOp::Ne
            | BinOp::Lt
            | BinOp::Gt
            | BinOp::Le
            | BinOp::Ge
            | BinOp::LAnd
            | BinOp::LOr => ty::prim(Prim::Boolean),
            BinOp::Add => {
                if ty::class_name(left).is_some_and(|n| n.as_ref() == "java.lang.String")
                    || ty::class_name(right).is_some_and(|n| n.as_ref() == "java.lang.String")
                {
                    ty::string_type()
                } else {
                    self.numeric_binary_type(left, right)
                }
            }
            BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => {
                self.numeric_binary_type(left, right)
            }
            BinOp::And | BinOp::Or | BinOp::Xor => {
                if left == ty::prim(Prim::Boolean) && right == ty::prim(Prim::Boolean) {
                    ty::prim(Prim::Boolean)
                } else {
                    self.numeric_binary_type(left, right)
                }
            }
            BinOp::LShift | BinOp::RShift | BinOp::URShift => {
                let left_unboxed = self.unbox(left);
                if ty::prim_of(left_unboxed) == Some(Prim::Long) {
                    ty::prim(Prim::Long)
                } else {
                    ty::prim(Prim::Int)
                }
            }
        }
    }

    fn unbox(&self, ty_id: TypeId) -> TypeId {
        if ty::is_primitive(ty_id) {
            ty_id
        } else {
            ty::unboxed_type(ty_id).unwrap_or_else(|| ty::unknown())
        }
    }

    fn numeric_binary_type(&self, left: TypeId, right: TypeId) -> TypeId {
        let left_u = self.unbox(left);
        let right_u = self.unbox(right);
        if !ty::is_primitive(left_u) || !ty::is_primitive(right_u) {
            return ty::unknown();
        }
        self.universe.numeric_promotion(&[left_u, right_u])
    }

    fn infer_unary(&mut self, unary: &java_lang::ast::UnaryExpr) -> TypeId {
        let operand = self.infer_expr(&unary.expr, None);
        self.check_unary(unary, operand);
        if matches!(
            unary.op,
            java_lang::ast::UnaryOp::PreInc
                | java_lang::ast::UnaryOp::PostInc
                | java_lang::ast::UnaryOp::PreDec
                | java_lang::ast::UnaryOp::PostDec
        ) {
            self.note_inc_dec(&unary.expr);
        }
        match unary.op {
            java_lang::ast::UnaryOp::Not => ty::prim(Prim::Boolean),
            java_lang::ast::UnaryOp::Neg | java_lang::ast::UnaryOp::BitNot => {
                let unboxed = self.unbox(operand);
                match ty::prim_of(unboxed) {
                    Some(Prim::Byte) | Some(Prim::Short) | Some(Prim::Char) => ty::prim(Prim::Int),
                    Some(_) => unboxed,
                    None => ty::unknown(),
                }
            }
            _ => operand,
        }
    }

    fn infer_assign(&mut self, assign: &java_lang::ast::AssignExpr) -> TypeId {
        let target_ty = match &assign.target {
            AssignTarget::Ident(ident) => {
                let span = (ident.span.start(), ident.span.end());
                if let Some(binding) = self.lookup_local(&ident.name) {
                    binding.ty
                } else if let Some(ty_id) = self.lookup_value(&ident.name, span) {
                    ty_id
                } else if let Some(key) = self.expr_type_name(&Expr::Ident(ident.clone())) {
                    ty::class(&key, Vec::new())
                } else {
                    ty::unknown()
                }
            }
            AssignTarget::FieldAccess(access) => {
                self.infer_expr(&Expr::FieldAccess(access.clone()), None)
            }
            AssignTarget::ArrayAccess(access) => {
                self.infer_expr(&Expr::ArrayAccess(access.clone()), None)
            }
        };
        let value_ty = self.infer_expr_with_expected(&assign.value, Some(target_ty));
        self.check_assignment(assign, target_ty, value_ty);
        target_ty
    }

    fn infer_conditional(
        &mut self,
        conditional: &ConditionalExpr,
        expected: Option<TypeId>,
    ) -> TypeId {
        let flow = self.infer_condition(&conditional.cond);
        let then_scope_end = conditional.then_expr.span().end();
        let else_scope_end = conditional.else_expr.span().end();
        let then_ty = if flow.true_vars.is_empty() {
            self.infer_expr_with_expected(&conditional.then_expr, expected)
        } else {
            self.push_scope(then_scope_end);
            for (name, ty_id, span) in &flow.true_vars {
                self.add_local_record(
                    name,
                    *ty_id,
                    *span,
                    (span.0, then_scope_end),
                    &self.current_class_name(),
                );
            }
            let t = self.infer_expr_with_expected(&conditional.then_expr, expected);
            self.pop_scope();
            t
        };
        let else_ty = if flow.false_vars.is_empty() {
            self.infer_expr_with_expected(&conditional.else_expr, expected)
        } else {
            self.push_scope(else_scope_end);
            for (name, ty_id, span) in &flow.false_vars {
                self.add_local_record(
                    name,
                    *ty_id,
                    *span,
                    (span.0, else_scope_end),
                    &self.current_class_name(),
                );
            }
            let t = self.infer_expr_with_expected(&conditional.else_expr, expected);
            self.pop_scope();
            t
        };
        self.check_conditional(conditional, then_ty, else_ty, expected);
        if ty::is_null(then_ty) {
            return else_ty;
        }
        if ty::is_null(else_ty) {
            return then_ty;
        }
        if ty::is_primitive(then_ty) || ty::is_primitive(else_ty) {
            let then_u = self.unbox(then_ty);
            let else_u = self.unbox(else_ty);
            if ty::is_primitive(then_u) && ty::is_primitive(else_u) {
                if then_u == else_u {
                    return then_u;
                }
                if then_u == ty::prim(Prim::Boolean) || else_u == ty::prim(Prim::Boolean) {
                    return if then_ty == else_ty {
                        then_ty
                    } else {
                        ty::prim(Prim::Boolean)
                    };
                }
                let narrower = |narrow: TypeId, other: TypeId, expr: &Expr| -> Option<TypeId> {
                    let target = match ty::prim_of(narrow) {
                        Some(Prim::Byte) => Prim::Byte,
                        Some(Prim::Short) => Prim::Short,
                        Some(Prim::Char) => Prim::Char,
                        _ => return None,
                    };
                    if ty::prim_of(other) != Some(Prim::Int) {
                        return None;
                    }
                    let value = Engine::const_int_value(expr)?;
                    if Engine::fits_integral_target(value, target) {
                        Some(ty::prim(target))
                    } else {
                        None
                    }
                };
                let narrowed = narrower(then_u, else_u, &conditional.else_expr)
                    .or_else(|| narrower(else_u, then_u, &conditional.then_expr));
                let promoted =
                    narrowed.unwrap_or_else(|| self.universe.numeric_promotion(&[then_u, else_u]));
                if ty::is_primitive(then_ty) || ty::is_primitive(else_ty) {
                    return promoted;
                }
                return ty::boxed_type(promoted).unwrap_or(promoted);
            }
            let then_boxed = if ty::is_primitive(then_ty) {
                ty::boxed_type(then_ty).unwrap_or(then_ty)
            } else {
                then_ty
            };
            let else_boxed = if ty::is_primitive(else_ty) {
                ty::boxed_type(else_ty).unwrap_or(else_ty)
            } else {
                else_ty
            };
            if let Some(expected) = expected
                && self.constrain(then_boxed, expected, true, 0)
                && self.constrain(else_boxed, expected, true, 0)
            {
                return expected;
            }
            return self.universe.lub(&[then_boxed, else_boxed]);
        }
        if let Some(expected) = expected
            && self.constrain(then_ty, expected, true, 0)
            && self.constrain(else_ty, expected, true, 0)
        {
            return expected;
        }
        self.universe.lub(&[then_ty, else_ty])
    }

    fn infer_switch_expr(
        &mut self,
        switch: &java_lang::ast::SwitchExpr,
        expected: Option<TypeId>,
    ) -> TypeId {
        let selector_ty = self.infer_expr(&switch.selector, None);
        self.check_switch_selector(switch.span(), selector_ty);
        let mut switch_state = SwitchState::default();
        let mut results = Vec::new();
        for arm in &switch.cases {
            let (case, end, mut pattern_vars) = match arm {
                SwitchArm::Expr(case, _, body) => (case, body.span().end(), Vec::new()),
                SwitchArm::Block(case, _, block) => (case, block.brace_span.1.end(), Vec::new()),
                SwitchArm::Throw(case, _, body) => (case, body.span().end(), Vec::new()),
                SwitchArm::Colon(case, stmts) => (
                    case,
                    stmts
                        .last()
                        .map(|s| s.span().end())
                        .unwrap_or_else(|| case.span().end()),
                    Vec::new(),
                ),
            };
            self.process_switch_case_label(case, selector_ty, &mut switch_state);
            self.collect_case_patterns(case, &mut pattern_vars);
            self.push_scope(end);
            for (name, ty_id, span) in pattern_vars {
                self.add_local_record(
                    &name,
                    ty_id,
                    span,
                    (span.0, end),
                    &self.current_class_name(),
                );
            }
            match arm {
                SwitchArm::Expr(_, _, body) => {
                    results.push(self.infer_expr_with_expected(body, expected));
                }
                SwitchArm::Block(_, _, block) => {
                    self.switch_yields.push(Vec::new());
                    self.yield_targets.push(expected);
                    self.walk_block(block);
                    self.yield_targets.pop();
                    let yields = self.switch_yields.pop().unwrap_or_default();
                    results.extend(yields);
                }
                SwitchArm::Throw(_, _, body) => {
                    self.infer_expr(body, None);
                }
                SwitchArm::Colon(_, stmts) => {
                    self.switch_yields.push(Vec::new());
                    self.yield_targets.push(expected);
                    for stmt in stmts {
                        self.walk_stmt(stmt);
                    }
                    self.yield_targets.pop();
                    let yields = self.switch_yields.pop().unwrap_or_default();
                    results.extend(yields);
                }
            }
            self.pop_scope();
        }
        self.check_switch_expr_exhaustive(switch, selector_ty, &switch_state);
        if let Some(expected) = expected
            && !ty::is_void(expected)
            && ty::is_proper_type(expected)
        {
            let mut bad: Option<TypeId> = None;
            let mut all_ok = !results.is_empty();
            for &result in &results {
                if ty::is_unknown(result) || !ty::is_proper_type(result) {
                    continue;
                }
                let boxed_to_reference = ty::is_primitive(result) && !ty::is_primitive(expected);
                if self.is_assignable_value(None, result, expected) && !boxed_to_reference {
                    continue;
                }
                all_ok = false;
                if !self.is_assignable_value(None, result, expected) && bad.is_none() {
                    bad = Some(result);
                }
            }
            if let Some(actual) = bad {
                let message = self.conversion_message(actual, expected);
                self.report_span(switch.span(), "switch-result", message);
            } else if all_ok {
                return expected;
            }
        }
        self.universe.lub(&results)
    }

    // ---------------------------------------------------------------------
    // Patterns and flow scoping

    fn record_pattern_types(&mut self, pattern: &java_lang::ast::InstanceofPattern) {
        if let java_lang::ast::InstanceofPattern::Pattern(pattern) = pattern {
            let _ = self.pattern_bindings(pattern);
        }
    }

    fn pattern_bindings(&mut self, pattern: &Pattern) -> Vec<(String, TypeId, (usize, usize))> {
        let mut result = Vec::new();
        match pattern {
            Pattern::TypePattern(type_pattern) => {
                let ctx = self.parse_ctx();
                let vars = self.current_type_vars();
                let ty_id = self.ast_type_ctx(&type_pattern.ty, &ctx, &vars);
                if let Some(name) = &type_pattern.name {
                    result.push((
                        name.name.clone(),
                        ty_id,
                        (name.span.start(), name.span.end()),
                    ));
                }
            }
            Pattern::RecordPattern(record_pattern) => {
                let ctx = self.parse_ctx();
                let vars = self.current_type_vars();
                let record_ty = self.ast_type_ctx(&record_pattern.record_type, &ctx, &vars);
                let mut component_types = Vec::new();
                if let Some(class_ty) = ty::class_of(record_ty)
                    && let Some(info) = self.universe.class_info(&class_ty.name)
                {
                    let subst = info.type_vars_subst(&class_ty.args);
                    for member in &info.members {
                        if member.kind == SymbolKind::Field
                            && member.visibility == Visibility::Private
                        {
                            component_types.push(ty::substitute(member.return_type, &subst));
                        }
                    }
                }
                for (index, component) in record_pattern.components.iter().enumerate() {
                    match component {
                        Pattern::TypePattern(tp) => {
                            let ctx = self.parse_ctx();
                            let vars = self.current_type_vars();
                            let ty_id = self.ast_type_ctx(&tp.ty, &ctx, &vars);
                            if let Some(name) = &tp.name {
                                result.push((
                                    name.name.clone(),
                                    ty_id,
                                    (name.span.start(), name.span.end()),
                                ));
                            }
                        }
                        Pattern::Unnamed(_) => {}
                        Pattern::RecordPattern(_) => {
                            let nested = self.pattern_bindings(component);
                            result.extend(nested);
                        }
                    }
                    let _ = index;
                }
            }
            Pattern::Unnamed(_) => {}
        }
        result
    }

    fn collect_case_patterns(
        &mut self,
        case: &SwitchCase,
        out: &mut Vec<(String, TypeId, (usize, usize))>,
    ) {
        if let SwitchCase::CasePattern { pattern, guard, .. } = case {
            let bindings = self.pattern_bindings(pattern);
            let guard_span = guard
                .as_ref()
                .as_ref()
                .map(|g| g.expr.span())
                .unwrap_or_else(|| case.span());
            for (name, ty_id, span) in &bindings {
                self.push_scope(guard_span.end());
                self.add_local_record(
                    name,
                    *ty_id,
                    *span,
                    (span.0, guard_span.end()),
                    &self.current_class_name(),
                );
                self.pop_scope();
            }
            if let Some(guard) = guard.as_ref() {
                let end = guard.expr.span().end();
                self.push_scope(end);
                for (name, ty_id, span) in &bindings {
                    self.add_local_record(
                        name,
                        *ty_id,
                        *span,
                        (span.0, end),
                        &self.current_class_name(),
                    );
                }
                let guard_ty = self.infer_expr(&guard.expr, Some(ty::prim(Prim::Boolean)));
                self.check_condition(&guard.expr, guard_ty);
                self.pop_scope();
            }
            out.extend(bindings);
        }
    }

    fn infer_switch_case_constants(&mut self, case: &SwitchCase, selector_ty: TypeId) {
        if let SwitchCase::CaseValues { values, .. } = case {
            for value in values {
                if let Expr::Ident(ident) = value
                    && let Some(field) = self
                        .universe
                        .find_members(selector_ty, &ident.name)
                        .into_iter()
                        .find(|member| member.member.is_field())
                {
                    self.record_field(&ident.name, (ident.span.start(), ident.span.end()), &field);
                    continue;
                }
                self.infer_expr(value, None);
            }
        }
    }

    fn infer_condition(&mut self, expr: &Expr) -> Flow {
        match expr {
            Expr::Paren { expr, .. } => self.infer_condition(expr),
            Expr::Unary(unary) if matches!(unary.op, java_lang::ast::UnaryOp::Not) => {
                let inner = self.infer_condition(&unary.expr);
                self.infer_expr(&Expr::Unary(unary.clone()), None);
                Flow {
                    true_vars: inner.false_vars,
                    false_vars: inner.true_vars,
                }
            }
            Expr::Binary(binary) if matches!(binary.op.op, java_lang::ast::BinOp::LAnd) => {
                let left = self.infer_condition(&binary.left);
                let end = binary.right.span().end();
                let pushed = !left.true_vars.is_empty();
                if pushed {
                    self.push_scope(end);
                    let owner = self.current_class_name();
                    let mapped_vars: Vec<(String, TypeId, (usize, usize))> = left
                        .true_vars
                        .iter()
                        .map(|(name, ty_id, span)| {
                            let (s, e) = self.mapped(span.0, span.1);
                            (name.clone(), *ty_id, (s, e))
                        })
                        .collect();
                    for (name, ty_id, span) in mapped_vars {
                        self.add_local_record(
                            &name,
                            ty_id,
                            span,
                            (span.0, end.max(span.1)),
                            &owner,
                        );
                    }
                }
                let right = self.infer_condition(&binary.right);
                if pushed {
                    self.pop_scope();
                }
                let mut true_vars = left.true_vars;
                true_vars.extend(right.true_vars);
                Flow {
                    true_vars,
                    false_vars: Vec::new(),
                }
            }
            Expr::Binary(binary) if matches!(binary.op.op, java_lang::ast::BinOp::LOr) => {
                let left = self.infer_condition(&binary.left);
                let end = binary.right.span().end();
                let pushed = !left.false_vars.is_empty();
                if pushed {
                    self.push_scope(end);
                    let owner = self.current_class_name();
                    let mapped_vars: Vec<(String, TypeId, (usize, usize))> = left
                        .false_vars
                        .iter()
                        .map(|(name, ty_id, span)| {
                            let (s, e) = self.mapped(span.0, span.1);
                            (name.clone(), *ty_id, (s, e))
                        })
                        .collect();
                    for (name, ty_id, span) in mapped_vars {
                        self.add_local_record(
                            &name,
                            ty_id,
                            span,
                            (span.0, end.max(span.1)),
                            &owner,
                        );
                    }
                }
                let right = self.infer_condition(&binary.right);
                if pushed {
                    self.pop_scope();
                }
                let mut false_vars = left.false_vars;
                false_vars.extend(right.false_vars);
                Flow {
                    true_vars: Vec::new(),
                    false_vars,
                }
            }
            Expr::Instanceof(instanceof) => {
                let source = self.infer_expr(&instanceof.expr, None);
                match &instanceof.pattern {
                    java_lang::ast::InstanceofPattern::Type(ty_ast) => self.check_type_ast(ty_ast),
                    java_lang::ast::InstanceofPattern::Pattern(Pattern::TypePattern(tp)) => {
                        self.check_type_ast(&tp.ty)
                    }
                    java_lang::ast::InstanceofPattern::Pattern(Pattern::RecordPattern(rp)) => {
                        self.check_type_ast(&rp.record_type)
                    }
                    _ => {}
                }
                self.check_instanceof(instanceof, source);
                let true_vars = match &instanceof.pattern {
                    java_lang::ast::InstanceofPattern::Pattern(pattern) => {
                        self.pattern_bindings(pattern)
                    }
                    _ => Vec::new(),
                };
                Flow {
                    true_vars,
                    false_vars: Vec::new(),
                }
            }
            _ => {
                let ty_id = self.infer_expr(expr, Some(ty::prim(Prim::Boolean)));
                self.check_condition(expr, ty_id);
                Flow {
                    true_vars: Vec::new(),
                    false_vars: Vec::new(),
                }
            }
        }
    }

    // ---------------------------------------------------------------------
    // Method calls, constructors and generic inference

    fn infer_method_call(
        &mut self,
        call: &java_lang::ast::MethodCallExpr,
        expected: Option<TypeId>,
    ) -> TypeId {
        let (receiver_ty, receiver_is_type) = match &call.receiver {
            None => (self.current_self_ty(), false),
            Some(receiver) => {
                if let Some(key) = self.expr_type_name(receiver) {
                    let class_ty = ty::class(&key, Vec::new());
                    self.record_expr(receiver.span(), class_ty, true);
                    (class_ty, true)
                } else {
                    (self.infer_expr(receiver, None), false)
                }
            }
        };
        let explicit_args: Option<Vec<TypeId>> = call.type_args.as_ref().map(|args| {
            let ctx = self.parse_ctx();
            let vars = self.current_type_vars();
            args.args
                .iter()
                .map(|arg| self.ast_type_arg(arg, &ctx, &vars))
                .collect()
        });
        let mut candidates: Vec<ResolvedMember> = Vec::new();
        if receiver_is_type {
            for member in self.universe.find_members(receiver_ty, &call.method.name) {
                if member.member.is_method() && member.member.is_static {
                    candidates.push(member);
                }
            }
        } else {
            candidates.extend(
                self.universe
                    .find_members(receiver_ty, &call.method.name)
                    .into_iter()
                    .filter(|m| m.member.is_method()),
            );
            if call.receiver.is_none() {
                // Enclosing classes and static imports.
                for frame in self.classes.iter().rev().skip(1) {
                    candidates.extend(
                        self.universe
                            .find_members(frame.self_ty, &call.method.name)
                            .into_iter()
                            .filter(|m| m.member.is_method()),
                    );
                }
                candidates.extend(self.static_import_methods(&call.method.name));
            }
        }
        if candidates.is_empty() {
            // Still evaluate arguments for their local records.
            for arg in &call.args {
                self.infer_expr(arg, None);
            }
            if self.in_static && call.receiver.is_none() {
                // In static context an unqualified instance method of the
                // current class is reported below, but candidates may be empty
                // when only an instance method exists with a different name.
            }
            self.check_unresolved_call(call, receiver_ty, receiver_is_type);
            self.record_call(
                call,
                receiver_ty,
                receiver_is_type,
                None,
                Subst::new(),
                Vec::new(),
                ty::unknown(),
                Vec::new(),
            );
            return ty::unknown();
        }
        let expected_for_overload = if call.method.name == "getClass" && call.args.is_empty() {
            None
        } else {
            expected
        };
        let mut chosen = self.resolve_overload(
            &candidates,
            &call.args,
            explicit_args.as_deref(),
            expected_for_overload,
            None,
        );
        if chosen.is_none() && expected_for_overload.is_some() {
            chosen = self.resolve_overload(
                &candidates,
                &call.args,
                explicit_args.as_deref(),
                None,
                None,
            );
        }
        let Some(chosen) = chosen else {
            let mut arg_types = Vec::new();
            for arg in &call.args {
                arg_types.push(self.infer_expr(arg, None));
            }
            if self.record {
                self.diagnose_lambda_shape_failure(
                    &candidates,
                    &call.args,
                    explicit_args.as_deref(),
                );
            }
            if self.type_is_certain(receiver_ty) {
                self.check_call_applicability(
                    &call.method.name,
                    false,
                    call.method.span(),
                    &candidates,
                    &call.args,
                    &arg_types,
                    explicit_args.as_ref().map(|args| args.len()),
                );
            }
            return ty::unknown();
        };
        if let Some(type_args) = &call.type_args {
            for arg in &type_args.args {
                match arg {
                    TypeArgument::Type(inner) => self.check_type_ast(inner),
                    TypeArgument::Wildcard(w) => {
                        if let Some(bound) = &w.bound {
                            match bound {
                                WildcardBound::Extends(inner) | WildcardBound::Super(inner) => {
                                    self.check_type_ast(inner)
                                }
                            }
                        }
                    }
                }
            }
        }
        self.check_method_type_arguments(
            call.method.span(),
            &chosen.member,
            &chosen.method_subst,
            call.type_args.is_some(),
            &chosen.arg_types,
        );
        self.check_chosen_call(
            &chosen.member,
            call.method.span(),
            receiver_ty,
            receiver_is_type,
            call.receiver.is_none(),
        );
        let _return_uses_unconstrained_type_param = call.type_args.is_none()
            && chosen.member.member.type_params.iter().any(|param| {
                ty::contains_var(chosen.member.member.return_type, param.var)
                    && (call.args.is_empty()
                        || !chosen
                            .member
                            .member
                            .params
                            .iter()
                            .any(|&p| ty::contains_var(p, param.var)))
            });
        if call.type_args.is_none() && !chosen.member.member.type_params.is_empty() {
            self.saw_generic_call = true;
        }
        let arg_types: Vec<TypeId> = chosen.arg_types.clone();
        let mut result_ty = chosen.result_ty;
        if call.method.name == "getClass" && call.args.is_empty() {
            let erased = ty::erase(receiver_ty);
            result_ty = ty::class(
                "java.lang.Class",
                vec![ty::wildcard(ty::WildKind::Extends, Some(erased))],
            );
        }
        self.record_call(
            call,
            receiver_ty,
            receiver_is_type,
            Some(chosen.member),
            chosen.method_subst,
            chosen.final_params,
            result_ty,
            arg_types,
        );
        result_ty
    }

    /// Recovers the receiver of a qualified inner-class creation
    /// (`receiver.new Inner(...)`): the bundled parser drops the expression
    /// before `.new`, so scan the source immediately preceding `new`.
    fn qualified_new_receiver(&mut self, new_start: usize) -> Option<TypeId> {
        let prefix = self.source.get(..new_start)?.trim_end();
        let prefix = prefix.strip_suffix('.')?.trim_end();
        let bytes = prefix.as_bytes();
        let mut segments: Vec<String> = Vec::new();
        let mut end = bytes.len();
        loop {
            while end > 0 && bytes[end - 1].is_ascii_whitespace() {
                end -= 1;
            }
            let ident_end = end;
            while end > 0
                && (bytes[end - 1].is_ascii_alphanumeric() || matches!(bytes[end - 1], b'_' | b'$'))
            {
                end -= 1;
            }
            if end == ident_end {
                break;
            }
            let ident = std::str::from_utf8(&bytes[end..ident_end]).ok()?;
            if !ident
                .chars()
                .next()
                .is_some_and(|ch| ch.is_alphabetic() || ch == '_' || ch == '$')
            {
                return None;
            }
            segments.push(ident.to_owned());
            let mut before = end;
            while before > 0 && bytes[before - 1].is_ascii_whitespace() {
                before -= 1;
            }
            if before > 0 && bytes[before - 1] == b'.' {
                end = before - 1;
                continue;
            }
            break;
        }
        if segments.is_empty() {
            return None;
        }
        segments.reverse();
        let first = segments.first()?.clone();
        let mut current = if first == "this" {
            self.current_self_ty()
        } else if first == "super" {
            self.super_type_of(self.current_self_ty())
        } else {
            let span = (new_start, new_start);
            self.lookup_value(&first, span).or_else(|| {
                let ctx = self.parse_ctx();
                let key = self.universe.resolve_class_key(&first, &ctx);
                let info = self.universe.class_info(&key)?;
                if info.kind == SymbolKind::Class {
                    Some(ty::class(&key, Vec::new()))
                } else {
                    None
                }
            })?
        };
        for segment in segments.iter().skip(1) {
            if ty::is_unknown(current) {
                return None;
            }
            let member = self
                .universe
                .find_members(current, segment)
                .into_iter()
                .find(|m| m.member.is_field())?;
            current = member.field_type();
        }
        if ty::is_unknown(current) {
            None
        } else {
            Some(current)
        }
    }

    fn infer_new_class(&mut self, new_class: &NewClassExpr, expected: Option<TypeId>) -> TypeId {
        let ctx = self.parse_ctx();
        let vars = self.current_type_vars();
        let path = &new_class.class_type;
        let full = path
            .segments
            .iter()
            .map(|s| s.ident.name.as_str())
            .collect::<Vec<_>>()
            .join(".");
        let mut explicit_args: Vec<TypeId> = Vec::new();
        let mut diamond = false;
        for segment in &path.segments {
            if let Some(args) = &segment.args {
                if args.args.is_empty() {
                    diamond = true;
                } else {
                    explicit_args = args
                        .args
                        .iter()
                        .map(|arg| self.ast_type_arg(arg, &ctx, &vars))
                        .collect();
                }
            }
        }
        let constructor_explicit: Option<Vec<TypeId>> = new_class.type_args.as_ref().map(|args| {
            args.args
                .iter()
                .map(|arg| self.ast_type_arg(arg, &ctx, &vars))
                .collect()
        });
        let qualified_receiver = if path.segments.len() == 1 {
            self.qualified_new_receiver(new_class.new_span.start())
        } else {
            None
        };
        let class_key = if let Some(receiver) = qualified_receiver
            && let Some(outer_name) = ty::class_name(receiver)
        {
            let candidate = format!("{}.{}", outer_name, full);
            if self.universe.class_info(&candidate).is_some() {
                candidate
            } else {
                self.universe.resolve_class_key(&full, &ctx)
            }
        } else {
            self.universe.resolve_class_key(&full, &ctx)
        };
        let class_info = self.universe.class_info(&class_key);
        let mut class_args = explicit_args.clone();
        let mut diamond_fresh: Vec<TypeVarId> = Vec::new();
        let active_start = self.active_infer_vars.len();
        if diamond
            && let Some(info) = class_info.as_ref()
            && !info.type_params.is_empty()
        {
            let mut mapping = HashMap::new();
            for param in &info.type_params {
                let fresh = ty::new_inference_var(&param.name, Vec::new());
                diamond_fresh.push(fresh);
                self.active_infer_vars.push(fresh);
                mapping.insert(param.var, ty::var_type(fresh));
            }
            for param in &info.type_params {
                let bounds: Vec<TypeId> = param
                    .bounds
                    .iter()
                    .map(|&bound| ty::substitute(bound, &mapping))
                    .collect();
                if let ty::Ty::Var(var) = ty::get(mapping[&param.var]) {
                    ty::replace_var_bounds(var, bounds);
                }
            }
            class_args = info.type_params.iter().map(|p| mapping[&p.var]).collect();
        }
        let class_ty = ty::class(&class_key, class_args);
        if diamond
            && !diamond_fresh.is_empty()
            && let Some(expected) = expected
        {
            let _ = self.constrain(class_ty, expected, true, 0);
        }
        let ctor_candidates: Vec<ResolvedMember> = self
            .universe
            .find_members(
                class_ty,
                &class_info
                    .as_ref()
                    .map(|i| i.name.clone())
                    .unwrap_or_default(),
            )
            .into_iter()
            .filter(|m| m.member.is_constructor())
            .collect();
        let candidates = if ctor_candidates.is_empty() {
            self.all_constructors(&class_color_key(class_info.as_deref(), &class_ty))
        } else {
            ctor_candidates
        };
        let marks = self.marks();
        let expected_for_ctor = if diamond { expected } else { None };
        let mut chosen = self.resolve_overload(
            &candidates,
            &new_class.args,
            constructor_explicit.as_deref(),
            expected_for_ctor,
            None,
        );
        let mut resolved_class_ty = class_ty;
        if !diamond_fresh.is_empty() {
            let subst = self.resolve_own_vars(&diamond_fresh);
            if self.record {
                self.apply_subst_range(marks, &subst);
            }
            resolved_class_ty = ty::substitute(class_ty, &subst);
            if let Some(call) = &mut chosen {
                call.result_ty = ty::substitute(call.result_ty, &subst);
                call.arg_types = call
                    .arg_types
                    .iter()
                    .map(|&t| ty::substitute(t, &subst))
                    .collect();
                call.final_params = call
                    .final_params
                    .iter()
                    .map(|&t| ty::substitute(t, &subst))
                    .collect();
                call.member.substitute_class(&subst);
                for value in call.method_subst.values_mut() {
                    *value = ty::substitute(*value, &subst);
                }
            }
            self.active_infer_vars.truncate(active_start);
        }
        let _ = explicit_args;
        let (chosen_member, _method_subst, _final_params, _return_ty, _arg_types): (
            Option<ResolvedCall>,
            Subst,
            Vec<TypeId>,
            TypeId,
            Vec<TypeId>,
        ) = if let Some(chosen) = chosen {
            (
                Some(chosen),
                Subst::new(),
                Vec::new(),
                resolved_class_ty,
                Vec::new(),
            )
        } else {
            (
                None,
                Subst::new(),
                Vec::new(),
                resolved_class_ty,
                Vec::new(),
            )
        };
        let (chosen_member, method_subst, final_params, return_ty, arg_types) =
            if let Some(chosen) = chosen_member {
                let anonymous_allowed = new_class.body.is_some()
                    && chosen.member.member.visibility != Visibility::Private;
                if !anonymous_allowed {
                    self.check_chosen_call(
                        &chosen.member,
                        new_class.class_type.last_ident().span(),
                        resolved_class_ty,
                        true,
                        false,
                    );
                }
                (
                    Some(chosen.member),
                    chosen.method_subst,
                    chosen.final_params,
                    chosen.result_ty,
                    chosen.arg_types,
                )
            } else {
                let mut arg_types = Vec::new();
                for arg in &new_class.args {
                    arg_types.push(self.infer_expr(arg, None));
                }
                if candidates.is_empty() {
                    self.check_unresolved_constructor(
                        new_class,
                        resolved_class_ty,
                        class_info.as_deref(),
                    );
                } else {
                    self.check_call_applicability(
                        &new_class.class_type.last_ident().name,
                        true,
                        new_class.class_type.last_ident().span(),
                        &candidates,
                        &new_class.args,
                        &arg_types,
                        constructor_explicit.as_ref().map(|args| args.len()),
                    );
                }
                (
                    None,
                    Subst::new(),
                    Vec::new(),
                    resolved_class_ty,
                    Vec::new(),
                )
            };
        let class_ty = resolved_class_ty;
        self.check_new_class_header(
            new_class,
            class_ty,
            class_info.as_deref(),
            qualified_receiver.is_some(),
        );
        let name_span = new_class.class_type.last_ident().span();
        if self.record && !self.synthetic(name_span.start(), name_span.end()) {
            let (s, e) = self.mapped(name_span.start(), name_span.end());
            let (ps, pe) = (new_class.paren_span.0.start(), new_class.paren_span.1.end());
            let (ps, pe) = self.mapped(ps, pe);
            let owner_name = class_info
                .as_ref()
                .map(|i| i.name.clone())
                .unwrap_or_else(|| full.rsplit('.').next().unwrap_or(&full).to_owned());
            let signature = if let Some(member) = &chosen_member {
                member_constructor_signature_stored(member, return_ty)
            } else {
                format!("{owner_name}()")
            };
            let (param_names, is_varargs, is_static, origin, source_uri, decl_span, owner_package) =
                if let Some(member) = &chosen_member {
                    (
                        member.member.param_names.clone(),
                        member.member.is_varargs,
                        false,
                        member.member.origin,
                        member.member.source_uri.clone(),
                        member.member.name_span,
                        class_info
                            .as_ref()
                            .map(|i| i.package.clone())
                            .unwrap_or_default(),
                    )
                } else {
                    (
                        Vec::new(),
                        false,
                        false,
                        MemberOrigin::Doc,
                        String::new(),
                        None,
                        class_info
                            .as_ref()
                            .map(|i| i.package.clone())
                            .unwrap_or_default(),
                    )
                };
            let checked_throws = self.checked_throws_for(chosen_member.as_ref(), &method_subst);
            let enclosing_lambda = self.enclosing_lambda_span();
            self.analysis.calls.push(CallRecord {
                name: owner_name.clone(),
                name_start: s,
                name_end: e,
                paren_start: ps,
                paren_end: pe,
                is_constructor: true,
                receiver_ty: class_ty,
                receiver_is_type: true,
                arg_types,
                chosen: chosen_member,
                method_subst,
                param_types: final_params.clone(),
                return_ty,
                signature,
                owner_key: class_key.clone(),
                owner_name,
                owner_package,
                origin,
                source_uri,
                decl_name_span: decl_span,
                param_names,
                is_varargs,
                is_static,
                signature_from_member_params: false,
                checked_throws,
                enclosing_lambda,
            });
        }
        if let Some(body) = &new_class.body {
            let parent = self
                .classes
                .last()
                .map(|c| c.key.clone())
                .unwrap_or_default();
            self.counter += 1;
            let anon_key = if parent.is_empty() {
                format!("${}$anon", self.counter)
            } else {
                format!("{parent}${}$anon", self.counter)
            };
            self.add_anonymous_class(&anon_key, body, class_ty);
            self.check_anonymous_class(&anon_key, new_class.span());
            let info = self.class_info_for(&anon_key);
            self.push_class(&anon_key, &info.name.clone(), &info);
            self.walk_class_body(
                &body.declarations,
                &anon_key,
                Some(&info),
                &info.type_params,
            );
            self.pop_class();
            return ty::class(&anon_key, Vec::new());
        }
        let _ = return_ty;
        class_ty
    }

    fn all_constructors(&mut self, class_key: &str) -> Vec<ResolvedMember> {
        let Some(info) = self.universe.class_info(class_key) else {
            return Vec::new();
        };
        let subst = Subst::new();
        info.members
            .iter()
            .filter(|m| m.is_constructor())
            .map(|member| {
                ResolvedMember::new(
                    member.clone(),
                    info.key.clone(),
                    info.package.clone(),
                    info.kind,
                    subst.clone(),
                )
            })
            .collect()
    }

    fn handle_explicit_constructor(
        &mut self,
        call: &java_lang::ast::ExplicitConstructorCall,
        owner_key: &str,
        info: &ClassInfo,
        owner_ty: TypeId,
    ) {
        let saved = self.in_explicit_ctor_args;
        self.in_explicit_ctor_args = true;
        self.handle_explicit_constructor_inner(call, owner_key, info, owner_ty);
        self.in_explicit_ctor_args = saved;
    }

    fn handle_explicit_constructor_inner(
        &mut self,
        call: &java_lang::ast::ExplicitConstructorCall,
        owner_key: &str,
        info: &ClassInfo,
        owner_ty: TypeId,
    ) {
        let (target_key, target_ty, name_span, paren_span, args, type_args) = match call {
            java_lang::ast::ExplicitConstructorCall::This {
                type_args,
                this_span,
                paren_span,
                args,
                ..
            } => (
                owner_key.to_owned(),
                owner_ty,
                *this_span,
                *paren_span,
                args,
                type_args,
            ),
            java_lang::ast::ExplicitConstructorCall::Super {
                type_args,
                super_span,
                paren_span,
                args,
                ..
            } => {
                let super_ty = info.superclass.unwrap_or_else(ty::root_object);
                let key = ty::class_name(super_ty)
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "java.lang.Object".to_owned());
                (key, super_ty, *super_span, *paren_span, args, type_args)
            }
            java_lang::ast::ExplicitConstructorCall::SuperFromExpr { target, args, .. } => {
                self.infer_expr(target, None);
                let _ = owner_key;
                let _ = info;
                let _ = owner_ty;
                self.resolve_constructor_call("java.lang.Object", args, None, false);
                return;
            }
        };
        let explicit: Option<Vec<TypeId>> = type_args.as_ref().map(|args| {
            let ctx = self.parse_ctx();
            let vars = self.current_type_vars();
            args.args
                .iter()
                .map(|arg| self.ast_type_arg(arg, &ctx, &vars))
                .collect()
        });
        let mut candidates: Vec<ResolvedMember> = ty::class_of(target_ty)
            .map(|class_ty| {
                let class_name = class_ty.name.rsplit('.').next().unwrap_or(&class_ty.name);
                self.universe
                    .find_members(target_ty, class_name)
                    .into_iter()
                    .filter(|member| member.member.is_constructor())
                    .collect()
            })
            .unwrap_or_default();
        if candidates.is_empty() {
            candidates = self.all_constructors(&target_key);
        }
        if candidates.is_empty() {
            for arg in args {
                self.infer_expr(arg, None);
            }
            return;
        }
        let chosen = self.resolve_overload(&candidates, args, explicit.as_deref(), None, None);
        let chosen = match chosen {
            Some(chosen) => Some(chosen),
            None => {
                for arg in args {
                    self.infer_expr(arg, None);
                }
                candidates
                    .iter()
                    .find(|candidate| {
                        candidate.member.params.len() == args.len()
                            || (candidate.member.is_varargs
                                && args.len() + 1 >= candidate.member.params.len())
                    })
                    .map(|candidate| ResolvedCall {
                        member: candidate.clone(),
                        method_subst: Subst::new(),
                        final_params: candidate.param_types(),
                        result_ty: candidate.return_type(),
                        arg_types: Vec::new(),
                    })
            }
        };
        let Some(chosen) = chosen else {
            return;
        };
        let raw_constructors = self.all_constructors(&target_key);
        let chosen = if let Some(raw) = raw_constructors
            .into_iter()
            .find(|raw| raw.member.erased_sig == chosen.member.member.erased_sig)
        {
            ResolvedCall {
                member: raw.clone(),
                final_params: raw.param_types(),
                ..chosen
            }
        } else {
            chosen
        };
        let receiver_ty = target_ty;
        let _ = receiver_ty;
        let arg_types = chosen.arg_types.clone();
        let return_ty = chosen.result_ty;
        let member = &chosen.member;
        let owner_name = member
            .owner_key
            .rsplit('.')
            .next()
            .unwrap_or(&member.owner_key)
            .to_owned();
        let (s, e) = self.mapped(name_span.start(), name_span.end());
        let (ps, pe) = self.mapped(paren_span.0.start(), paren_span.1.end());
        let signature = member_constructor_signature_stored(member, return_ty);
        if self.record && !self.synthetic(name_span.start(), name_span.end()) {
            let checked_throws = self.checked_throws_for(Some(member), &chosen.method_subst);
            let enclosing_lambda = self.enclosing_lambda_span();
            self.analysis.calls.push(CallRecord {
                name: owner_name.clone(),
                name_start: s,
                name_end: e,
                paren_start: ps,
                paren_end: pe,
                is_constructor: true,
                receiver_ty: target_ty,
                receiver_is_type: true,
                arg_types,
                chosen: Some(member.clone()),
                method_subst: chosen.method_subst.clone(),
                param_types: chosen.final_params.clone(),
                return_ty,
                signature,
                owner_key: member.owner_key.clone(),
                owner_name,
                owner_package: member.owner_package.clone(),
                origin: member.member.origin,
                source_uri: member.member.source_uri.clone(),
                decl_name_span: member.member.name_span,
                param_names: member.member.param_names.clone(),
                is_varargs: member.member.is_varargs,
                is_static: false,
                signature_from_member_params: false,
                checked_throws,
                enclosing_lambda,
            });
        }
    }

    fn resolve_constructor_call(
        &mut self,
        target_key: &str,
        args: &[Expr],
        explicit_args: Option<&[TypeId]>,
        record: bool,
    ) -> TypeId {
        let candidates = self.all_constructors(target_key);
        if candidates.is_empty() {
            for arg in args {
                self.infer_expr(arg, None);
            }
            return ty::class(target_key, Vec::new());
        }
        let chosen = self.resolve_overload(&candidates, args, explicit_args, None, None);
        if let Some(chosen) = chosen {
            if record {
                // explicit constructor invocations are not hovered by the tool
            }
            chosen.result_ty
        } else {
            for arg in args {
                self.infer_expr(arg, None);
            }
            ty::class(target_key, Vec::new())
        }
    }

    fn checked_throws_for(
        &mut self,
        chosen: Option<&ResolvedMember>,
        method_subst: &Subst,
    ) -> Vec<TypeId> {
        let Some(member) = chosen else {
            return Vec::new();
        };
        let generic = !member.member.type_params.is_empty();
        let mut out: Vec<TypeId> = Vec::new();
        for &thrown in &member.member.throws {
            let substituted =
                ty::substitute(ty::substitute(thrown, &member.class_subst), method_subst);
            if ty::is_unknown(substituted) {
                continue;
            }
            if generic
                && ty::class_name(substituted).is_some_and(|name| {
                    matches!(name.as_ref(), "java.lang.Throwable" | "java.lang.Exception")
                })
            {
                continue;
            }
            let Some(class_ty) = ty::class_of(substituted) else {
                continue;
            };
            if self.universe.class_info(&class_ty.name).is_none() {
                continue;
            }
            let throwable = ty::class("java.lang.Throwable", Vec::new());
            if !self.universe.is_subtype(substituted, throwable) {
                continue;
            }
            let runtime = ty::class("java.lang.RuntimeException", Vec::new());
            let error = ty::class("java.lang.Error", Vec::new());
            if self.universe.is_subtype(substituted, runtime)
                || self.universe.is_subtype(substituted, error)
            {
                continue;
            }
            if !out.contains(&substituted) {
                out.push(substituted);
            }
        }
        out
    }

    fn enclosing_lambda_span(&self) -> Option<(usize, usize)> {
        self.lambda_stack
            .last()
            .map(|span| self.mapped(span.start(), span.end()))
    }

    fn record_call(
        &mut self,
        call: &java_lang::ast::MethodCallExpr,
        receiver_ty: TypeId,
        receiver_is_type: bool,
        chosen: Option<ResolvedMember>,
        method_subst: Subst,
        final_params: Vec<TypeId>,
        return_ty: TypeId,
        arg_types: Vec<TypeId>,
    ) {
        if !self.record || self.synthetic(call.method.span.start(), call.method.span.end()) {
            return;
        }
        let (s, e) = self.mapped(call.method.span.start(), call.method.span.end());
        let (ps, pe) = self.mapped(call.paren_span.0.start(), call.paren_span.1.end());
        let (
            owner_key,
            owner_name,
            owner_package,
            origin,
            source_uri,
            decl_span,
            param_names,
            is_varargs,
            is_static,
        ) = if let Some(member) = &chosen {
            let owner_name = member
                .owner_key
                .rsplit('.')
                .next()
                .unwrap_or(&member.owner_key)
                .to_owned();
            (
                member.owner_key.clone(),
                owner_name,
                member.owner_package.clone(),
                member.member.origin,
                member.member.source_uri.clone(),
                member.member.name_span,
                member.member.param_names.clone(),
                member.member.is_varargs,
                member.member.is_static,
            )
        } else {
            (
                String::new(),
                String::new(),
                String::new(),
                MemberOrigin::Doc,
                String::new(),
                None,
                Vec::new(),
                false,
                false,
            )
        };
        let signature_from_member_params = chosen.as_ref().is_some_and(
            |_| matches!(ty::get(receiver_ty), ty::Ty::Var(var) if !ty::is_inference_var(var)),
        );
        let signature = if let Some(member) = &chosen {
            if signature_from_member_params {
                member_signature_with_params_stored(member, &member.member.params, return_ty)
            } else {
                member_signature_stored(member, return_ty)
            }
        } else {
            String::new()
        };
        let checked_throws = self.checked_throws_for(chosen.as_ref(), &method_subst);
        let enclosing_lambda = self.enclosing_lambda_span();
        self.analysis.calls.push(CallRecord {
            name: call.method.name.clone(),
            name_start: s,
            name_end: e,
            paren_start: ps,
            paren_end: pe,
            is_constructor: false,
            receiver_ty,
            receiver_is_type,
            arg_types,
            chosen,
            method_subst,
            param_types: final_params,
            return_ty,
            signature,
            owner_key,
            owner_name,
            owner_package,
            origin,
            source_uri,
            decl_name_span: decl_span,
            param_names,
            is_varargs,
            is_static,
            signature_from_member_params,
            checked_throws,
            enclosing_lambda,
        });
    }
}

#[derive(Clone, Copy)]
struct Marks {
    locals: usize,
    calls: usize,
    fields: usize,
    exprs: usize,
    diagnostics: usize,
}

impl Engine<'_> {
    fn marks(&self) -> Marks {
        Marks {
            locals: self.analysis.locals.len(),
            calls: self.analysis.calls.len(),
            fields: self.analysis.fields.len(),
            exprs: self.analysis.exprs.len(),
            diagnostics: self.analysis.diagnostics.len(),
        }
    }
    fn truncate_marks(&mut self, marks: Marks) {
        self.analysis.locals.truncate(marks.locals);
        self.analysis.calls.truncate(marks.calls);
        self.analysis.fields.truncate(marks.fields);
        self.analysis.exprs.truncate(marks.exprs);
        self.analysis.diagnostics.truncate(marks.diagnostics);
    }
    fn truncate_marks_keep_diagnostics(&mut self, marks: Marks) {
        self.analysis.locals.truncate(marks.locals);
        self.analysis.calls.truncate(marks.calls);
        self.analysis.fields.truncate(marks.fields);
        self.analysis.exprs.truncate(marks.exprs);
    }
    fn snapshot_bounds(&self) -> Vec<(TypeVarId, Vec<TypeId>, Vec<TypeId>)> {
        if self.active_infer_vars.is_empty() {
            return Vec::new();
        }
        self.active_infer_vars
            .iter()
            .map(|&id| {
                let data = ty::var_data(id);
                (id, data.bounds, data.lower)
            })
            .collect()
    }
    fn restore_bounds(&self, snapshot: &[(TypeVarId, Vec<TypeId>, Vec<TypeId>)]) {
        for (id, bounds, lower) in snapshot {
            ty::replace_var_bounds(*id, bounds.clone());
            ty::set_var_lower(*id, lower.clone());
        }
    }
    fn apply_subst_range(&mut self, marks: Marks, subst: &Subst) {
        if subst.is_empty() {
            return;
        }
        for local in &mut self.analysis.locals[marks.locals..] {
            let replaced = ty::substitute(local.ty, subst);
            if replaced != local.ty {
                local.ty = replaced;
                local.display = ty::render_type(replaced);
                local.detail = format!("{} {}", local.display, local.name);
            }
        }
        for field in &mut self.analysis.fields[marks.fields..] {
            field.ty = ty::substitute(field.ty, subst);
        }
        for expr in &mut self.analysis.exprs[marks.exprs..] {
            expr.ty = ty::substitute(expr.ty, subst);
        }
        for call in &mut self.analysis.calls[marks.calls..] {
            call.receiver_ty = ty::substitute(call.receiver_ty, subst);
            call.arg_types = call
                .arg_types
                .iter()
                .map(|&t| ty::substitute(t, subst))
                .collect();
            call.param_types = call
                .param_types
                .iter()
                .map(|&t| ty::substitute(t, subst))
                .collect();
            call.return_ty = ty::substitute(call.return_ty, subst);
            for v in call.method_subst.values_mut() {
                *v = ty::substitute(*v, subst);
            }
            if let Some(chosen) = &mut call.chosen {
                chosen.substitute_class(subst);
                call.signature = if chosen.member.is_constructor() {
                    member_constructor_signature_stored(chosen, call.return_ty)
                } else {
                    member_signature_stored(chosen, call.return_ty)
                };
                call.signature_from_member_params = false;
            }
        }
    }

    fn precompute_args(&mut self, args: &[Expr]) -> Vec<Option<TypeId>> {
        let mut result = vec![None; args.len()];
        let record = self.record;
        for (index, arg) in args.iter().enumerate() {
            if !can_preinfer(arg) {
                continue;
            }
            let marks = self.marks();
            let snapshot = self.snapshot_bounds();
            let active_start = self.active_infer_vars.len();
            let saved_sensitive = self.saw_generic_call;
            self.saw_generic_call = false;
            let saved_record = self.record;
            self.record = record;
            let arg_ty = self.infer_expr_with_expected(arg, None);
            let sensitive = self.saw_generic_call;
            self.saw_generic_call = saved_sensitive || sensitive;
            self.record = saved_record;
            self.restore_bounds(&snapshot);
            self.active_infer_vars.truncate(active_start);
            if sensitive || ty::is_unknown(arg_ty) {
                self.truncate_marks(marks);
            } else {
                if !record {
                    self.truncate_marks(marks);
                } else {
                    self.analysis.diagnostics.truncate(marks.diagnostics);
                }
                result[index] = Some(arg_ty);
            }
        }
        result
    }

    fn member_accessible(&mut self, member: &ResolvedMember) -> bool {
        match member.member.visibility {
            Visibility::Public => true,
            Visibility::Private => {
                let owner = member.member.owner_key.as_str();
                if owner.is_empty() {
                    return true;
                }
                let current = self.classes.last().map(|f| f.key.as_str()).unwrap_or("");
                if current == owner
                    || current.starts_with(&format!("{owner}."))
                    || current.starts_with(&format!("{owner}$"))
                    || owner.starts_with(&format!("{current}."))
                    || owner.starts_with(&format!("{current}$"))
                {
                    return true;
                }
                for frame in self.classes.iter().rev() {
                    let prefix = format!("{}.", frame.key);
                    if owner.starts_with(&prefix) && current.starts_with(&prefix) {
                        return true;
                    }
                    let prefix = format!("{}$", frame.key);
                    if owner.starts_with(&prefix) && current.starts_with(&prefix) {
                        return true;
                    }
                }
                false
            }
            Visibility::Package => member.owner_package == self.package,
            Visibility::Protected => {
                if member.owner_package == self.package {
                    return true;
                }
                let owner_ty = ty::class(&member.member.owner_key, Vec::new());
                self.classes
                    .iter()
                    .any(|frame| self.universe.is_subtype(frame.self_ty, owner_ty))
            }
        }
    }

    fn try_overloads(
        &mut self,
        candidates: &[ResolvedMember],
        args: &[Expr],
        explicit: Option<&[TypeId]>,
        expected: Option<TypeId>,
    ) -> Option<ResolvedCall> {
        let accessible: Vec<ResolvedMember> = candidates
            .iter()
            .filter(|candidate| self.member_accessible(candidate))
            .cloned()
            .collect();
        let candidates: &[ResolvedMember] = if accessible.is_empty() {
            candidates
        } else {
            &accessible
        };
        let want_record = self.record;
        let arity_candidates = candidates
            .iter()
            .filter(|candidate| {
                let varargs = candidate.member.is_varargs
                    && args.len() >= candidate.member.params.len().saturating_sub(1);
                self.arity_matches(candidate, args.len(), varargs)
            })
            .count();
        if arity_candidates == 1
            && let Some(candidate) = candidates.iter().find(|candidate| {
                let varargs = candidate.member.is_varargs
                    && args.len() >= candidate.member.params.len().saturating_sub(1);
                self.arity_matches(candidate, args.len(), varargs)
            })
        {
            for phase in 1..=3u8 {
                if let Some(explicit) = explicit
                    && explicit.len() != candidate.member.type_params.len()
                {
                    continue;
                }
                if !candidate.member.is_varargs && phase == 3 {
                    continue;
                }
                let varargs = candidate.member.is_varargs && phase == 3;
                if !self.arity_matches(candidate, args.len(), varargs) {
                    continue;
                }
                if let Some(call) = self.try_candidate(
                    candidate,
                    args,
                    None,
                    explicit,
                    expected,
                    varargs,
                    phase >= 2,
                    want_record,
                ) {
                    return Some(call);
                }
            }
            self.diagnose_failed_candidate(candidate, args, explicit, expected);
            return None;
        }
        let cached_args = if arity_candidates > 1 {
            self.precompute_args(args)
        } else {
            vec![None; args.len()]
        };
        for phase in 1..=3u8 {
            let mut applicable: Vec<ResolvedCall> = Vec::new();
            for candidate in candidates {
                if let Some(explicit) = explicit
                    && explicit.len() != candidate.member.type_params.len()
                {
                    continue;
                }
                if !candidate.member.is_varargs && phase == 3 {
                    continue;
                }
                let varargs = candidate.member.is_varargs && phase == 3;
                if !self.arity_matches(candidate, args.len(), varargs) {
                    continue;
                }
                if let Some(call) = self.try_candidate(
                    candidate,
                    args,
                    Some(&cached_args),
                    explicit,
                    expected,
                    varargs,
                    phase >= 2,
                    false,
                ) {
                    applicable.push(call);
                }
            }
            if applicable.is_empty() {
                continue;
            }
            if applicable.len() > 1
                && args
                    .iter()
                    .any(|arg| matches!(arg, Expr::Lambda(_) | Expr::MethodRef(_)))
            {
                let filtered: Vec<ResolvedCall> = applicable
                    .iter()
                    .filter(|call| {
                        args.iter()
                            .zip(call.final_params.iter())
                            .all(|(arg, param)| match arg {
                                Expr::Lambda(lambda) => self.lambda_fits_target(lambda, *param),
                                _ => true,
                            })
                    })
                    .cloned()
                    .collect();
                if !filtered.is_empty() && filtered.len() < applicable.len() {
                    applicable = filtered;
                }
            }
            let chosen = if applicable.len() > 1 {
                let varargs_phase = phase == 3;
                let mut maximal: Vec<ResolvedCall> = Vec::new();
                for (index, call) in applicable.iter().enumerate() {
                    let params = self.adjusted_param_types(&call.member, args.len(), varargs_phase);
                    let mut dominated = false;
                    for (other_index, other) in applicable.iter().enumerate() {
                        if index == other_index {
                            continue;
                        }
                        let other_params =
                            self.adjusted_param_types(&other.member, args.len(), varargs_phase);
                        let other_more = self.params_more_specific(&other_params, &params);
                        let self_more = self.params_more_specific(&params, &other_params);
                        if other_more && !self_more {
                            dominated = true;
                            break;
                        }
                    }
                    if !dominated {
                        maximal.push(call.clone());
                    }
                }
                if maximal.len() > 1 {
                    let mut unique: Vec<ResolvedCall> = Vec::new();
                    for call in maximal {
                        let params =
                            self.adjusted_param_types(&call.member, args.len(), varargs_phase);
                        let duplicate = unique.iter().any(|existing| {
                            let existing_params = self.adjusted_param_types(
                                &existing.member,
                                args.len(),
                                varargs_phase,
                            );
                            params.len() == existing_params.len()
                                && params
                                    .iter()
                                    .zip(existing_params.iter())
                                    .all(|(&a, &b)| ty::erase(a) == ty::erase(b))
                        });
                        if !duplicate {
                            unique.push(call);
                        }
                    }
                    if unique.len() > 1 {
                        let has_lambda = args
                            .iter()
                            .any(|arg| matches!(arg, Expr::Lambda(_) | Expr::MethodRef(_)));
                        let certain_args = applicable.first().is_some_and(|call| {
                            call.arg_types.iter().all(|&ty_id| {
                                !ty::is_unknown(ty_id)
                                    && !matches!(
                                        ty::get(ty_id),
                                        ty::Ty::Var(_) | ty::Ty::Wildcard { .. }
                                    )
                                    && self.type_is_certain(ty_id)
                            })
                        });
                        let certain_params = applicable.iter().all(|call| {
                            call.member.member.params.iter().all(|&param| {
                                !ty::is_unknown(param)
                                    && !matches!(
                                        ty::get(param),
                                        ty::Ty::Var(_) | ty::Ty::Wildcard { .. }
                                    )
                                    && self.type_is_certain(param)
                            })
                        });
                        if has_lambda || !certain_args || !certain_params {
                            Some(self.pick_most_specific(&applicable, args.len(), varargs_phase))
                        } else {
                            return None;
                        }
                    } else {
                        Some(unique.pop().unwrap_or_else(|| {
                            self.pick_most_specific(&applicable, args.len(), varargs_phase)
                        }))
                    }
                } else {
                    maximal.pop()
                }
                .unwrap_or_else(|| self.pick_most_specific(&applicable, args.len(), varargs_phase))
            } else {
                applicable[0].clone()
            };
            if !want_record {
                return Some(chosen);
            }
            let candidate = chosen.member.clone();
            let varargs = candidate.member.is_varargs && phase == 3;
            if let Some(call) = self.try_candidate(
                &candidate,
                args,
                Some(&cached_args),
                explicit,
                expected,
                varargs,
                phase >= 2,
                want_record,
            ) {
                return Some(call);
            }
            return Some(chosen);
        }
        None
    }
    fn resolve_overload(
        &mut self,
        candidates: &[ResolvedMember],
        args: &[Expr],
        explicit: Option<&[TypeId]>,
        expected: Option<TypeId>,
        _phase: Option<u8>,
    ) -> Option<ResolvedCall> {
        self.try_overloads(candidates, args, explicit, expected)
    }
    fn arity_matches(&self, candidate: &ResolvedMember, arg_count: usize, varargs: bool) -> bool {
        let count = candidate.member.params.len();
        if varargs {
            arg_count >= count.saturating_sub(1)
        } else {
            arg_count == count
        }
    }
    fn adjusted_param_types(
        &mut self,
        candidate: &ResolvedMember,
        arg_count: usize,
        varargs: bool,
    ) -> Vec<TypeId> {
        let params = candidate.param_types();
        if !varargs {
            return params;
        }
        let Some(&last) = params.last() else {
            return Vec::new();
        };
        let element = ty::array_element(last).unwrap_or(last);
        let mut result = params[..params.len().saturating_sub(1)].to_vec();
        while result.len() < arg_count {
            result.push(element);
        }
        result
    }
    fn pick_most_specific(
        &mut self,
        calls: &[ResolvedCall],
        arg_count: usize,
        varargs: bool,
    ) -> ResolvedCall {
        let mut best = calls[0].clone();
        for call in calls.iter().skip(1) {
            let a = self.adjusted_param_types(&call.member, arg_count, varargs);
            let b = self.adjusted_param_types(&best.member, arg_count, varargs);
            let a_better = self.params_more_specific(&a, &b);
            let b_better = self.params_more_specific(&b, &a);
            if a_better && !b_better {
                best = call.clone();
            } else if a_better == b_better
                && !call.member.member.is_varargs
                && best.member.member.is_varargs
            {
                best = call.clone();
            } else if a_better == b_better
                && !call.member.member.visibility.is_private()
                && best.member.member.visibility.is_private()
            {
                best = call.clone();
            } else if a_better == b_better
                && access_rank(call.member.member.visibility)
                    > access_rank(best.member.member.visibility)
            {
                best = call.clone();
            }
        }
        best
    }
    fn params_more_specific(&mut self, a: &[TypeId], b: &[TypeId]) -> bool {
        if a.len() != b.len() {
            return false;
        }
        for (&ta, &tb) in a.iter().zip(b.iter()) {
            let ta = ty::erase(specificity_type(ta));
            let tb = ty::erase(specificity_type(tb));
            if ta == tb {
                continue;
            }
            if self.primitive_specific(ta, tb) || self.universe.is_subtype(ta, tb) {
                continue;
            }
            return false;
        }
        true
    }
    fn primitive_specific(&self, a: TypeId, b: TypeId) -> bool {
        match (ty::prim_of(a), ty::prim_of(b)) {
            (Some(pa), Some(pb)) => pa.widens_to(pb),
            _ => false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn try_candidate(
        &mut self,
        candidate: &ResolvedMember,
        args: &[Expr],
        cached: Option<&[Option<TypeId>]>,
        explicit: Option<&[TypeId]>,
        expected: Option<TypeId>,
        varargs: bool,
        boxing: bool,
        record: bool,
    ) -> Option<ResolvedCall> {
        let marks = self.marks();
        let snapshot = self.snapshot_bounds();
        let active_start = self.active_infer_vars.len();
        let saved_record = self.record;
        self.record = record;
        let result = self.try_candidate_inner(
            candidate, args, cached, explicit, expected, varargs, boxing, record, marks,
        );
        if result.is_none() || !record {
            self.restore_bounds(&snapshot);
            if record && self.keep_candidate_diagnostics && result.is_none() {
                self.truncate_marks_keep_diagnostics(marks);
            } else {
                self.truncate_marks(marks);
            }
        }
        self.active_infer_vars.truncate(active_start);
        self.record = saved_record;
        result
    }

    fn diagnose_lambda_shape_failure(
        &mut self,
        candidates: &[ResolvedMember],
        args: &[Expr],
        explicit: Option<&[TypeId]>,
    ) {
        if !args.iter().any(|arg| matches!(arg, Expr::Lambda(_))) {
            return;
        }
        let mut arity_candidates: Vec<&ResolvedMember> = Vec::new();
        for candidate in candidates {
            if !self.member_accessible(candidate) {
                continue;
            }
            if let Some(values) = explicit
                && values.len() != candidate.member.type_params.len()
            {
                continue;
            }
            let varargs = candidate.member.is_varargs
                && args.len() >= candidate.member.params.len().saturating_sub(1);
            if self.arity_matches(candidate, args.len(), varargs) {
                arity_candidates.push(candidate);
            }
        }
        if arity_candidates.is_empty() {
            return;
        }
        let mut all_reject = true;
        for candidate in &arity_candidates {
            let params = candidate.param_types();
            let varargs = candidate.member.is_varargs
                && args.len() >= candidate.member.params.len().saturating_sub(1);
            let mut candidate_rejects = false;
            let mut known = true;
            for (index, arg) in args.iter().enumerate() {
                let Expr::Lambda(lambda) = arg else {
                    continue;
                };
                let formal = if varargs && index >= params.len().saturating_sub(1) {
                    params
                        .get(params.len().saturating_sub(1))
                        .and_then(|&p| ty::array_element(p))
                        .unwrap_or_else(ty::unknown)
                } else {
                    params.get(index).copied().unwrap_or_else(ty::unknown)
                };
                if ty::is_unknown(formal) {
                    continue;
                }
                let resolved = self.shallow_resolve(formal, 0);
                if self.functional_info(resolved).is_none() {
                    let known_class = ty::class_of(resolved).is_some_and(|class_ty| {
                        self.universe.class_info(&class_ty.name).is_some()
                            && self.universe.hierarchy_complete(&class_ty.name)
                    });
                    if known_class {
                        candidate_rejects = true;
                        continue;
                    }
                    known = false;
                    break;
                }
                let marks = self.marks();
                let saved_record = self.record;
                self.record = false;
                let fits = self.lambda_fits_target(lambda, resolved);
                self.record = saved_record;
                self.truncate_marks(marks);
                if !fits {
                    candidate_rejects = true;
                }
            }
            if !known || !candidate_rejects {
                all_reject = false;
                break;
            }
        }
        if all_reject {
            let candidate = arity_candidates[0];
            self.diagnose_failed_candidate(candidate, args, explicit, None);
        }
    }

    fn diagnose_failed_candidate(
        &mut self,
        candidate: &ResolvedMember,
        args: &[Expr],
        explicit: Option<&[TypeId]>,
        expected: Option<TypeId>,
    ) {
        if !self.record {
            return;
        }
        if !args
            .iter()
            .any(|arg| matches!(arg, Expr::Lambda(_) | Expr::MethodRef(_)))
        {
            return;
        }
        let varargs = candidate.member.is_varargs
            && args.len() >= candidate.member.params.len().saturating_sub(1);
        let saved_keep = self.keep_candidate_diagnostics;
        self.keep_candidate_diagnostics = true;
        let _ = self.try_candidate(
            candidate, args, None, explicit, expected, varargs, true, true,
        );
        self.keep_candidate_diagnostics = saved_keep;
    }

    #[allow(clippy::too_many_arguments)]
    fn try_candidate_inner(
        &mut self,
        candidate: &ResolvedMember,
        args: &[Expr],
        cached: Option<&[Option<TypeId>]>,
        explicit: Option<&[TypeId]>,
        expected: Option<TypeId>,
        varargs: bool,
        boxing: bool,
        record: bool,
        marks: Marks,
    ) -> Option<ResolvedCall> {
        let has_method_params = !candidate.member.type_params.is_empty() || explicit.is_some();
        let mut own_vars: Vec<TypeVarId> = Vec::new();
        let mut decl_map: HashMap<TypeVarId, TypeId> = HashMap::new();
        if has_method_params {
            for (index, param) in candidate.member.type_params.iter().enumerate() {
                let replacement = if let Some(explicit) = explicit {
                    explicit.get(index).copied()?
                } else {
                    let fresh = ty::new_inference_var(&param.name, Vec::new());
                    own_vars.push(fresh);
                    self.active_infer_vars.push(fresh);
                    ty::var_type(fresh)
                };
                decl_map.insert(param.var, replacement);
            }
            for (declared, bounds) in candidate.type_param_bounds() {
                if let Some(&replacement) = decl_map.get(&declared)
                    && let ty::Ty::Var(var) = ty::get(replacement)
                    && ty::is_inference_var(var)
                {
                    let bounds = bounds
                        .iter()
                        .map(|&b| ty::substitute(b, &decl_map))
                        .collect();
                    ty::replace_var_bounds(var, bounds);
                }
            }
        }
        let substituted_params;
        let params: &[TypeId] = if decl_map.is_empty() {
            candidate.param_types_slice()
        } else {
            substituted_params = candidate
                .param_types_slice()
                .iter()
                .map(|&p| ty::substitute(p, &decl_map))
                .collect::<Vec<_>>();
            &substituted_params
        };
        let return_ty = if decl_map.is_empty() {
            candidate.return_type()
        } else {
            ty::substitute(candidate.return_type(), &decl_map)
        };
        if let Some(expected) = expected
            && !ty::is_void(expected)
            && !ty::is_void(return_ty)
        {
            if !self.constrain(return_ty, expected, true, 0) {
                return None;
            }
        }
        let _ = &own_vars;
        let mut arg_types = Vec::with_capacity(args.len());
        for (index, arg) in args.iter().enumerate() {
            let formal = if varargs {
                let fixed = params.len().saturating_sub(1);
                if index < fixed {
                    params[index]
                } else {
                    params
                        .get(fixed)
                        .and_then(|&p| ty::array_element(p))
                        .unwrap_or_else(ty::unknown)
                }
            } else {
                params.get(index).copied().unwrap_or_else(ty::unknown)
            };
            let actual_ty =
                if let Some(cached_ty) = cached.and_then(|c| c.get(index)).copied().flatten() {
                    if !self.constrain(cached_ty, formal, boxing, 0) {
                        return None;
                    }
                    cached_ty
                } else {
                    match arg {
                        Expr::Lambda(lambda) => {
                            if !self.adapt_lambda(lambda, formal) {
                                return None;
                            }
                            self.record_expr(lambda.span, formal, false);
                            formal
                        }
                        Expr::MethodRef(method_ref) => {
                            if !self.adapt_method_ref(method_ref, formal) {
                                return None;
                            }
                            self.record_expr(method_ref.span(), formal, false);
                            formal
                        }
                        _ => {
                            let actual = self.infer_expr_with_expected(arg, Some(formal));
                            let assignable = self.is_assignable_value(Some(arg), actual, formal);
                            if !assignable || !self.constrain(actual, formal, boxing, 0) {
                                return None;
                            }
                            actual
                        }
                    }
                };
            arg_types.push(actual_ty);
        }
        let own_subst = if own_vars.is_empty() {
            Subst::new()
        } else {
            self.resolve_own_vars(&own_vars)
        };
        // JLS 18: after inference, lambda bodies and method references are
        // checked against the inferred function types. A body that was
        // compatible only through an inference variable must be rejected (or
        // reported when this candidate is selected) once the variable resolves.
        if !own_vars.is_empty()
            && args
                .iter()
                .any(|arg| matches!(arg, Expr::Lambda(_) | Expr::MethodRef(_)))
        {
            let resolved_params: Vec<TypeId> = params
                .iter()
                .map(|&param| ty::substitute(param, &own_subst))
                .collect();
            let check_marks = self.marks();
            let mut compatible = true;
            for (index, arg) in args.iter().enumerate() {
                let formal = if varargs {
                    let fixed = resolved_params.len().saturating_sub(1);
                    if index < fixed {
                        resolved_params[index]
                    } else {
                        resolved_params
                            .get(fixed)
                            .and_then(|&p| ty::array_element(p))
                            .unwrap_or_else(ty::unknown)
                    }
                } else {
                    resolved_params
                        .get(index)
                        .copied()
                        .unwrap_or_else(ty::unknown)
                };
                if ty::has_inference_var(formal) || ty::is_unknown(formal) {
                    continue;
                }
                match arg {
                    Expr::Lambda(lambda) => {
                        if !self.adapt_lambda(lambda, formal) {
                            compatible = false;
                        }
                    }
                    Expr::MethodRef(method_ref) if !self.adapt_method_ref(method_ref, formal) => {
                        compatible = false;
                    }
                    _ => {}
                }
            }
            if record {
                self.truncate_marks_keep_diagnostics(check_marks);
            }
            if !compatible {
                return None;
            }
        }
        if !record {
            let needs_lambda_params = args
                .iter()
                .any(|arg| matches!(arg, Expr::Lambda(_) | Expr::MethodRef(_)));
            let final_params = if needs_lambda_params && !own_subst.is_empty() {
                params
                    .iter()
                    .map(|&param| ty::substitute(param, &own_subst))
                    .collect()
            } else if needs_lambda_params {
                params.to_vec()
            } else {
                Vec::new()
            };
            return Some(ResolvedCall {
                member: candidate.clone(),
                method_subst: Subst::new(),
                final_params,
                result_ty: return_ty,
                arg_types: Vec::new(),
            });
        }
        let (method_subst, result_ty, final_args) = if own_subst.is_empty() {
            let explicit_subst: Subst = decl_map
                .iter()
                .map(|(&declared, &inst)| (declared, inst))
                .collect();
            (explicit_subst, return_ty, arg_types)
        } else {
            let method_subst: Subst = decl_map
                .iter()
                .map(|(&declared, &inst)| (declared, ty::substitute(inst, &own_subst)))
                .collect();
            let result_ty = ty::substitute(return_ty, &own_subst);
            let final_args = arg_types
                .iter()
                .map(|&a| ty::substitute(a, &own_subst))
                .collect();
            (method_subst, result_ty, final_args)
        };
        self.apply_subst_range(marks, &own_subst);
        let _ = &own_vars;
        Some(ResolvedCall {
            member: candidate.clone(),
            method_subst,
            final_params: candidate.param_types(),
            result_ty,
            arg_types: final_args,
        })
    }

    fn inference_var_has_concrete_lower(var: TypeVarId, visiting: &mut HashSet<TypeVarId>) -> bool {
        if !visiting.insert(var) {
            return false;
        }
        let mut found = false;
        for lower in ty::var_lower(var) {
            if ty::contains_var(lower, var) || ty::is_null(lower) || ty::is_unknown(lower) {
                continue;
            }
            if let ty::Ty::Var(other) = ty::get(lower)
                && ty::is_inference_var(other)
            {
                if Self::inference_var_has_concrete_lower(other, visiting) {
                    found = true;
                    break;
                }
                continue;
            }
            found = true;
            break;
        }
        visiting.remove(&var);
        found
    }

    fn resolve_own_vars(&mut self, own: &[TypeVarId]) -> Subst {
        let own_set: HashSet<TypeVarId> = own.iter().copied().collect();
        let mut memo: HashMap<TypeVarId, TypeId> = HashMap::new();
        let mut result = Subst::new();
        for &var in own {
            let mut visiting = HashSet::new();
            let resolved = self.resolve_inference_type(
                ty::var_type(var),
                &own_set,
                &mut memo,
                &mut visiting,
                false,
                0,
            );
            result.insert(var, resolved);
        }
        let snapshot = result.clone();
        for value in result.values_mut() {
            *value = ty::substitute(*value, &snapshot);
        }
        ty::rewrite_var_bounds(&self.active_infer_vars, &result);
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_inference_type(
        &mut self,
        ty_id: TypeId,
        own: &HashSet<TypeVarId>,
        memo: &mut HashMap<TypeVarId, TypeId>,
        visiting: &mut HashSet<TypeVarId>,
        resolve_outer: bool,
        depth: usize,
    ) -> TypeId {
        if depth > 24 {
            return ty::unknown();
        }
        match ty::get(ty_id) {
            ty::Ty::Var(var)
                if own.contains(&var) || (resolve_outer && ty::is_inference_var(var)) =>
            {
                if let Some(&resolved) = memo.get(&var) {
                    return resolved;
                }
                if !visiting.insert(var) {
                    return ty::unknown();
                }
                let lowers = ty::var_lower(var);
                let has_unknown_lower = lowers.iter().any(|&lower| ty::is_unknown(lower));
                let mut resolved_lowers = Vec::new();
                let mut pending_outer: Vec<TypeVarId> = Vec::new();
                for lower in lowers {
                    if ty::contains_var(lower, var) || ty::is_null(lower) {
                        continue;
                    }
                    if let ty::Ty::Var(other) = ty::get(lower)
                        && ty::is_inference_var(other)
                        && other != var
                        && !own.contains(&other)
                        && !memo.contains_key(&other)
                        && !Self::inference_var_has_concrete_lower(other, visiting)
                    {
                        if !pending_outer.contains(&other) {
                            pending_outer.push(other);
                        }
                        continue;
                    }
                    let is_inference_lower = matches!(
                        ty::get(lower),
                        ty::Ty::Var(other) if ty::is_inference_var(other)
                    );
                    let resolved =
                        self.resolve_inference_type(lower, own, memo, visiting, true, depth + 1);
                    if !ty::is_unknown(resolved)
                        && !resolved_lowers.contains(&resolved)
                        && !(is_inference_lower
                            && ty::class_name(resolved)
                                .is_some_and(|name| name.as_ref() == "java.lang.Object"))
                    {
                        resolved_lowers.push(resolved);
                    }
                }
                if !pending_outer.is_empty() {
                    // Keep the relationship to an outer inference variable
                    // that is resolved together with this nested call; do not
                    // collapse a cycle through it to Object. Concrete lower
                    // bounds still propagate to that outer variable.
                    if !resolved_lowers.is_empty() {
                        for &other in &pending_outer {
                            for &lower in &resolved_lowers {
                                ty::add_lower_bound(other, lower);
                            }
                        }
                    }
                    if resolved_lowers.is_empty() {
                        let resolved = if pending_outer.len() == 1 {
                            ty::var_type(pending_outer[0])
                        } else {
                            ty::unknown()
                        };
                        visiting.remove(&var);
                        memo.insert(var, resolved);
                        return resolved;
                    }
                }
                let resolved = if has_unknown_lower && resolved_lowers.is_empty() {
                    ty::unknown()
                } else if !resolved_lowers.is_empty() {
                    let lub = self.universe.lub(&resolved_lowers);
                    if ty::is_null(lub) || ty::is_unknown(lub) {
                        ty::root_object()
                    } else {
                        lub
                    }
                } else {
                    let mut chosen: Option<TypeId> = None;
                    let consider =
                        |candidate: TypeId, chosen: &mut Option<TypeId>, this: &mut Self| {
                            if ty::is_unknown(candidate) {
                                return;
                            }
                            let candidate_object = ty::class_name(candidate)
                                .is_some_and(|n| n.as_ref() == "java.lang.Object");
                            match *chosen {
                                None => *chosen = Some(candidate),
                                Some(current) => {
                                    if current == candidate {
                                        return;
                                    }
                                    let current_object = ty::class_name(current)
                                        .is_some_and(|n| n.as_ref() == "java.lang.Object");
                                    if current_object && !candidate_object {
                                        *chosen = Some(candidate);
                                    } else if !candidate_object
                                        && this.universe.is_subtype(candidate, current)
                                    {
                                        *chosen = Some(candidate);
                                    }
                                }
                            }
                        };
                    for upper in ty::var_bounds(var) {
                        if ty::contains_var(upper, var) {
                            consider(ty::erase(upper), &mut chosen, self);
                            continue;
                        }
                        let resolved = self.resolve_inference_type(
                            upper,
                            own,
                            memo,
                            visiting,
                            true,
                            depth + 1,
                        );
                        consider(resolved, &mut chosen, self);
                    }
                    chosen.unwrap_or_else(ty::root_object)
                };
                visiting.remove(&var);
                memo.insert(var, resolved);
                resolved
            }
            ty::Ty::Class(class_ty) => {
                let args: Vec<TypeId> = class_ty
                    .args
                    .iter()
                    .map(|&a| {
                        self.resolve_inference_type(
                            a,
                            own,
                            memo,
                            visiting,
                            resolve_outer,
                            depth + 1,
                        )
                    })
                    .collect();
                let enclosing = class_ty.enclosing.map(|e| {
                    self.resolve_inference_type(e, own, memo, visiting, resolve_outer, depth + 1)
                });
                if args == class_ty.args && enclosing == class_ty.enclosing {
                    return ty_id;
                }
                ty::class_with_enclosing(&class_ty.name, args, enclosing)
            }
            ty::Ty::Array(element) => {
                let resolved = self.resolve_inference_type(
                    element,
                    own,
                    memo,
                    visiting,
                    resolve_outer,
                    depth + 1,
                );
                if resolved == element {
                    ty_id
                } else {
                    ty::array(resolved)
                }
            }
            ty::Ty::Wildcard { kind, bound } => {
                let resolved = bound.map(|b| {
                    self.resolve_inference_type(b, own, memo, visiting, resolve_outer, depth + 1)
                });
                if resolved == bound {
                    ty_id
                } else {
                    ty::wildcard(kind, resolved)
                }
            }
            ty::Ty::Intersection(parts) => {
                let resolved = parts
                    .iter()
                    .map(|&p| {
                        self.resolve_inference_type(
                            p,
                            own,
                            memo,
                            visiting,
                            resolve_outer,
                            depth + 1,
                        )
                    })
                    .collect();
                ty::intersection(resolved)
            }
            _ => ty_id,
        }
    }
}

impl Engine<'_> {
    fn is_inference_free(&mut self, id: TypeId) -> bool {
        if let Some(&cached) = self.inference_free.get(&id) {
            return cached;
        }
        let free = !ty::has_inference_var(id);
        if self.inference_free.len() < 32768 {
            self.inference_free.insert(id, free);
        }
        free
    }

    fn constrain(&mut self, from: TypeId, to: TypeId, boxing: bool, depth: usize) -> bool {
        if self.constrain_stack.contains(&(from, to, boxing)) {
            return true;
        }
        let cacheable = depth == 0 && self.is_inference_free(from) && self.is_inference_free(to);
        if cacheable && let Some(&cached) = self.constrain_cache.get(&(from, to, boxing)) {
            return cached;
        }
        self.constrain_stack.push((from, to, boxing));
        let result = self.constrain_uncached(from, to, boxing, depth);
        self.constrain_stack.pop();
        if cacheable && self.constrain_cache.len() < 16384 {
            self.constrain_cache.insert((from, to, boxing), result);
        }
        result
    }

    fn constrain_uncached(&mut self, from: TypeId, to: TypeId, boxing: bool, depth: usize) -> bool {
        if depth > 28 {
            return true;
        }
        if from == to {
            return true;
        }
        let from_ty = ty::get(from);
        let to_ty = ty::get(to);
        if matches!(from_ty, ty::Ty::Unknown) {
            if let ty::Ty::Var(v) = to_ty
                && ty::is_inference_var(v)
            {
                // An unknown source makes the inferred variable unknown instead
                // of letting it collapse to Object and causing false errors.
                ty::add_lower_bound(v, from);
            }
            return true;
        }
        if matches!(to_ty, ty::Ty::Unknown) {
            if let ty::Ty::Var(v) = from_ty
                && ty::is_inference_var(v)
            {
                ty::add_lower_bound(v, to);
            }
            return true;
        }
        if matches!(from_ty, ty::Ty::Void) || matches!(to_ty, ty::Ty::Void) {
            return matches!((from_ty, to_ty), (ty::Ty::Void, ty::Ty::Void));
        }
        if let ty::Ty::Var(v) = to_ty
            && ty::is_inference_var(v)
        {
            if let ty::Ty::Var(fv) = from_ty
                && ty::is_inference_var(fv)
            {
                if fv == v {
                    return true;
                }
                ty::add_upper_bound(fv, to);
                ty::add_lower_bound(v, from);
                return true;
            }
            if ty::is_primitive(from) && !boxing {
                return false;
            }
            let bound_from = if boxing && ty::is_primitive(from) {
                ty::boxed_type(from).unwrap_or(from)
            } else {
                from
            };
            ty::add_lower_bound(v, bound_from);
            for upper in ty::var_bounds(v) {
                if upper == ty::unknown() || upper == to {
                    continue;
                }
                let upper = if ty::contains_var(upper, v) {
                    if depth >= 8 {
                        continue;
                    }
                    let mut subst = Subst::new();
                    subst.insert(v, bound_from);
                    ty::substitute(upper, &subst)
                } else {
                    upper
                };
                if !self.constrain(bound_from, upper, boxing, depth + 1) {
                    return false;
                }
            }
            return true;
        }
        if let ty::Ty::Var(v) = from_ty
            && ty::is_inference_var(v)
        {
            if let ty::Ty::Var(tv) = to_ty
                && ty::is_inference_var(tv)
            {
                return true;
            }
            let upper_to = if boxing && ty::is_primitive(to) {
                ty::boxed_type(to).unwrap_or(to)
            } else {
                to
            };
            ty::add_upper_bound(v, upper_to);
            for lower in ty::var_lower(v) {
                if lower == ty::unknown() || lower == from || ty::contains_var(lower, v) {
                    continue;
                }
                if !self.constrain(lower, to, boxing, depth + 1) {
                    return false;
                }
            }
            return true;
        }
        if let ty::Ty::Var(var) = from_ty
            && !ty::is_inference_var(var)
            && !matches!(to_ty, ty::Ty::Var(other) if !ty::is_inference_var(other))
        {
            let bounds = ty::var_bounds(var);
            if bounds.is_empty() {
                return ty::class_name(to).is_some_and(|name| name.as_ref() == "java.lang.Object");
            }
            return bounds
                .iter()
                .any(|&bound| self.constrain(bound, to, boxing, depth + 1));
        }
        match (from_ty, to_ty) {
            (_, ty::Ty::Intersection(parts)) => parts
                .iter()
                .all(|&part| self.constrain(from, part, boxing, depth + 1)),
            (ty::Ty::Intersection(parts), _) => parts
                .iter()
                .any(|&part| self.constrain(part, to, boxing, depth + 1)),
            (ty::Ty::Wildcard { .. }, _) => true,
            (_, ty::Ty::Wildcard { kind, bound }) => {
                self.constrain_wildcard(from, kind, bound, depth + 1)
            }
            (ty::Ty::Null, _) => !ty::is_primitive(to),
            (_, ty::Ty::Null) => ty::is_null(from),
            (ty::Ty::Prim(a), ty::Ty::Prim(b)) => a.widens_to(b),
            (ty::Ty::Prim(_), ty::Ty::Class(_)) => {
                if !boxing {
                    return false;
                }
                if let Some(boxed) = ty::boxed_type(from) {
                    self.constrain(boxed, to, false, depth + 1)
                } else {
                    false
                }
            }
            (ty::Ty::Class(_), ty::Ty::Prim(_)) => {
                if !boxing {
                    return false;
                }
                if let Some(unboxed) = ty::unboxed_type(from) {
                    self.constrain(unboxed, to, false, depth + 1)
                } else {
                    false
                }
            }
            (ty::Ty::Array(fe), ty::Ty::Array(te)) => {
                if ty::is_primitive(fe) || ty::is_primitive(te) {
                    fe == te
                } else {
                    self.constrain(fe, te, false, depth + 1)
                }
            }
            (ty::Ty::Array(_), ty::Ty::Class(cls)) => {
                let simple = cls.name.rsplit('.').next().unwrap_or(&cls.name);
                matches!(simple, "Object" | "Cloneable" | "Serializable")
            }
            (_, ty::Ty::Array(_)) => false,
            (ty::Ty::Class(from_class), ty::Ty::Class(to_class)) => {
                if from_class.name == to_class.name {
                    if to_class.args.is_empty() || from_class.args.is_empty() {
                        return true;
                    }
                    if from_class.args.len() != to_class.args.len() {
                        return true;
                    }
                    for (&fa, &ta) in from_class.args.iter().zip(to_class.args.iter()) {
                        if !self.constrain_arg(fa, ta, depth + 1) {
                            return false;
                        }
                    }
                    return true;
                }
                if ty::class_name(to).is_some_and(|n| n.as_ref() == "java.lang.Object") {
                    return true;
                }
                let from_known = self.universe.class_info(&from_class.name).is_some();
                let to_known = self.universe.class_info(&to_class.name).is_some();
                if from_known && to_known {
                    let closure = self.universe.supertype_closure(from);
                    for sup in closure {
                        if let Some(sup_class) = ty::class_of(sup)
                            && sup_class.name == to_class.name
                        {
                            if to_class.args.is_empty() || sup_class.args.is_empty() {
                                return true;
                            }
                            if sup_class.args.len() != to_class.args.len() {
                                return true;
                            }
                            for (&fa, &ta) in sup_class.args.iter().zip(to_class.args.iter()) {
                                if !self.constrain_arg(fa, ta, depth + 1) {
                                    return false;
                                }
                            }
                            return true;
                        }
                    }
                    return false;
                }
                true
            }
            (ty::Ty::Prim(_), ty::Ty::Var(_)) if boxing => {
                if let Some(boxed) = ty::boxed_type(from) {
                    self.constrain(boxed, to, false, depth + 1)
                } else {
                    false
                }
            }
            (ty::Ty::Var(_), _) | (_, ty::Ty::Var(_)) => self.universe.is_subtype(from, to),
            _ => false,
        }
    }
    fn constrain_arg(&mut self, from: TypeId, to: TypeId, depth: usize) -> bool {
        if from == to {
            return true;
        }
        if let ty::Ty::Wildcard { kind, bound } = ty::get(from)
            && let ty::Ty::Var(var) = ty::get(to)
            && ty::is_inference_var(var)
        {
            let lower = match kind {
                ty::WildKind::Extends => bound.unwrap_or_else(ty::root_object),
                ty::WildKind::Super => bound.unwrap_or_else(ty::root_object),
                ty::WildKind::Unbounded => ty::root_object(),
            };
            ty::add_lower_bound(var, lower);
            return true;
        }
        match (ty::get(from), ty::get(to)) {
            (_, ty::Ty::Wildcard { kind, bound }) => {
                self.constrain_wildcard(from, kind, bound, depth + 1)
            }
            (ty::Ty::Wildcard { .. }, _) => true,
            _ => {
                self.constrain(from, to, false, depth + 1)
                    && self.constrain(to, from, false, depth + 1)
            }
        }
    }
    fn constrain_wildcard(
        &mut self,
        from: TypeId,
        kind: ty::WildKind,
        bound: Option<TypeId>,
        depth: usize,
    ) -> bool {
        if depth > 28 {
            return true;
        }
        match (kind, bound) {
            (ty::WildKind::Unbounded, _) => true,
            (ty::WildKind::Extends, Some(target)) => match ty::get(from) {
                ty::Ty::Wildcard {
                    kind: ty::WildKind::Extends,
                    bound: Some(source),
                } => self.constrain(source, target, false, depth + 1),
                ty::Ty::Wildcard { .. } => true,
                _ => self.constrain(from, target, false, depth + 1),
            },
            (ty::WildKind::Super, Some(target)) => match ty::get(from) {
                ty::Ty::Wildcard {
                    kind: ty::WildKind::Super,
                    bound: Some(source),
                } => self.constrain(target, source, false, depth + 1),
                ty::Ty::Wildcard { .. } => true,
                _ => self.constrain(target, from, false, depth + 1),
            },
            _ => true,
        }
    }
    fn shallow_resolve(&mut self, ty_id: TypeId, depth: usize) -> TypeId {
        if depth > 16 {
            return ty_id;
        }
        match ty::get(ty_id) {
            ty::Ty::Var(var) if ty::is_inference_var(var) => {
                let mut lowers = Vec::new();
                for lower in ty::var_lower(var) {
                    if ty::contains_var(lower, var) {
                        continue;
                    }
                    let resolved = self.shallow_resolve(lower, depth + 1);
                    if !ty::is_unknown(resolved) && !lowers.contains(&resolved) {
                        lowers.push(resolved);
                    }
                }
                if !lowers.is_empty() {
                    let lub = self.universe.lub(&lowers);
                    if !ty::is_unknown(lub) && !ty::is_null(lub) {
                        return lub;
                    }
                }
                for upper in ty::var_bounds(var) {
                    if ty::contains_var(upper, var) {
                        return ty::erase(upper);
                    }
                    let resolved = self.shallow_resolve(upper, depth + 1);
                    if !ty::is_unknown(resolved)
                        && !ty::class_name(resolved)
                            .is_some_and(|n| n.as_ref() == "java.lang.Object")
                    {
                        return resolved;
                    }
                }
                ty::root_object()
            }
            ty::Ty::Wildcard {
                bound: Some(bound), ..
            } => self.shallow_resolve(bound, depth + 1),
            ty::Ty::Wildcard { bound: None, .. } => ty::root_object(),
            _ => ty_id,
        }
    }
    fn unwrap_param(&mut self, ty_id: TypeId) -> TypeId {
        match ty::get(ty_id) {
            ty::Ty::Wildcard {
                bound: Some(bound), ..
            } => bound,
            ty::Ty::Wildcard { bound: None, .. } => ty::root_object(),
            _ => ty_id,
        }
    }
    fn unwrap_return(&mut self, ty_id: TypeId) -> TypeId {
        self.unwrap_param(ty_id)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RefKind {
    Constructor,
    Static,
    Bound,
    Unbound,
}

fn method_ref_arity_possible(
    candidate: &ResolvedMember,
    sam_param_count: usize,
    kind: RefKind,
) -> bool {
    let params = candidate.member.params.len();
    if candidate.member.is_varargs {
        match kind {
            RefKind::Unbound => sam_param_count >= params,
            _ => sam_param_count >= params.saturating_sub(1),
        }
    } else {
        match kind {
            RefKind::Unbound => sam_param_count == params + 1,
            _ => sam_param_count == params,
        }
    }
}

impl Engine<'_> {
    fn all_methods_of(&mut self, receiver: TypeId) -> Vec<ResolvedMember> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut visited_keys = HashSet::new();
        let mut visited_types = HashSet::new();
        let mut queue = std::collections::VecDeque::new();
        queue.push_back(receiver);
        while let Some(current) = queue.pop_front() {
            if !visited_types.insert(current) {
                continue;
            }
            match ty::get(current) {
                ty::Ty::Var(var) => {
                    if ty::is_inference_var(var) {
                        for lower in ty::var_lower(var) {
                            if !ty::contains_var(lower, var) && !ty::is_null(lower) {
                                queue.push_back(lower);
                            }
                        }
                    }
                    for bound in ty::var_bounds(var) {
                        queue.push_back(bound);
                    }
                }
                ty::Ty::Wildcard {
                    bound: Some(bound), ..
                } => queue.push_back(bound),
                ty::Ty::Intersection(parts) => {
                    for part in parts {
                        queue.push_back(part);
                    }
                }
                ty::Ty::Class(class_ty) => {
                    let key = class_ty.name.to_string();
                    if !visited_keys.insert(key.clone()) {
                        continue;
                    }
                    let Some(info) = self.universe.class_info(&key) else {
                        continue;
                    };
                    let subst = info.type_vars_subst(&class_ty.args);
                    for member in &info.members {
                        if member.is_method() {
                            let resolved = ResolvedMember::new(
                                member.clone(),
                                info.key.clone(),
                                info.package.clone(),
                                info.kind,
                                subst.clone(),
                            );
                            let sig = ty::erased_signature(&member.name, &resolved.param_types());
                            if seen.insert(sig) {
                                out.push(resolved);
                            }
                        }
                    }
                    if info.kind != SymbolKind::Interface && key != "java.lang.Object" {
                        if let Some(superclass) = info.superclass {
                            queue.push_back(ty::substitute(superclass, &subst));
                        }
                    }
                    for &interface in &info.interfaces {
                        queue.push_back(ty::substitute(interface, &subst));
                    }
                }
                _ => {}
            }
        }
        out
    }
    fn functional_info(&mut self, target: TypeId) -> Option<(ResolvedMember, Vec<TypeId>, TypeId)> {
        let target = self.shallow_resolve(target, 0);
        let class_ty = ty::class_of(target)?;
        let info = self.universe.class_info(&class_ty.name)?;
        if info.kind != SymbolKind::Interface {
            return None;
        }
        let mut abstracts: Vec<ResolvedMember> = Vec::new();
        for method in self.all_methods_of(target) {
            if !method.member.is_method()
                || method.member.is_static
                || method.member.is_default
                || !method.member.is_abstract
                || is_object_method(&method)
            {
                continue;
            }
            if abstracts
                .iter()
                .any(|existing| existing.member.erased_sig == method.member.erased_sig)
            {
                continue;
            }
            abstracts.push(method);
        }
        if abstracts.is_empty() {
            let mut fallback = Vec::new();
            for method in self.all_methods_of(target) {
                if method.member.is_method()
                    && !method.member.is_static
                    && !method.member.is_default
                    && !is_object_method(&method)
                    && !fallback
                        .iter()
                        .any(|e: &ResolvedMember| e.member.erased_sig == method.member.erased_sig)
                {
                    fallback.push(method);
                }
            }
            if fallback.len() == 1 {
                abstracts = fallback;
            }
        }
        if abstracts.len() != 1 {
            return None;
        }
        let sam = abstracts.remove(0);
        let raw_params = sam.param_types();
        let raw_return = sam.return_type();
        Some((sam, raw_params, raw_return))
    }
    fn lambda_fits_target(&mut self, lambda: &LambdaExpr, target: TypeId) -> bool {
        let resolved = self.shallow_resolve(target, 0);
        let Some((_sam, _params, ret)) = self.functional_info(resolved) else {
            return true;
        };
        let ret = self.unwrap_return(ret);
        if ty::is_void(ret) {
            return Self::lambda_void_compatible(lambda);
        }
        Self::lambda_value_compatible(lambda)
    }

    fn lambda_value_compatible(lambda: &LambdaExpr) -> bool {
        match &lambda.body {
            LambdaBody::Expr(_) => true,
            LambdaBody::Block(block) => {
                if Self::stmts_contain_void_return(&block.stmts) {
                    return false;
                }
                !block_completes_normally(block)
            }
        }
    }

    fn stmts_contain_void_return(stmts: &[Stmt]) -> bool {
        stmts.iter().any(|stmt| match stmt {
            Stmt::Return(ret) => ret.value.is_none(),
            Stmt::Block(block) => Self::stmts_contain_void_return(&block.stmts),
            Stmt::If(if_stmt) => {
                Self::stmts_contain_void_return(std::slice::from_ref(if_stmt.then_stmt.as_ref()))
                    || if_stmt.else_clause.as_ref().is_some_and(|(_, else_stmt)| {
                        Self::stmts_contain_void_return(std::slice::from_ref(else_stmt.as_ref()))
                    })
            }
            Stmt::While(w) => {
                Self::stmts_contain_void_return(std::slice::from_ref(w.body.as_ref()))
            }
            Stmt::DoWhile(d) => {
                Self::stmts_contain_void_return(std::slice::from_ref(d.body.as_ref()))
            }
            Stmt::For(f) => Self::stmts_contain_void_return(std::slice::from_ref(f.body.as_ref())),
            Stmt::EnhancedFor(e) => {
                Self::stmts_contain_void_return(std::slice::from_ref(e.body.as_ref()))
            }
            Stmt::Labeled(l) => {
                Self::stmts_contain_void_return(std::slice::from_ref(l.stmt.as_ref()))
            }
            Stmt::Synchronized(s) => Self::stmts_contain_void_return(&s.body.stmts),
            Stmt::Switch(sw) => sw
                .cases
                .iter()
                .any(|group| Self::stmts_contain_void_return(&group.stmts)),
            Stmt::Try(TryStmt::Basic {
                block,
                catches,
                finally_block,
                ..
            }) => {
                Self::stmts_contain_void_return(&block.stmts)
                    || catches
                        .iter()
                        .any(|c| Self::stmts_contain_void_return(&c.block.stmts))
                    || finally_block
                        .as_ref()
                        .is_some_and(|(_, fin)| Self::stmts_contain_void_return(&fin.stmts))
            }
            Stmt::Try(TryStmt::TryWithResources {
                block,
                catches,
                finally_block,
                ..
            }) => {
                Self::stmts_contain_void_return(&block.stmts)
                    || catches
                        .iter()
                        .any(|c| Self::stmts_contain_void_return(&c.block.stmts))
                    || finally_block
                        .as_ref()
                        .is_some_and(|(_, fin)| Self::stmts_contain_void_return(&fin.stmts))
            }
            _ => false,
        })
    }

    fn adapt_lambda(&mut self, lambda: &LambdaExpr, target: TypeId) -> bool {
        let resolved = self.shallow_resolve(target, 0);
        let cacheable =
            !self.record && self.active_infer_vars.is_empty() && !ty::has_inference_var(resolved);
        let cache_key = (lambda.span.start(), lambda.span.end(), resolved);
        if cacheable && let Some(&result) = self.trial_cache.get(&cache_key) {
            return result;
        }
        let result = self.adapt_lambda_inner(lambda, target);
        if cacheable {
            self.trial_cache.insert(cache_key, result);
        }
        result
    }

    fn adapt_lambda_inner(&mut self, lambda: &LambdaExpr, target: TypeId) -> bool {
        let target_resolved = self.shallow_resolve(target, 0);
        self.lambda_targets
            .insert((lambda.span.start(), lambda.span.end()), target_resolved);
        let (sam, sam_params, sam_return) = match self.functional_info(target_resolved) {
            Some(found) => found,
            None => {
                if ty::is_unknown(target_resolved) {
                    self.push_scope(lambda.span.end());
                    self.walk_lambda_body_without_target(lambda);
                    self.pop_scope();
                    return true;
                }
                if let Some(class_ty) = ty::class_of(target_resolved)
                    && !self.universe.hierarchy_complete(&class_ty.name)
                {
                    self.push_scope(lambda.span.end());
                    self.walk_lambda_body_without_target(lambda);
                    self.pop_scope();
                    return true;
                }
                if self.record {
                    self.report_span(
                        lambda.span,
                        "lambda-target",
                        "incompatible types: lambda expression target type is not a functional interface"
                            .to_owned(),
                    );
                }
                return false;
            }
        };
        let raw_sam_params: Vec<TypeId> =
            sam_params.iter().map(|&p| self.unwrap_param(p)).collect();
        let param_count = match &lambda.params {
            LambdaParams::List { params, .. } => params.len(),
            LambdaParams::IdentList { idents, .. } => idents.len(),
            LambdaParams::Single(_) => 1,
        };
        if param_count != raw_sam_params.len()
            && sam.member.type_params.is_empty()
            && !sam.member.is_varargs
        {
            if self.record {
                self.report_span(
                    lambda.span,
                    "lambda-params",
                    "incompatible types: incompatible parameter types in lambda expression"
                        .to_owned(),
                );
            }
            return false;
        }
        let owner = self.current_class_name();
        self.push_scope(lambda.span.end());
        if let LambdaParams::List { params, .. } = &lambda.params {
            let has_var = params.iter().any(|param| type_is_var(&param.ty));
            let has_explicit = params.iter().any(|param| !type_is_var(&param.ty));
            if has_var && has_explicit && self.record {
                self.report_span(
                    lambda.span,
                    "lambda-params",
                    "incompatible types: incompatible parameter types in lambda expression"
                        .to_owned(),
                );
            }
        }
        match &lambda.params {
            LambdaParams::List { params, .. } => {
                for (index, param) in params.iter().enumerate() {
                    let ctx = self.parse_ctx();
                    let vars = self.current_type_vars();
                    let explicit = !type_is_var(&param.ty);
                    let param_ty = if !explicit {
                        raw_sam_params
                            .get(index)
                            .copied()
                            .unwrap_or_else(ty::unknown)
                    } else {
                        self.ast_type_ctx(&param.ty, &ctx, &vars)
                    };
                    if explicit
                        && let Some(&sam_param) = raw_sam_params.get(index)
                        && {
                            let compatible = if ty::has_inference_var(param_ty)
                                || ty::has_inference_var(sam_param)
                            {
                                self.constrain(param_ty, sam_param, false, 0)
                                    && self.constrain(sam_param, param_ty, false, 0)
                            } else if type_contains_open_var(sam_param) || ty::is_unknown(sam_param)
                            {
                                true
                            } else {
                                self.is_assignable_value(None, sam_param, param_ty)
                            };
                            !compatible
                        }
                    {
                        if self.record {
                            self.report_span(
                                param.ty.span(),
                                "lambda-params",
                                "incompatible types: incompatible parameter types in lambda expression"
                                    .to_owned(),
                            );
                        }
                        self.pop_scope();
                        return false;
                    }
                    if let LambdaParamName::Named(name) = &param.name {
                        self.declare_local_ident(
                            name,
                            param_ty,
                            lambda.span.start(),
                            lambda.span.end(),
                            &owner,
                        );
                    }
                }
            }
            LambdaParams::IdentList { idents, .. } => {
                for (index, name) in idents.iter().enumerate() {
                    let param_ty = raw_sam_params
                        .get(index)
                        .copied()
                        .unwrap_or_else(ty::unknown);
                    if let LambdaParamName::Named(name) = name {
                        self.declare_local_ident(
                            name,
                            param_ty,
                            lambda.span.start(),
                            lambda.span.end(),
                            &owner,
                        );
                    }
                }
            }
            LambdaParams::Single(name) => {
                let param_ty = raw_sam_params.first().copied().unwrap_or_else(ty::unknown);
                if let LambdaParamName::Named(name) = name {
                    self.declare_local_ident(
                        name,
                        param_ty,
                        lambda.span.start(),
                        lambda.span.end(),
                        &owner,
                    );
                }
            }
        }
        let return_target = self.unwrap_return(sam_return);
        let expect_void = ty::is_void(return_target);
        self.lambda_stack.push(lambda.span);
        self.lambda_param_counts.push(param_count);
        let mut compatible = true;
        match &lambda.body {
            LambdaBody::Expr(body) => {
                let expected = if expect_void {
                    None
                } else {
                    Some(return_target)
                };
                let actual = self.infer_expr_with_expected(body, expected);
                if expect_void {
                    if !is_statement_expression(body)
                        && !ty::is_unknown(actual)
                        && !ty::is_void(actual)
                        && self.type_is_certain(actual)
                    {
                        compatible = false;
                        if self.record {
                            self.report_span(
                                body.span(),
                                "lambda-void",
                                "incompatible types: lambda body is not compatible with a void functional interface"
                                    .to_owned(),
                            );
                        }
                    }
                } else {
                    let proper = ty::is_proper_type(actual) && ty::is_proper_type(return_target);
                    let ok = if ty::has_inference_var(return_target) {
                        self.constrain(actual, return_target, true, 0)
                    } else if !proper {
                        true
                    } else {
                        self.is_assignable_value(Some(body), actual, return_target)
                    };
                    if !ok {
                        let certain = proper
                            && !ty::is_unknown(actual)
                            && !ty::is_unknown(return_target)
                            && self.type_is_certain(actual)
                            && self.type_is_certain(return_target);
                        if certain {
                            compatible = false;
                            if self.record {
                                self.report_lambda_conversion(
                                    body.span(),
                                    format!(
                                        "incompatible types: bad return type in lambda expression: {} cannot be converted to {}",
                                        ty::render_type(actual),
                                        ty::render_type(return_target)
                                    ),
                                    actual,
                                    return_target,
                                );
                            }
                        }
                    }
                }
            }
            LambdaBody::Block(block) => {
                if expect_void {
                    self.return_targets.push((ty::void_type(), false, true));
                } else {
                    self.return_targets.push((return_target, true, true));
                }
                self.lambda_block_failures.push(false);
                self.walk_block(block);
                let failed = self.lambda_block_failures.pop().unwrap_or(false);
                self.return_targets.pop();
                let target_is_object_like = ty::class_name(return_target)
                    .is_some_and(|name| name.as_ref() == "java.lang.Object")
                    || matches!(ty::get(return_target), ty::Ty::Var(_));
                let missing_return = !expect_void
                    && !target_is_object_like
                    && ty::is_proper_type(return_target)
                    && block_completes_normally(block);
                if missing_return && self.record {
                    self.report_span(
                        lambda.span,
                        "lambda-return",
                        "incompatible types: bad return type in lambda expression: missing return value"
                            .to_owned(),
                    );
                }
                if failed || missing_return {
                    compatible = false;
                }
            }
        }
        self.lambda_stack.pop();
        self.lambda_param_counts.pop();
        self.pop_scope();
        compatible
    }
    fn lambda_void_compatible(lambda: &LambdaExpr) -> bool {
        match &lambda.body {
            LambdaBody::Expr(expr) => is_statement_expression(expr),
            LambdaBody::Block(block) => !Self::stmts_contain_value_return(&block.stmts),
        }
    }

    fn stmts_contain_value_return(stmts: &[Stmt]) -> bool {
        stmts.iter().any(|stmt| match stmt {
            Stmt::Return(ret) => ret.value.is_some(),
            Stmt::Block(block) => Self::stmts_contain_value_return(&block.stmts),
            Stmt::If(if_stmt) => {
                Self::stmts_contain_value_return(std::slice::from_ref(if_stmt.then_stmt.as_ref()))
                    || if_stmt.else_clause.as_ref().is_some_and(|(_, else_stmt)| {
                        Self::stmts_contain_value_return(std::slice::from_ref(else_stmt.as_ref()))
                    })
            }
            Stmt::While(w) => {
                Self::stmts_contain_value_return(std::slice::from_ref(w.body.as_ref()))
            }
            Stmt::DoWhile(d) => {
                Self::stmts_contain_value_return(std::slice::from_ref(d.body.as_ref()))
            }
            Stmt::For(f) => Self::stmts_contain_value_return(std::slice::from_ref(f.body.as_ref())),
            Stmt::EnhancedFor(e) => {
                Self::stmts_contain_value_return(std::slice::from_ref(e.body.as_ref()))
            }
            Stmt::Labeled(l) => {
                Self::stmts_contain_value_return(std::slice::from_ref(l.stmt.as_ref()))
            }
            Stmt::Synchronized(s) => Self::stmts_contain_value_return(&s.body.stmts),
            Stmt::Switch(sw) => sw
                .cases
                .iter()
                .any(|group| Self::stmts_contain_value_return(&group.stmts)),
            Stmt::Try(TryStmt::Basic {
                block,
                catches,
                finally_block,
                ..
            }) => {
                Self::stmts_contain_value_return(&block.stmts)
                    || catches
                        .iter()
                        .any(|c| Self::stmts_contain_value_return(&c.block.stmts))
                    || finally_block
                        .as_ref()
                        .is_some_and(|(_, fin)| Self::stmts_contain_value_return(&fin.stmts))
            }
            Stmt::Try(TryStmt::TryWithResources {
                block,
                catches,
                finally_block,
                ..
            }) => {
                Self::stmts_contain_value_return(&block.stmts)
                    || catches
                        .iter()
                        .any(|c| Self::stmts_contain_value_return(&c.block.stmts))
                    || finally_block
                        .as_ref()
                        .is_some_and(|(_, fin)| Self::stmts_contain_value_return(&fin.stmts))
            }
            _ => false,
        })
    }

    fn walk_lambda_body_without_target(&mut self, lambda: &LambdaExpr) {
        match &lambda.params {
            LambdaParams::List { params, .. } => {
                let ctx = self.parse_ctx();
                let vars = self.current_type_vars();
                for param in params {
                    let param_ty = self.ast_type_ctx(&param.ty, &ctx, &vars);
                    if let LambdaParamName::Named(name) = &param.name {
                        self.declare_local_ident(
                            name,
                            param_ty,
                            lambda.span.start(),
                            lambda.span.end(),
                            &self.current_class_name(),
                        );
                    }
                }
            }
            LambdaParams::IdentList { idents, .. } => {
                for name in idents {
                    if let LambdaParamName::Named(name) = name {
                        self.declare_local_ident(
                            name,
                            ty::unknown(),
                            lambda.span.start(),
                            lambda.span.end(),
                            &self.current_class_name(),
                        );
                    }
                }
            }
            LambdaParams::Single(name) => {
                if let LambdaParamName::Named(name) = name {
                    self.declare_local_ident(
                        name,
                        ty::unknown(),
                        lambda.span.start(),
                        lambda.span.end(),
                        &self.current_class_name(),
                    );
                }
            }
        }
        self.lambda_stack.push(lambda.span);
        self.return_targets.push((ty::unknown(), false, true));
        match &lambda.body {
            LambdaBody::Expr(body) => {
                self.infer_expr_with_expected(body, None);
            }
            LambdaBody::Block(block) => self.walk_block(block),
        }
        self.return_targets.pop();
        self.lambda_stack.pop();
    }
    fn adapt_method_ref(
        &mut self,
        method_ref: &java_lang::ast::MethodRefExpr,
        target: TypeId,
    ) -> bool {
        let resolved = self.shallow_resolve(target, 0);
        let span = method_ref.span();
        let cacheable =
            !self.record && self.active_infer_vars.is_empty() && !ty::has_inference_var(resolved);
        let cache_key = (span.start(), span.end(), resolved);
        if cacheable && let Some(&result) = self.trial_cache.get(&cache_key) {
            return result;
        }
        let result = self.adapt_method_ref_inner(method_ref, target);
        if cacheable {
            self.trial_cache.insert(cache_key, result);
        }
        result
    }

    fn adapt_method_ref_inner(
        &mut self,
        method_ref: &java_lang::ast::MethodRefExpr,
        target: TypeId,
    ) -> bool {
        let target_resolved = self.shallow_resolve(target, 0);
        let (_sam, sam_params_raw, sam_return_raw) = match self.functional_info(target_resolved) {
            Some(found) => found,
            None => {
                if ty::is_unknown(target_resolved) {
                    if let java_lang::ast::MethodRefTarget::Expr(expr) = &method_ref.target {
                        self.infer_expr(expr, None);
                    }
                    return true;
                }
                if let Some(class_ty) = ty::class_of(target_resolved)
                    && !self.universe.hierarchy_complete(&class_ty.name)
                {
                    return true;
                }
                if self.record {
                    self.report_span(
                        method_ref.span(),
                        "lambda-target",
                        "incompatible types: method reference target type is not a functional interface"
                            .to_owned(),
                    );
                }
                return false;
            }
        };
        let sam_params: Vec<TypeId> = sam_params_raw
            .iter()
            .map(|&p| self.unwrap_param(p))
            .collect();
        let sam_return = self.unwrap_return(sam_return_raw);
        let expect_void = ty::is_void(sam_return);
        let snapshot = self.snapshot_bounds();
        let active_start = self.active_infer_vars.len();
        let saved_candidates = self.method_ref_candidates_seen;
        let saved_arity = self.method_ref_arity_seen;
        self.method_ref_candidates_seen = false;
        self.method_ref_arity_seen = false;
        self.last_ref_choice = None;
        let mut ref_receiver_key: Option<String> = None;
        let result = match &method_ref.target {
            java_lang::ast::MethodRefTarget::ArrayType(ast_ty) => {
                let ctx = self.parse_ctx();
                let vars = self.current_type_vars();
                let array_ty = self.ast_type_ctx(ast_ty, &ctx, &vars);
                sam_params.len() == 1
                    && self.constrain(ty::prim(Prim::Int), sam_params[0], true, 0)
                    && (expect_void || self.constrain(array_ty, sam_return, true, 0))
            }
            java_lang::ast::MethodRefTarget::Expr(expr) => {
                let receiver = self.infer_expr(expr, None);
                let receiver_key =
                    crate::debug::oracle::normalize_erased(&ty::erased_name(receiver));
                let ok = self.adapt_bound_method_ref(
                    receiver,
                    &method_ref.method_name.name,
                    &sam_params,
                    sam_return,
                    expect_void,
                );
                if ok {
                    ref_receiver_key = Some(receiver_key);
                }
                ok
            }
            java_lang::ast::MethodRefTarget::Super(_) => {
                let receiver = self.super_type_of(self.current_self_ty());
                self.adapt_bound_method_ref(
                    receiver,
                    &method_ref.method_name.name,
                    &sam_params,
                    sam_return,
                    expect_void,
                )
            }
            java_lang::ast::MethodRefTarget::SuperFromType { type_name, .. } => {
                let ctx = self.parse_ctx();
                let vars = self.current_type_vars();
                let base = self.path_to_type(type_name, &ctx, &vars);
                let receiver = self.super_type_of(base);
                self.adapt_bound_method_ref(
                    receiver,
                    &method_ref.method_name.name,
                    &sam_params,
                    sam_return,
                    expect_void,
                )
            }
            java_lang::ast::MethodRefTarget::Type(path) => {
                let full = path
                    .segments
                    .iter()
                    .map(|s| s.ident.name.as_str())
                    .collect::<Vec<_>>()
                    .join(".");
                let has_type_args = path.segments.iter().any(|s| s.args.is_some());
                let mut value_target = if path.segments.len() == 1 && !has_type_args {
                    if let Some(binding) = self.lookup_local(&full).cloned() {
                        Some(binding.ty)
                    } else {
                        self.lookup_value(&full, (path.span.start(), path.span.end()))
                    }
                } else {
                    None
                };
                if value_target.is_none() && path.segments.len() > 1 && !has_type_args {
                    let first = &path.segments[0].ident;
                    let first_is_value = self.lookup_local(&first.name).is_some()
                        || self
                            .lookup_value(&first.name, (first.span.start(), first.span.end()))
                            .is_some();
                    if first_is_value {
                        let mut expr = Expr::Ident(first.clone());
                        for segment in &path.segments[1..] {
                            expr = Expr::FieldAccess(java_lang::ast::FieldAccessExpr {
                                target: Box::new(expr),
                                dot_span: segment.ident.span(),
                                field: segment.ident.clone(),
                            });
                        }
                        let receiver = self.infer_expr(&expr, None);
                        if !ty::is_unknown(receiver) {
                            value_target = Some(receiver);
                        }
                    }
                }
                if value_target.is_none() && path.segments.len() > 1 && !has_type_args {
                    let ctx = self.parse_ctx();
                    let full_key = self.universe.resolve_class_key(&full, &ctx);
                    if self.universe.class_info(&full_key).is_none() {
                        let first = &path.segments[0].ident;
                        let first_expr = Expr::Ident(first.clone());
                        if self.expr_type_name(&first_expr).is_some() {
                            let mut expr = first_expr;
                            for segment in &path.segments[1..] {
                                expr = Expr::FieldAccess(java_lang::ast::FieldAccessExpr {
                                    target: Box::new(expr),
                                    dot_span: segment.ident.span(),
                                    field: segment.ident.clone(),
                                });
                            }
                            let receiver = self.infer_expr(&expr, None);
                            if !ty::is_unknown(receiver) {
                                value_target = Some(receiver);
                            }
                        }
                    }
                }
                if let Some(receiver) = value_target {
                    let receiver_key =
                        crate::debug::oracle::normalize_erased(&ty::erased_name(receiver));
                    let ok = self.adapt_bound_method_ref(
                        receiver,
                        &method_ref.method_name.name,
                        &sam_params,
                        sam_return,
                        expect_void,
                    );
                    if ok {
                        ref_receiver_key = Some(receiver_key);
                    }
                    ok
                } else {
                    let ctx = self.parse_ctx();
                    let key = self.universe.resolve_class_key(&full, &ctx);
                    let first_part = full.split('.').next().unwrap_or(&full);
                    let first_key = self.universe.resolve_class_key(first_part, &ctx);
                    let member_on_type = full.contains('.')
                        && self.universe.class_info(&first_key).is_some()
                        && self
                            .universe
                            .find_members(
                                ty::class(&first_key, Vec::new()),
                                full.rsplit('.').next().unwrap_or(&full),
                            )
                            .iter()
                            .any(|m| m.member.is_field());
                    if !member_on_type
                        && self.universe.class_info(&key).is_none()
                        && !self.imports.iter().any(|import| import.is_wildcard)
                        && !crate::project::type_may_be_generated(&self.package, &full, false)
                    {
                        if self.record {
                            self.report_span(
                                path.span,
                                "unresolved-type",
                                format!("cannot find symbol: class {full}"),
                            );
                        }
                        return true;
                    }
                    let receiver_key = crate::debug::oracle::normalize_erased(&key);
                    let ok = self.adapt_type_method_ref(
                        path,
                        &method_ref.method_name.name,
                        &sam_params,
                        sam_return,
                        expect_void,
                    );
                    if ok {
                        ref_receiver_key = Some(receiver_key);
                    }
                    ok
                }
            }
        };
        let structural_failure = self.method_ref_candidates_seen && !self.method_ref_arity_seen;
        self.method_ref_candidates_seen = saved_candidates;
        self.method_ref_arity_seen = saved_arity;
        if !result {
            self.restore_bounds(&snapshot);
            if self.record
                && self.lambda_stack.is_empty()
                && !ty::is_unknown(target_resolved)
                && (!type_contains_open_var(target_resolved) || structural_failure)
            {
                let message = if method_ref.method_name.name == "new" {
                    "incompatible types: invalid constructor reference"
                } else {
                    "incompatible types: invalid method reference"
                };
                self.report_span(method_ref.span(), "invalid-method-ref", message.to_owned());
            }
        }
        if let Some((chosen, kind)) = if result {
            self.last_ref_choice.take()
        } else {
            self.last_ref_choice = None;
            None
        } && self.record
            && !self.synthetic(method_ref.span().start(), method_ref.span().end())
        {
            let (s, e) = self.mapped(method_ref.span().start(), method_ref.span().end());
            let kind = match kind {
                RefKind::Constructor => MethodRefKind::Constructor,
                RefKind::Static => MethodRefKind::Static,
                RefKind::Bound => MethodRefKind::Bound,
                RefKind::Unbound => MethodRefKind::Unbound,
            };
            let owner_key = chosen.owner_key.clone();
            let receiver_key = ref_receiver_key
                .filter(|key| !key.is_empty() && key != "unknown")
                .unwrap_or_else(|| owner_key.clone());
            let name = chosen.member.name.clone();
            let erased_params = chosen.member.params.clone();
            self.analysis.method_refs.push(MethodRefRecord {
                start: s,
                end: e,
                owner_key,
                receiver_key,
                name,
                erased_params,
                is_static: chosen.member.is_static,
                is_constructor: chosen.member.is_constructor(),
                kind,
            });
        }
        self.active_infer_vars.truncate(active_start);
        result
    }
    fn super_type_of(&mut self, base: TypeId) -> TypeId {
        if let Some(class_ty) = ty::class_of(base)
            && let Some(info) = self.universe.class_info(&class_ty.name)
        {
            let subst = info.type_vars_subst(&class_ty.args);
            return info
                .superclass
                .map(|s| ty::substitute(s, &subst))
                .unwrap_or_else(ty::unknown);
        }
        ty::unknown()
    }
    fn adapt_bound_method_ref(
        &mut self,
        receiver: TypeId,
        name: &str,
        sam_params: &[TypeId],
        sam_return: TypeId,
        expect_void: bool,
    ) -> bool {
        if ty::is_unknown(receiver) {
            return true;
        }
        let candidates: Vec<ResolvedMember> = self
            .universe
            .find_members(receiver, name)
            .into_iter()
            .filter(|m| m.member.is_method() && !m.member.is_static)
            .collect();
        for candidate in candidates {
            self.method_ref_candidates_seen = true;
            if method_ref_arity_possible(&candidate, sam_params.len(), RefKind::Bound) {
                self.method_ref_arity_seen = true;
            }
            if self.try_method_ref_candidate(
                &candidate,
                sam_params,
                sam_return,
                expect_void,
                RefKind::Bound,
                receiver,
                Vec::new(),
            ) {
                return true;
            }
        }
        false
    }
    fn adapt_type_method_ref(
        &mut self,
        path: &java_lang::ast::Path,
        name: &str,
        sam_params: &[TypeId],
        sam_return: TypeId,
        expect_void: bool,
    ) -> bool {
        let ctx = self.parse_ctx();
        let vars = self.current_type_vars();
        let full = path
            .segments
            .iter()
            .map(|s| s.ident.name.as_str())
            .collect::<Vec<_>>()
            .join(".");
        if let Some(&var) = vars.get(&full) {
            return self.adapt_bound_method_ref(var, name, sam_params, sam_return, expect_void);
        }
        let mut explicit_args = Vec::new();
        for segment in &path.segments {
            if let Some(args) = &segment.args {
                for arg in &args.args {
                    explicit_args.push(self.ast_type_arg(arg, &ctx, &vars));
                }
            }
        }
        let key = self.universe.resolve_class_key(&full, &ctx);
        let info = self.universe.class_info(&key);
        let mut class_args = explicit_args.clone();
        let mut class_fresh = Vec::new();
        if class_args.is_empty()
            && let Some(info) = info.as_ref()
            && !info.type_params.is_empty()
        {
            let mut mapping = HashMap::new();
            for param in &info.type_params {
                let fresh = ty::new_inference_var(&param.name, Vec::new());
                class_fresh.push(fresh);
                self.active_infer_vars.push(fresh);
                mapping.insert(param.var, ty::var_type(fresh));
            }
            for param in &info.type_params {
                let bounds: Vec<TypeId> = param
                    .bounds
                    .iter()
                    .map(|&b| ty::substitute(b, &mapping))
                    .collect();
                if let ty::Ty::Var(var) = ty::get(mapping[&param.var]) {
                    ty::replace_var_bounds(var, bounds);
                }
            }
            class_args = info.type_params.iter().map(|p| mapping[&p.var]).collect();
        }
        let class_ty = ty::class(&key, class_args);
        let class_name = info
            .as_ref()
            .map(|i| i.name.clone())
            .unwrap_or_else(|| full.rsplit('.').next().unwrap_or(&full).to_owned());
        if name == "new" {
            let candidates: Vec<ResolvedMember> = self
                .universe
                .find_members(class_ty, &class_name)
                .into_iter()
                .filter(|m| m.member.is_constructor())
                .collect();
            for candidate in candidates {
                self.method_ref_candidates_seen = true;
                if method_ref_arity_possible(&candidate, sam_params.len(), RefKind::Constructor) {
                    self.method_ref_arity_seen = true;
                }
                if self.try_method_ref_candidate(
                    &candidate,
                    sam_params,
                    sam_return,
                    expect_void,
                    RefKind::Constructor,
                    class_ty,
                    class_fresh.clone(),
                ) {
                    return true;
                }
            }
            return false;
        }
        let mut candidates: Vec<ResolvedMember> = self
            .universe
            .find_members(class_ty, name)
            .into_iter()
            .filter(|m| m.member.is_method())
            .collect();
        candidates.sort_by_key(|candidate| !candidate.member.is_varargs);
        for candidate in candidates {
            let kind = if candidate.member.is_static {
                RefKind::Static
            } else {
                RefKind::Unbound
            };
            self.method_ref_candidates_seen = true;
            if method_ref_arity_possible(&candidate, sam_params.len(), kind) {
                self.method_ref_arity_seen = true;
            }
            if self.try_method_ref_candidate(
                &candidate,
                sam_params,
                sam_return,
                expect_void,
                kind,
                class_ty,
                class_fresh.clone(),
            ) {
                return true;
            }
        }
        false
    }
    #[allow(clippy::too_many_arguments)]
    fn try_method_ref_candidate(
        &mut self,
        candidate: &ResolvedMember,
        sam_params: &[TypeId],
        sam_return: TypeId,
        expect_void: bool,
        kind: RefKind,
        receiver_ty: TypeId,
        mut combined_fresh: Vec<TypeVarId>,
    ) -> bool {
        let snapshot = self.snapshot_bounds();
        let active_start = self.active_infer_vars.len();
        let ok = self.try_method_ref_candidate_inner(
            candidate,
            sam_params,
            sam_return,
            expect_void,
            kind,
            receiver_ty,
            &mut combined_fresh,
        );
        if !ok {
            self.restore_bounds(&snapshot);
            self.active_infer_vars.truncate(active_start);
        } else {
            self.last_ref_choice = Some((candidate.clone(), kind));
        }
        ok
    }
    #[allow(clippy::too_many_arguments)]
    fn try_method_ref_candidate_inner(
        &mut self,
        candidate: &ResolvedMember,
        sam_params: &[TypeId],
        sam_return: TypeId,
        expect_void: bool,
        kind: RefKind,
        receiver_ty: TypeId,
        combined_fresh: &mut Vec<TypeVarId>,
    ) -> bool {
        let mut decl_map = HashMap::new();
        for param in &candidate.member.type_params {
            let fresh = ty::new_inference_var(&param.name, Vec::new());
            combined_fresh.push(fresh);
            self.active_infer_vars.push(fresh);
            decl_map.insert(param.var, ty::var_type(fresh));
        }
        for (declared, bounds) in candidate.type_param_bounds() {
            if let Some(&replacement) = decl_map.get(&declared)
                && let ty::Ty::Var(var) = ty::get(replacement)
                && ty::is_inference_var(var)
            {
                let bounds = bounds
                    .iter()
                    .map(|&b| ty::substitute(b, &decl_map))
                    .collect();
                ty::replace_var_bounds(var, bounds);
            }
        }
        let params: Vec<TypeId> = candidate
            .param_types()
            .iter()
            .map(|&p| ty::substitute(p, &decl_map))
            .collect();
        let return_ty = ty::substitute(candidate.return_type(), &decl_map);
        fn check_params(
            engine: &mut Engine<'_>,
            sam_params: &[TypeId],
            params: &[TypeId],
            varargs: bool,
        ) -> bool {
            if varargs && sam_params.len() != params.len() {
                let fixed = params.len().saturating_sub(1);
                if sam_params.len() < fixed || params.is_empty() {
                    return false;
                }
                for (i, &sam_param) in sam_params.iter().enumerate() {
                    let formal = if i < fixed {
                        params[i]
                    } else {
                        match ty::array_element(params[fixed]) {
                            Some(element) => element,
                            None => return false,
                        }
                    };
                    if !engine.constrain(sam_param, formal, true, 0) {
                        return false;
                    }
                }
                true
            } else {
                if sam_params.len() != params.len() {
                    return false;
                }
                for (i, &sam_param) in sam_params.iter().enumerate() {
                    if !engine.constrain(sam_param, params[i], true, 0) {
                        return false;
                    }
                }
                true
            }
        }
        match kind {
            RefKind::Constructor | RefKind::Static | RefKind::Bound => {
                if !check_params(self, sam_params, &params, candidate.member.is_varargs) {
                    return false;
                }
            }
            RefKind::Unbound => {
                if candidate.member.is_varargs && sam_params.len() != params.len() + 1 {
                    let fixed = params.len().saturating_sub(1);
                    if sam_params.len() < fixed + 1 {
                        return false;
                    }
                    if !self.constrain(sam_params[0], receiver_ty, false, 0) {
                        return false;
                    }
                    for (index, &sam_param) in sam_params.iter().enumerate().skip(1) {
                        let formal_index = index - 1;
                        let formal = if formal_index < fixed {
                            params.get(formal_index).copied()
                        } else {
                            params.get(fixed).and_then(|&p| ty::array_element(p))
                        };
                        let Some(formal) = formal else {
                            return false;
                        };
                        if !self.constrain(sam_param, formal, true, 0) {
                            return false;
                        }
                    }
                } else {
                    if sam_params.len() != params.len() + 1 {
                        return false;
                    }
                    if !self.constrain(sam_params[0], receiver_ty, false, 0) {
                        return false;
                    }
                    for (i, &param) in params.iter().enumerate() {
                        if !self.constrain(sam_params[i + 1], param, true, 0) {
                            return false;
                        }
                    }
                }
            }
        }
        if !expect_void
            && !ty::is_void(return_ty)
            && !self.constrain(return_ty, sam_return, true, 0)
        {
            return false;
        }
        if !combined_fresh.is_empty() {
            let own = std::mem::take(combined_fresh);
            let _ = self.resolve_own_vars(&own);
        }
        true
    }
}

fn is_object_method(method: &ResolvedMember) -> bool {
    let name = method.member.name.as_str();
    let params = method.param_types();
    match name {
        "toString" | "hashCode" => params.is_empty(),
        "equals" => {
            params.len() == 1
                && ty::class_name(params[0]).is_some_and(|n| n.as_ref() == "java.lang.Object")
        }
        _ => false,
    }
}
impl Engine<'_> {
    fn merge_lombok_model(&mut self) {
        let types = self.model.types.clone();
        for (index, ty) in types.iter().enumerate() {
            if ty.name.starts_with('<') {
                continue;
            }
            let key = crate::semantic::canonical_type_key(self.model, index);
            if key.is_empty() {
                continue;
            }
            let enclosing = self.class_enclosing_chain(&key);
            let ctx = self.parse_ctx_with(&enclosing, &[]);
            let existing = self.universe.doc_classes.get(&key).cloned();
            if let Some(existing) = existing {
                let mut vars: HashMap<String, TypeId> = HashMap::new();
                for param in &existing.type_params {
                    vars.insert(param.name.clone(), ty::var_type(param.var));
                }
                let class_self = ty::class(
                    &key,
                    existing
                        .type_params
                        .iter()
                        .map(|p| ty::var_type(p.var))
                        .collect(),
                );
                let mut info = (*existing).clone();
                let mut changed = false;
                for member in &ty.members {
                    if let Some(converted) = self
                        .convert_lombok_member(member, &key, class_self, &ctx, &vars, &info.name)
                    {
                        let duplicate = info.members.iter().any(|known| {
                            known.name == converted.name
                                && known.kind == converted.kind
                                && known.params.len() == converted.params.len()
                        });
                        if !duplicate {
                            info.members.push(converted);
                            changed = true;
                        }
                    }
                }
                if changed {
                    self.universe
                        .doc_classes
                        .insert(key, std::sync::Arc::new(info));
                }
            } else {
                let type_params: Vec<TypeParam> = ty
                    .type_params
                    .iter()
                    .map(|name| TypeParam {
                        var: ty::alloc_var(name),
                        name: name.clone(),
                        bounds: Vec::new(),
                    })
                    .collect();
                let mut vars: HashMap<String, TypeId> = HashMap::new();
                for param in &type_params {
                    vars.insert(param.name.clone(), ty::var_type(param.var));
                }
                let class_self = ty::class(
                    &key,
                    type_params.iter().map(|p| ty::var_type(p.var)).collect(),
                );
                let mut superclass = None;
                let mut interfaces = Vec::new();
                let is_interface = ty.kind == SymbolKind::Interface;
                for (super_index, super_text) in ty.supertypes_full.iter().enumerate() {
                    let parsed = self.universe.parse_type_string(super_text, &ctx, &vars);
                    if super_index == 0 && !is_interface {
                        superclass = Some(parsed);
                    } else {
                        interfaces.push(parsed);
                    }
                }
                if !is_interface && superclass.is_none() && key != "java.lang.Object" {
                    superclass = Some(self.universe.resolve_class_type("Object", Vec::new(), &ctx));
                }
                let simple = ty.name.rsplit('.').next().unwrap_or(&ty.name).to_owned();
                let mut members = Vec::new();
                for member in &ty.members {
                    if let Some(converted) =
                        self.convert_lombok_member(member, &key, class_self, &ctx, &vars, &simple)
                    {
                        members.push(converted);
                    }
                }
                let info = ClassInfo {
                    key: key.clone(),
                    name: simple.clone(),
                    package: self.model.package.clone(),
                    kind: ty.kind,
                    type_params,
                    superclass,
                    interfaces,
                    members,
                    nested: HashMap::new(),
                    inner_nested: HashSet::new(),
                    source_uri: String::new(),
                    origin: MemberOrigin::Doc,
                    name_span: Some((ty.name_start, ty.name_end)),
                    is_final: ty.is_final,
                    is_abstract: ty.is_abstract,
                    is_sealed: false,
                    is_non_sealed: false,
                    permits: Vec::new(),
                };
                self.universe
                    .doc_classes
                    .insert(key.clone(), std::sync::Arc::new(info));
                if let Some((outer, _)) = key.rsplit_once('.') {
                    if self.universe.doc_classes.contains_key(outer) {
                        self.universe
                            .doc_nested
                            .insert((outer.to_owned(), simple.clone()), key.clone());
                    } else if !self.universe.doc_top_level.contains_key(&simple) {
                        self.universe.doc_top_level.insert(simple, key.clone());
                    }
                }
            }
        }
    }

    fn class_enclosing_chain(&self, key: &str) -> Vec<String> {
        let mut chain = Vec::new();
        let mut current = key;
        while let Some((parent, _)) = current.rsplit_once('.') {
            if self.universe.doc_classes.contains_key(parent) {
                chain.push(parent.to_owned());
            }
            current = parent;
        }
        chain
    }

    fn convert_lombok_member(
        &mut self,
        member: &crate::model::MemberType,
        owner_key: &str,
        class_self: TypeId,
        ctx: &ParseContext,
        vars: &HashMap<String, TypeId>,
        owner_name: &str,
    ) -> Option<MemberInfo> {
        let is_ctor = member.kind == SymbolKind::Constructor;
        let return_type = if is_ctor {
            class_self
        } else if member.type_display.is_empty() || member.type_display == "void" {
            if member.type_display == "void" {
                ty::void_type()
            } else {
                self.universe
                    .parse_type_string(&member.type_name, ctx, vars)
            }
        } else {
            self.universe
                .parse_type_string(&member.type_display, ctx, vars)
        };
        let mut params = Vec::new();
        let mut param_names = Vec::new();
        let mut is_varargs = false;
        let (_, param_text) = crate::typeenv::split_detail(&member.detail, &member.name);
        for raw in crate::typeenv::split_params_text(&param_text) {
            let (type_text, name) = crate::typeenv::split_param_text(&raw);
            let type_text = type_text.trim();
            if let Some(stripped) = type_text.strip_suffix("...") {
                is_varargs = true;
                let element = self.universe.parse_type_string(stripped.trim(), ctx, vars);
                params.push(ty::array(element));
            } else {
                params.push(self.universe.parse_type_string(type_text, ctx, vars));
            }
            if let Some(name) = name {
                param_names.push(name);
            }
        }
        let visibility = if member.is_private {
            Visibility::Private
        } else if member.is_protected {
            Visibility::Protected
        } else if member.is_public {
            Visibility::Public
        } else {
            Visibility::Package
        };
        let erased_sig = if is_ctor {
            ty::erased_signature(owner_name, &params)
        } else {
            ty::erased_signature(&member.name, &params)
        };
        Some(MemberInfo {
            name: member.name.clone(),
            kind: member.kind,
            is_static: member.is_static,
            is_final: member.is_final,
            visibility,
            is_abstract: member.is_abstract,
            is_default: member.is_default,
            is_deprecated: member.is_deprecated,
            is_varargs,
            type_params: Vec::new(),
            params,
            param_names,
            return_type,
            erased_sig,
            name_span: Some((member.name_start, member.name_end)),
            source_uri: String::new(),
            origin: MemberOrigin::Doc,
            owner_key: owner_key.to_owned(),
            throws: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn analysis_snapshot(model: &SemanticModel) -> Vec<String> {
        let mut out = Vec::new();
        let Some(analysis) = model.analysis.as_ref() else {
            out.push("no-analysis".to_owned());
            return out;
        };
        for l in &analysis.locals {
            out.push(format!(
                "L {} {} {} {} {} {}",
                l.name, l.display, l.detail, l.name_start, l.name_end, l.owner_type
            ));
        }
        for c in &analysis.calls {
            out.push(format!(
                "C {} {} {} {} {} {} {} {} {} {} {} {} {} {}",
                c.name,
                c.name_start,
                c.name_end,
                c.is_constructor,
                ty::render_type(c.receiver_ty),
                c.arg_types
                    .iter()
                    .map(|&t| ty::render_type(t))
                    .collect::<Vec<_>>()
                    .join(","),
                c.param_types
                    .iter()
                    .map(|&t| ty::render_type(t))
                    .collect::<Vec<_>>()
                    .join(","),
                ty::render_type(c.return_ty),
                c.signature,
                c.owner_key,
                c.owner_name,
                c.is_varargs,
                c.is_static,
                c.checked_throws
                    .iter()
                    .map(|&t| ty::render_type(t))
                    .collect::<Vec<_>>()
                    .join(","),
            ));
        }
        for f in &analysis.fields {
            out.push(format!(
                "F {} {} {} {} {} {}",
                f.name,
                f.name_start,
                f.name_end,
                ty::render_type(f.ty),
                f.owner_key,
                f.is_static
            ));
        }
        for r in &analysis.method_refs {
            out.push(format!(
                "R {} {} {} {} {} {} {}",
                r.start,
                r.end,
                r.owner_key,
                r.receiver_key,
                r.name,
                r.erased_params
                    .iter()
                    .map(|&t| ty::render_type(t))
                    .collect::<Vec<_>>()
                    .join(","),
                r.kind as u8
            ));
        }
        let mut exprs: Vec<String> = analysis
            .exprs
            .iter()
            .map(|e| {
                format!(
                    "E {} {} {} {} {}",
                    e.start,
                    e.end,
                    ty::render_type(e.ty),
                    e.is_type,
                    e.static_context
                )
            })
            .collect();
        exprs.sort();
        out.extend(exprs);
        let mut diags: Vec<String> = analysis
            .diagnostics
            .iter()
            .map(|d| {
                format!(
                    "D {} {} {} {} {} {} {} {} {} {}",
                    d.start,
                    d.end,
                    d.severity,
                    d.code,
                    d.message,
                    d.from_type.map(ty::render_type).unwrap_or_default(),
                    d.to_type.map(ty::render_type).unwrap_or_default(),
                    d.castable,
                    d.unwrap_optional,
                    d.conversion_context as u8,
                )
            })
            .collect();
        diags.sort();
        out.extend(diags);
        for l in &model.locals {
            out.push(format!(
                "ML {} {} {} {} {}",
                l.name, l.type_display, l.detail, l.name_start, l.name_end
            ));
        }
        out
    }

    #[test]
    fn incremental_analysis_matches_fresh_on_random_edits() {
        let base = r#"package demo;
import java.util.*;
class Sample {
  private int value = 1;
  private final String name = "x";
  String helper(int x) { return name + x; }
  int compute(List<String> items, int n) {
    int total = value;
    for (String item : items) {
      if (item.length() > n) { total += item.length(); }
    }
    Runnable r = () -> { int local = total + 1; value = local; };
    Function<String, Integer> f = String::length;
    r.run();
    return f.apply(name) + total;
  }
}
"#;
        let _ = crate::builtins::builtins();
        let mut text = base.to_owned();
        let parse = |text: &str, previous: Option<(&SemanticModel, &str)>| {
            crate::model::with_flow_analysis(|| {
                crate::model::with_builtin_fallback(|| {
                    if let Some((prev, old)) = previous {
                        SemanticModel::parse_with_error_analyzed_incremental(
                            text,
                            Some((prev, old)),
                            true,
                        )
                    } else {
                        SemanticModel::parse_with_error_analyzed_with_workspace(text)
                    }
                })
            })
        };
        let (mut model, _) = parse(&text, None);
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut next = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize
        };
        let snippets = [
            "int t = 0;
",
            "total = total + 1;
",
            "if (total > 2) { total--; }
",
            "String s = item.trim();
",
            "// comment
",
            "n += 1;
",
            "value = n;
",
        ];
        let mut body_start = text.find("int total = value;").unwrap();
        let mut body_end = text.rfind("    return f.apply(name) + total;").unwrap();
        for _step in 0..200 {
            let old = text.clone();
            let op = next() % 7;
            let pos = if op < 4 {
                body_start + next() % (body_end - body_start)
            } else {
                next() % text.len().max(1)
            };
            match op {
                0 | 4 => {
                    text.insert(pos, ' ');
                }
                1 => {
                    let p = (body_start + next() % (body_end - body_start)).min(text.len());
                    text.insert_str(p, snippets[next() % snippets.len()]);
                }
                2 => {
                    if body_end > body_start + 4 {
                        let p = body_start + next() % (body_end - body_start - 2);
                        text.replace_range(p..p + 1, "");
                    }
                }
                3 => {
                    let p = (body_start + next() % (body_end - body_start)).min(text.len());
                    text.insert(p, 'x');
                }
                5 => {
                    let from = text.find("helper(int x)").unwrap_or(0);
                    if from > 0 {
                        text.replace_range(from..from + 6, "helpXr");
                    }
                }
                _ => {
                    if let Some(p) = text.find("import java.util.*;") {
                        if text.len() > p + 22 {
                            text.replace_range(p..p + 19, "");
                        }
                    }
                }
            }
            if text == old {
                continue;
            }
            body_start = text.find("int total = value;").unwrap_or(0);
            body_end = text
                .rfind("    return f.apply(name) + total;")
                .unwrap_or(text.len());
            let previous = model
                .as_ref()
                .map(|previous_model| (previous_model, old.as_str()));
            let (incremental, _) = parse(&text, previous);
            let (fresh, _) = SemanticModel::parse_with_error_analyzed_with_workspace(&text);
            match (&incremental, &fresh) {
                (Some(i), Some(f)) => {
                    assert_eq!(
                        analysis_snapshot(i),
                        analysis_snapshot(f),
                        "incremental differs after edit at step {_step}
{text}"
                    );
                }
                (None, None) => {}
                _ => panic!("parse mismatch after step {_step}"),
            }
            model = incremental;
        }
    }
    #[test]
    fn body_edit_invalidates_declaration_diagnostics() {
        crate::builtins::builtins();
        let old = "class T { int a = b; int b = 1; }";
        let new = "class T { int a = 1; int b = 1; }";
        let (old_model, _) = SemanticModel::parse_with_error_analyzed(old);
        let old_model = old_model.unwrap();
        let (incremental, _) = SemanticModel::parse_with_error_analyzed_incremental(
            new,
            Some((&old_model, old)),
            false,
        );
        let incremental = incremental.unwrap();
        let (fresh, _) = SemanticModel::parse_with_error_analyzed(new);
        let fresh = fresh.unwrap();
        let messages = |model: &SemanticModel| {
            model
                .analysis
                .as_ref()
                .unwrap()
                .diagnostics
                .iter()
                .map(|d| d.message.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(messages(&incremental), messages(&fresh));
        assert!(messages(&fresh).is_empty(), "{:?}", messages(&fresh));
        assert!(
            !messages(&old_model).is_empty(),
            "old forward reference should be reported"
        );
    }

    #[test]
    fn resolves_inherited_method_via_workspace() {
        use std::sync::Arc;
        crate::semantic::register_file(
            "base",
            Arc::new(
                SemanticModel::parse("package p; class Base { boolean isNew(){return false;} }")
                    .unwrap(),
            ),
        );
        crate::semantic::register_file(
            "person",
            Arc::new(
                SemanticModel::parse(
                    "package p; class Person extends Base { String getName(){return \"\";} }",
                )
                .unwrap(),
            ),
        );
        let (model, _) = SemanticModel::parse_with_error_analyzed(
            "package p; class Owner extends Person { void f(){ boolean b = this.isNew(); } }",
        );
        let model = model.unwrap();
        let analysis = model.analysis.as_ref().unwrap();
        let call = analysis.calls.iter().find(|c| c.name == "isNew").unwrap();
        assert!(call.chosen.is_some());
    }

    #[test]
    fn diamond_infers_from_target_and_arguments() {
        let src = "import java.util.List; interface Page<T> {} class PageImpl<T> implements Page<T> { PageImpl(List<T> items) {} } class Owner {} class Use { void f(){ Page<Owner> tasks = new PageImpl<>(List.of(new Owner(), new Owner())); } }";
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let analysis = model.analysis.as_ref().unwrap();
        let call = analysis
            .calls
            .iter()
            .find(|c| c.is_constructor && c.name == "PageImpl")
            .unwrap();
        assert_eq!(call.signature, "PageImpl(List<Owner> items)");
    }

    #[test]
    fn resolves_bound_method_ref_on_local_and_expression() {
        crate::builtins::builtins();
        let src = r#"import java.util.List;
import java.util.ArrayList;
class T {
  void f(List<String> collection) {
    List<String> elements = new ArrayList<>();
    collection.forEach(elements::add);
  }
}"#;
        let (model, _) =
            crate::model::with_builtin_fallback(|| SemanticModel::parse_with_error_analyzed(src));
        let model = model.unwrap();
        let analysis = model.analysis.as_ref().unwrap();
        let call = analysis.calls.iter().find(|c| c.name == "forEach").unwrap();
        assert_eq!(
            call.signature,
            "void forEach(Consumer<? super String> action)"
        );
        assert!(call.chosen.is_some());
    }

    #[test]
    fn resolves_single_static_import_with_generic_inference() {
        crate::builtins::builtins();
        let src = r#"import java.util.Map;
import java.util.Set;
import static java.util.Collections.max;
class T {
  Map<Character, String> map;
  char f() {
    return max(map.keySet());
  }
}"#;
        let (model, _) =
            crate::model::with_builtin_fallback(|| SemanticModel::parse_with_error_analyzed(src));
        let model = model.unwrap();
        let analysis = model.analysis.as_ref().unwrap();
        let call = analysis.calls.iter().find(|c| c.name == "max").unwrap();
        assert!(call.chosen.is_some());
        assert_eq!(ty::render_type(call.return_ty), "Character");
    }

    #[test]
    fn lub_prefers_common_supertype() {
        crate::builtins::builtins();
        let src = "class A {} class B extends A {} class T { void f(boolean flag, B b, A a) { var x = flag ? b : a; } }";
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let local = model
            .analysis
            .as_ref()
            .unwrap()
            .locals
            .iter()
            .find(|local| local.name == "x")
            .unwrap();
        assert_eq!(ty::render_type(local.ty), "A");
    }

    #[test]
    fn resolves_nested_type_inherited_from_superclass() {
        crate::builtins::builtins();
        let src = "class Base { static class Inner { void ping() {} } } class Sub extends Base { Inner value; void f() { value.ping(); } }";
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let call = model
            .analysis
            .as_ref()
            .unwrap()
            .calls
            .iter()
            .find(|call| call.name == "ping")
            .unwrap();
        let chosen = call.chosen.as_ref().expect("chosen ping");
        assert!(chosen.owner_key.ends_with("Inner"), "{}", chosen.owner_key);
    }

    #[test]
    fn resolves_enum_constants_in_annotation_declarations() {
        crate::builtins::builtins();
        let src = r#"import static java.lang.annotation.ElementType.FIELD;
import static java.lang.annotation.RetentionPolicy.CLASS;
@Retention(CLASS)
@interface T {
  ElementType e = FIELD;
}"#;
        let (model, _) =
            crate::model::with_builtin_fallback(|| SemanticModel::parse_with_error_analyzed(src));
        let model = model.unwrap();
        let fields = &model.analysis.as_ref().unwrap().fields;
        let class = fields
            .iter()
            .find(|field| field.name == "CLASS")
            .expect("CLASS field");
        assert_eq!(class.owner_key, "java.lang.annotation.RetentionPolicy");
        assert_eq!(ty::render_type(class.ty), "RetentionPolicy");
        let element = fields
            .iter()
            .find(|field| field.name == "FIELD")
            .expect("FIELD field");
        assert_eq!(ty::render_type(element.ty), "ElementType");
    }

    #[test]
    fn explicit_lambda_supertype_resolves_other_lambda_parameters() {
        crate::builtins::builtins();
        let src = r#"
interface Sup<A> { A get(); }
interface Cons<A, B> { void accept(A a, B b); }
interface Bin<A> { A apply(A a, A b); }
interface Fun<A, R> { R apply(A a); }
class Collector<T, A, R> {
  static <T, A, R> Collector<T, A, R> of(Sup<A> s, Cons<A, T> c, Bin<A> b, Fun<A, R> f) { return null; }
}
class Multiset<E> {}
class TreeMultiset<E> extends Multiset<E> {}
class Test {
  <T, E> Collector<T, ?, Multiset<E>> f() {
    return Collector.of(() -> new TreeMultiset<E>(), (multiset, t) -> {}, (multiset1, multiset2) -> multiset1, (Multiset<E> multiset) -> multiset);
  }
}
"#;
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let analysis = model.analysis.as_ref().unwrap();
        let params: Vec<(String, String)> = analysis
            .locals
            .iter()
            .filter(|local| local.name.starts_with("multiset") || local.name == "t")
            .map(|local| (local.name.clone(), local.display.clone()))
            .collect();
        assert_eq!(params.len(), 5, "{params:?}");
        assert!(
            params
                .iter()
                .all(|(name, display)| name == "t" && display == "T"
                    || name.starts_with("multiset") && display == "Multiset<E>"),
            "{params:?}"
        );
        let call = analysis
            .calls
            .iter()
            .find(|call| call.name == "of")
            .unwrap();
        assert!(call.chosen.is_some());
    }

    #[test]
    fn raw_generic_erases_only_when_enabled_for_debugger() {
        crate::builtins::builtins();
        let src = r#"
class Box<T> {
  T value;
  T get() { return value; }
}
class Table<R, C, V> {
  static <R, C, V> Table<R, C, V> create() { return new Table<>(); }
}
class Test {
  Table<String, Integer, Character> make() {
    Table<String, Integer, Character> table = Table.create();
    return table;
  }
  @SuppressWarnings("rawtypes")
  Object raw() {
    Box box = new Box();
    return box.get();
  }
}
"#;
        let (model, issue) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        assert!(issue.is_none(), "unexpected issue: {issue:?}");
        let analysis = model.analysis.as_ref().unwrap();
        let create = analysis
            .calls
            .iter()
            .find(|call| call.name == "create")
            .unwrap();
        assert_eq!(
            ty::render_type(create.return_ty),
            "Table<String, Integer, Character>"
        );
        let get = analysis
            .calls
            .iter()
            .find(|call| call.name == "get")
            .unwrap();
        assert_eq!(ty::render_type(get.return_ty), "unknown");

        let (model, issue) = ty::with_raw_erasure(|| SemanticModel::parse_with_error_analyzed(src));
        let model = model.unwrap();
        assert!(issue.is_none(), "unexpected issue: {issue:?}");
        let analysis = model.analysis.as_ref().unwrap();
        let get = analysis
            .calls
            .iter()
            .find(|call| call.name == "get")
            .unwrap();
        assert_eq!(ty::render_type(get.return_ty), "Object");
    }

    #[test]
    fn renders_parameterized_enclosing_type_for_inner_class() {
        crate::builtins::builtins();
        let src = "class Box<E> { class Target {} void expect(Target target) {} void run() { expect(new Target()); } }";
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let call = model
            .analysis
            .as_ref()
            .unwrap()
            .calls
            .iter()
            .find(|call| call.name == "expect")
            .unwrap();
        assert_eq!(call.signature, "void expect(Box<E>.Target target)");
    }

    #[test]
    fn bounded_generic_overload_beats_object_overload() {
        crate::builtins::builtins();
        let src = r#"
interface MyComparable<T> { int compareTo(T other); }
class C implements MyComparable<C> { public int compareTo(C other) { return 0; } }
class Subject {}
class ComparableSubject<T> {}
class A {}
class Truth {
  static <T extends MyComparable<T>> ComparableSubject<T> assertThat(T actual) { return null; }
  static Subject assertThat(Object actual) { return null; }
}
class Use { void f(C c, A a) { var s = Truth.assertThat(c); var t = Truth.assertThat(a); } }
"#;
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let analysis = model.analysis.as_ref().unwrap();
        let local = analysis
            .locals
            .iter()
            .find(|local| local.name == "s")
            .unwrap();
        assert_eq!(local.display, "ComparableSubject<C>");
        let plain = analysis
            .locals
            .iter()
            .find(|local| local.name == "t")
            .unwrap();
        assert_eq!(plain.display, "Subject");
        let calls: Vec<_> = analysis
            .calls
            .iter()
            .filter(|call| call.name == "assertThat")
            .collect();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0].signature,
            "<T> ComparableSubject<C> assertThat(T actual)"
        );
        assert_eq!(calls[1].signature, "Subject assertThat(Object actual)");
    }

    #[test]
    fn nested_generic_call_uses_expected_argument_type() {
        crate::builtins::builtins();
        let src = r#"
interface MyCmp<T> {}
class Ord<T> implements MyCmp<T> {
  static <C extends Comparable> Ord<C> natural() { return null; }
}
class Builder<E> { Builder(MyCmp<? super E> comparator) {} }
class ISM<E extends Comparable<?>> {
  Builder<E> naturalOrder() { return new Builder<>(Ord.natural()); }
  static <E extends Comparable<?>> ISM<E> copyOf(E[] elements) {
    return copyOf(Ord.natural(), java.util.Arrays.asList(elements));
  }
  static <E extends Comparable<?>> ISM<E> copyOf(MyCmp<? super E> c, java.util.List<E> list) { return null; }
}
"#;
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let analysis = model.analysis.as_ref().unwrap();
        let natural: Vec<_> = analysis
            .calls
            .iter()
            .filter(|call| call.name == "natural")
            .collect();
        assert_eq!(natural.len(), 2);
        for call in natural {
            assert_eq!(ty::render_type(call.return_ty), "Ord<E>");
        }
    }

    #[test]
    fn explicit_super_constructor_uses_supertype_arguments() {
        crate::builtins::builtins();
        let src = r#"
class Base<T> { Base(java.util.List<T> items) {} }
class Sub extends Base<String> {
  Sub() { super(java.util.List.of("x")); }
}
"#;
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let analysis = model.analysis.as_ref().unwrap();
        let call = analysis
            .calls
            .iter()
            .find(|call| call.is_constructor && call.name == "Base")
            .unwrap();
        assert_eq!(call.signature, "Base(List<T> items)");
    }

    #[test]
    fn records_array_length_and_qualified_this_fields() {
        crate::builtins::builtins();
        let src = "class Outer { Object f(int[] a) { int n = a.length; return Outer.this; } }";
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let fields = &model.analysis.as_ref().unwrap().fields;
        let length = fields.iter().find(|field| field.name == "length").unwrap();
        assert_eq!(ty::render_type(length.ty), "int");
        let this = fields.iter().find(|field| field.name == "this").unwrap();
        assert_eq!(ty::render_type(this.ty), "Outer");
    }

    #[test]
    fn interface_declared_object_method_keeps_interface_owner() {
        crate::builtins::builtins();
        let src = "interface Api { int hashCode(); } class Use { int f(Api api) { return api.hashCode(); } }";
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let call = model
            .analysis
            .as_ref()
            .unwrap()
            .calls
            .iter()
            .find(|call| call.name == "hashCode")
            .unwrap();
        assert_eq!(
            call.chosen.as_ref().map(|member| member.owner_key.as_str()),
            Some("Api")
        );
    }

    #[test]
    fn generic_argument_matches_bound_containing_inference_vars() {
        crate::builtins::builtins();
        let src = "interface MM<K,V>{} interface TMG<K,V,M extends MM<K,V>>{} class R<K,V,M extends MM<K,V>> implements TMG<K,V,M>{} class B<K,V,M extends MM<K,V>> { static <K,V,M extends MM<K,V>> B<K,V,M> using(TMG<K,V,M> g){return null;} void f(){ using(new R<K,V,M>()); } }";
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let call = model
            .analysis
            .as_ref()
            .unwrap()
            .calls
            .iter()
            .find(|call| call.name == "using")
            .unwrap();
        assert!(call.chosen.is_some());
        assert_eq!(ty::render_type(call.return_ty), "B<K, V, M>");
    }

    #[test]
    fn enum_constant_body_method_call_resolves() {
        crate::builtins::builtins();
        let src = "enum E { A { int f(int x) { return f(x); } } }";
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let call = model
            .analysis
            .as_ref()
            .unwrap()
            .calls
            .iter()
            .find(|call| call.name == "f")
            .unwrap();
        assert_eq!(call.signature, "int f(int x)");
    }

    #[test]
    fn switch_case_records_selector_enum_constant() {
        crate::builtins::builtins();
        let src = "enum Color { RED, BLUE } class Use { int f(Color c) { switch (c) { case RED: return 1; default: return 0; } } }";
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let field = model
            .analysis
            .as_ref()
            .unwrap()
            .fields
            .iter()
            .find(|field| field.name == "RED")
            .unwrap();
        assert_eq!(ty::render_type(field.ty), "Color");
    }

    #[test]
    fn inner_class_inherits_outer_type_variables() {
        crate::builtins::builtins();
        let src = r#"class Outer<E> {
  class Inner { java.util.List<E> items; }
  void expect(java.util.Collection<E> expected) {}
  void expect(E... elements) {}
  void run(Inner inner) { expect(inner.items); }
}"#;
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let call = model
            .analysis
            .as_ref()
            .unwrap()
            .calls
            .iter()
            .find(|call| call.name == "expect")
            .unwrap();
        assert_eq!(call.signature, "void expect(Collection<E> expected)");
    }

    #[test]
    fn incomplete_call_records_receiver_type_for_completion() {
        crate::builtins::builtins();
        let src = "import java.util.Collections; class T { void f() { MinimalIterable.from(Collections. } }";
        let (model, _) =
            crate::model::with_builtin_fallback(|| SemanticModel::parse_with_error_analyzed(src));
        let model = model.unwrap();
        let recorded = model.analysis.as_ref().unwrap().exprs.iter().any(|expr| {
            ty::class_name(expr.ty).is_some_and(|name| &*name == "java.util.Collections")
        });
        assert!(recorded);
    }

    #[test]
    fn diamond_constructor_argument_keeps_target_type() {
        crate::builtins::builtins();
        let src = r#"
import java.util.*;
abstract class Base<K, V> {
  Base(Map<K, V> forward, Map<V, K> backward) {}
}
class EntryMap<K, V> extends HashMap<K, V> {}
class Use {
  Base<Integer, String> f() {
    return new Base<Integer, String>(new EntryMap<>(), new EntryMap<>()) {};
  }
}
"#;
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let analysis = model.analysis.as_ref().unwrap();
        assert!(
            !analysis
                .diagnostics
                .iter()
                .any(|d| d.code == "unresolved-constructor"),
            "{:?}",
            analysis.diagnostics
        );
        let call = analysis
            .calls
            .iter()
            .find(|c| c.is_constructor && c.name == "Base")
            .unwrap();
        assert!(call.chosen.is_some());
    }

    #[test]
    fn generic_return_resolves_workspace_supertype_hierarchy() {
        use std::sync::Arc;
        crate::builtins::builtins();
        for (key, source) in [
            (
                "file:///ret-hier/EndpointPair.java",
                "package rethier; public class EndpointPair<N> {}",
            ),
            (
                "file:///ret-hier/UnmodifiableIterator.java",
                "package rethier; public abstract class UnmodifiableIterator<E> {}",
            ),
            (
                "file:///ret-hier/AbstractIterator.java",
                "package rethier; public abstract class AbstractIterator<T> extends UnmodifiableIterator<T> {}",
            ),
            (
                "file:///ret-hier/EndpointPairIterator.java",
                "package rethier; public abstract class EndpointPairIterator<N> extends AbstractIterator<EndpointPair<N>> { public static <N> EndpointPairIterator<N> of(Graph<N> g) { return null; } }",
            ),
            (
                "file:///ret-hier/Graph.java",
                "package rethier; public class Graph<N> {}",
            ),
        ] {
            crate::semantic::register_file(key, Arc::new(SemanticModel::parse(source).unwrap()));
        }
        let src = r#"
package rethier;
public class Owner<N> {
  UnmodifiableIterator<EndpointPair<N>> edges() {
    return EndpointPairIterator.of(this);
  }
}
"#;
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let analysis = model.analysis.as_ref().unwrap();
        assert!(
            !analysis
                .diagnostics
                .iter()
                .any(|d| d.message.contains("incompatible types")),
            "{:?}",
            analysis.diagnostics
        );
        assert!(
            model
                .issues
                .iter()
                .all(|issue| !issue.message.contains("incompatible types")),
            "{:?}",
            model.issues
        );
    }

    #[test]
    fn nested_record_pattern_not_shadowed_by_workspace_package_types() {
        use std::sync::Arc;
        crate::builtins::builtins();
        crate::semantic::register_file(
            "file:///shadow/helper.java",
            Arc::new(SemanticModel::parse("package shadowcase; class A {} class B {}").unwrap()),
        );
        let src = "package shadowcase; class Owner { sealed interface S permits A, B {} record A(int x) implements S {} record B(String s) implements S {} int f(S s) { return switch (s) { case A(int x) -> x; case B(String t) -> t.length(); }; } }";
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let analysis = model.analysis.as_ref().unwrap();
        assert!(
            !analysis
                .diagnostics
                .iter()
                .any(|d| d.code == "dominated-case"),
            "{:?}",
            analysis.diagnostics
        );
    }

    #[test]
    fn reports_narrowing_array_length_and_generic_primitive_arg() {
        crate::builtins::builtins();
        let src = "class Use { void f() { byte b = 1; b = b + 1; int[] a = new int[1]; a.length = 2; java.util.List<int> l; int k = 1; switch (k) { case k: break; } } }";
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let codes: Vec<&str> = model
            .analysis
            .as_ref()
            .unwrap()
            .diagnostics
            .iter()
            .map(|d| d.code)
            .collect();
        assert!(codes.contains(&"incompatible-types"), "{codes:?}");
        assert!(codes.contains(&"assign-final"), "{codes:?}");
        assert!(codes.contains(&"unexpected-type"), "{codes:?}");
        assert!(codes.contains(&"constant-expression"), "{codes:?}");
    }

    #[test]
    fn reports_condition_instanceof_defaults_and_recursive_constructor() {
        crate::builtins::builtins();
        let src = r#"
class CondCheck {
  void f(String s) { if (s instanceof Integer) {} }
  CondCheck() { this(); }
  static class Lit<T> { Class<T> c = T.class; }
}
interface IA { default void g() {} }
interface IB { default void g() {} }
class DefaultConflict implements IA, IB {}
"#;
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let codes: Vec<&str> = model
            .analysis
            .as_ref()
            .unwrap()
            .diagnostics
            .iter()
            .map(|d| d.code)
            .collect();
        assert!(codes.contains(&"incompatible-types"), "{codes:?}");
        assert!(
            codes.contains(&"recursive-constructor-invocation"),
            "{codes:?}"
        );
        assert!(codes.contains(&"class-literal"), "{codes:?}");
        assert!(codes.contains(&"default-conflict"), "{codes:?}");
    }

    #[test]
    fn picks_primitive_overload() {
        let (model, _) = SemanticModel::parse_with_error_analyzed(
            "class T { void a(String s, byte b) {} void a(String s, boolean b) {} void f() { a(\"x\", true); } }",
        );
        let model = model.unwrap();
        let analysis = model.analysis.as_ref().unwrap();
        let call = analysis.calls.iter().find(|c| c.name == "a").unwrap();
        assert_eq!(call.signature, "void a(String s, boolean b)");
    }

    #[test]
    fn generic_call_infers_through_diamond_and_target_typed_argument() {
        crate::builtins::builtins();
        let src = r#"
import java.util.*;
class TargetInference {
  static <T> void assertNextPermutation(List<T> expected, Iterator<List<T>> permutations) {}
  void f(Iterator<List<Integer>> permutations) {
    assertNextPermutation(new ArrayList<>(), permutations);
    assertNextPermutation(Collections.emptyList(), permutations);
  }
}
"#;
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let analysis = model.analysis.as_ref().unwrap();
        assert!(
            !analysis
                .diagnostics
                .iter()
                .any(|d| d.code == "no-suitable-method"),
            "{:?}",
            analysis.diagnostics
        );
        let calls: Vec<_> = analysis
            .calls
            .iter()
            .filter(|call| call.name == "assertNextPermutation")
            .collect();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|call| call.chosen.is_some()));
    }

    #[test]
    fn inherited_nested_type_wins_over_enclosing_type_of_same_name() {
        crate::builtins::builtins();
        let src = r#"
class OuterCases {
  static abstract class KeySet {
    KeySet(int value) {}
    abstract void add();
  }
  static abstract class Entries {
    Entries(int value) {}
  }
  static class Base {
    static class KeySet {
      KeySet() {}
      void add() {}
    }
    static class Entries {
      Entries() {}
    }
  }
  static class Sub extends Base {
    KeySet keys = new KeySet();
    Entries entries = new Entries();
  }
}
"#;
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let analysis = model.analysis.as_ref().unwrap();
        assert!(
            analysis.diagnostics.is_empty(),
            "{:?}",
            analysis.diagnostics
        );
        let key_set = analysis
            .calls
            .iter()
            .find(|call| call.is_constructor && call.name == "KeySet")
            .unwrap();
        assert!(
            key_set.owner_key.ends_with("Base.KeySet"),
            "{}",
            key_set.owner_key
        );
        let entries = analysis
            .calls
            .iter()
            .find(|call| call.is_constructor && call.name == "Entries")
            .unwrap();
        assert!(
            entries.owner_key.ends_with("Base.Entries"),
            "{}",
            entries.owner_key
        );
    }

    #[test]
    fn supertype_header_does_not_use_current_class_inherited_nested_types() {
        crate::builtins::builtins();
        let src = r#"
interface SplSource {
  interface OfPrimitive<A, B, C> extends SplSource {}
  interface OfInt extends OfPrimitive<Integer, Integer, OfInt> {}
}
class HeaderNested {
  static abstract class OfPrimitive<T_CONS, T_SPLITR extends SplSource.OfPrimitive<Integer, T_CONS, T_SPLITR>>
      implements SplSource.OfPrimitive<Integer, T_CONS, T_SPLITR> {}
  static class OfInt extends OfPrimitive<Integer, SplSource.OfInt> implements SplSource.OfInt {}
}
"#;
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let analysis = model.analysis.as_ref().unwrap();
        assert!(
            analysis.diagnostics.is_empty(),
            "{:?}",
            analysis.diagnostics
        );
    }

    #[test]
    fn private_nested_superclass_type_hides_inherited_interface_type() {
        crate::builtins::builtins();
        let src = r#"
interface NestedSource { class Item<A, B> {} }
class PrivateNestedBase implements NestedSource {
  private static class Item<A, B> {}
}
class OuterItem {
  static class Item<T> {}
  static class Sub extends PrivateNestedBase { Item<String> value; }
}
"#;
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let analysis = model.analysis.as_ref().unwrap();
        assert!(
            analysis.diagnostics.is_empty(),
            "{:?}",
            analysis.diagnostics
        );
    }

    #[test]
    fn lub_intersection_allows_predicates_for_each_common_interface() {
        crate::builtins::builtins();
        let src = r#"
import java.util.function.Predicate;
interface X {}
interface Y {}
class A implements X, Y {}
class B implements X, Y {}
class Fluent<E> {
  Fluent<E> filter(Predicate<? super E> predicate) { return this; }
  static <T> Fluent<T> concat(Iterable<? extends T> a, Iterable<? extends T> b) { return null; }
}
class Use {
  void f(Iterable<A> a, Iterable<B> b, Predicate<X> px, Predicate<Y> py) {
    Fluent<?> unused = Fluent.concat(a, b).filter(px).filter(py);
  }
}
"#;
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let analysis = model.analysis.as_ref().unwrap();
        assert!(
            !analysis
                .diagnostics
                .iter()
                .any(|d| d.code == "no-suitable-method"),
            "{:?}",
            analysis.diagnostics
        );
        let filters: Vec<_> = analysis
            .calls
            .iter()
            .filter(|call| call.name == "filter")
            .collect();
        assert_eq!(filters.len(), 2);
        assert!(filters.iter().all(|call| call.chosen.is_some()));
    }

    #[test]
    fn lub_intersection_is_assignable_to_common_interface() {
        crate::builtins::builtins();
        let src = r#"
import java.util.*;
class CustomArraySet<E> extends AbstractSet<E> {
  public Iterator<E> iterator() { return null; }
  public int size() { return 0; }
}
abstract class CustomImmutableSet<E> extends AbstractCollection<E> implements Set<E> {}
class Use {
  static <T> T firstNonNull(T first, T second) { return first; }
  Set<String> f(CustomArraySet<String> a, CustomImmutableSet<String> b) {
    return firstNonNull(a, b);
  }
}
"#;
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let analysis = model.analysis.as_ref().unwrap();
        assert!(
            !analysis
                .diagnostics
                .iter()
                .any(|d| d.code == "incompatible-types"),
            "{:?}",
            analysis.diagnostics
        );
        let call = analysis
            .calls
            .iter()
            .find(|call| call.name == "firstNonNull")
            .unwrap();
        assert!(call.chosen.is_some());
        assert!(
            matches!(ty::get(call.return_ty), ty::Ty::Intersection(_))
                || ty::class_name(call.return_ty).is_some_and(|name| name.ends_with("Set")),
            "{}",
            ty::render_type(call.return_ty)
        );
    }

    #[test]
    fn intersection_type_mismatch_is_reported() {
        crate::builtins::builtins();
        let src = r#"
class Use {
  <T> T pick(T a, T b) { return a; }
  void f() { String s = pick("a", 1); }
}
"#;
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let analysis = model.analysis.as_ref().unwrap();
        assert!(
            analysis
                .diagnostics
                .iter()
                .any(|d| d.code == "incompatible-types"),
            "{:?}",
            analysis.diagnostics
        );
    }

    #[test]
    fn static_import_field_obscures_type_name_in_expression_position() {
        crate::builtins::builtins();
        let src = r#"
package p;
import static p.Holder.String;
class Holder { static String String = "x"; }
class Use { int f() { return String.length(); } }
"#;
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let analysis = model.analysis.as_ref().unwrap();
        assert!(
            !analysis
                .diagnostics
                .iter()
                .any(|d| d.code == "static-context"),
            "{:?}",
            analysis.diagnostics
        );
        let call = analysis
            .calls
            .iter()
            .find(|call| call.name == "length")
            .unwrap();
        assert!(call.chosen.is_some());
    }

    #[test]
    fn nested_generic_call_propagates_lower_bounds_to_outer_variables() {
        crate::builtins::builtins();
        let src = r#"
import java.util.*;
import java.util.function.Function;
interface Multimap<K, V> {
  Map<K, Collection<V>> asMap();
}
interface ListMultimap<K, V> extends Multimap<K, V> {}
class ArrayListMultimap<K, V> implements ListMultimap<K, V> {
  static <K, V> ArrayListMultimap<K, V> create() { return null; }
  public Map<K, Collection<V>> asMap() { return null; }
}
class Functions {
  static <E> Function<E, E> identity() { return null; }
}
class Multimaps {
  static <K, V1, V2> Multimap<K, V2> transformValues(Multimap<K, V1> m, Function<? super V1, V2> f) { return null; }
  static <K, V1, V2> ListMultimap<K, V2> transformValues(ListMultimap<K, V1> m, Function<? super V1, V2> f) { return null; }
}
class Use {
  Map<String, Collection<Integer>> f() {
    return Multimaps.transformValues(ArrayListMultimap.<String, Integer>create(), Functions.identity()).asMap();
  }
}
"#;
        let (model, _) = SemanticModel::parse_with_error_analyzed(src);
        let model = model.unwrap();
        let analysis = model.analysis.as_ref().unwrap();
        assert!(
            !analysis
                .diagnostics
                .iter()
                .any(|d| d.code == "incompatible-types"),
            "{:?}",
            analysis.diagnostics
        );
    }
}

fn access_rank(visibility: Visibility) -> u8 {
    match visibility {
        Visibility::Public => 3,
        Visibility::Protected => 2,
        Visibility::Package => 1,
        Visibility::Private => 0,
    }
}

fn specificity_type(ty_id: TypeId) -> TypeId {
    match ty::get(ty_id) {
        ty::Ty::Var(var) if !ty::is_inference_var(var) => ty::var_bounds(var)
            .into_iter()
            .find(|&bound| bound != ty_id)
            .unwrap_or_else(ty::root_object),
        _ => ty_id,
    }
}

fn type_is_target_sensitive(ty_id: TypeId) -> bool {
    type_is_target_sensitive_depth(ty_id, 0)
}

fn type_is_target_sensitive_depth(ty_id: TypeId, depth: usize) -> bool {
    if depth > 8 {
        return true;
    }
    match ty::get(ty_id) {
        ty::Ty::Unknown | ty::Ty::Null => true,
        ty::Ty::Var(var) => {
            if ty::is_inference_var(var) {
                return true;
            }
            let bounds = ty::var_bounds(var);
            bounds.is_empty()
                || bounds
                    .iter()
                    .any(|&b| type_is_target_sensitive_depth(b, depth + 1))
        }
        ty::Ty::Class(class_ty) => {
            class_ty.name.as_ref() == "java.lang.Object"
                || class_ty
                    .args
                    .iter()
                    .any(|&a| type_is_target_sensitive_depth(a, depth + 1))
        }
        ty::Ty::Array(element) => type_is_target_sensitive_depth(element, depth + 1),
        ty::Ty::Wildcard { bound, .. } => {
            bound.is_none_or(|bound| type_is_target_sensitive_depth(bound, depth + 1))
        }
        ty::Ty::Intersection(parts) => parts
            .iter()
            .any(|&p| type_is_target_sensitive_depth(p, depth + 1)),
        _ => false,
    }
}

fn expr_needs_cast_target(expr: &Expr) -> bool {
    match expr {
        Expr::Lambda(_) | Expr::MethodRef(_) | Expr::NewClass(_) | Expr::Conditional(_) => true,
        Expr::Switch(_) => false,
        Expr::Paren { expr, .. } => expr_needs_cast_target(expr),
        _ => false,
    }
}

fn can_preinfer(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(_) | Expr::Ident(_) | Expr::This(_) | Expr::Super(_) => true,
        Expr::Paren { expr, .. } => can_preinfer(expr),
        Expr::FieldAccess(access) => can_preinfer(&access.target),
        Expr::ArrayAccess(access) => can_preinfer(&access.array) && can_preinfer(&access.index),
        Expr::Unary(unary) => can_preinfer(&unary.expr),
        Expr::Binary(binary) => can_preinfer(&binary.left) && can_preinfer(&binary.right),
        Expr::ClassLit { .. } => true,
        Expr::Cast(cast) => can_preinfer(&cast.expr),
        Expr::MethodCall(call) => {
            call.receiver.as_deref().is_none_or(can_preinfer) && call.args.iter().all(can_preinfer)
        }
        Expr::NewClass(new_class) => {
            // A diamond constructor depends on the target type, so its type
            // cannot be precomputed without an expected type.
            new_class.body.is_none()
                && !new_class
                    .class_type
                    .segments
                    .iter()
                    .any(|segment| segment.args.as_ref().is_some_and(|a| a.args.is_empty()))
                && new_class.args.iter().all(can_preinfer)
        }
        Expr::ArrayNew(array) => {
            array.dim_exprs.iter().all(|dim| can_preinfer(&dim.expr))
                && array
                    .initializer
                    .as_ref()
                    .is_none_or(|init| init.elements.iter().all(can_preinfer))
        }
        _ => false,
    }
}

fn type_is_var(ty: &Type) -> bool {
    match ty {
        Type::Reference(ReferenceType::ClassOrInterfaceType(class)) => {
            class.path.segments.len() == 1
                && class.path.segments[0].args.is_none()
                && class.path.segments[0].ident.name == "var"
        }
        _ => false,
    }
}

#[derive(Clone)]
struct ResolvedCall {
    member: ResolvedMember,
    method_subst: Subst,
    final_params: Vec<TypeId>,
    result_ty: TypeId,
    arg_types: Vec<TypeId>,
}

struct Flow {
    true_vars: Vec<(String, TypeId, (usize, usize))>,
    false_vars: Vec<(String, TypeId, (usize, usize))>,
}

struct IdentLike {
    name: String,
    span: (usize, usize),
}

impl IdentLike {
    fn new(name: String, span: (usize, usize)) -> Self {
        Self { name, span }
    }
}

fn param_name_ident(param: &FormalParameter) -> Option<&java_lang::Ident> {
    match param {
        FormalParameter::Normal { name, .. } | FormalParameter::VarArgs { name, .. } => {
            name.as_ref()
        }
    }
}

fn stmt_completes_normally(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Return(_) | Stmt::Throw(_) | Stmt::Break(_) | Stmt::Continue(_) => false,
        Stmt::Block(block) => block.stmts.last().is_none_or(stmt_completes_normally),
        Stmt::If(if_stmt) => if_stmt.else_clause.as_ref().is_some_and(|(_, else_stmt)| {
            stmt_completes_normally(&if_stmt.then_stmt) && stmt_completes_normally(else_stmt)
        }),
        _ => true,
    }
}

fn class_color_key(info: Option<&ClassInfo>, class_ty: &TypeId) -> String {
    info.map(|i| i.key.clone())
        .or_else(|| ty::class_name(*class_ty).map(|n| n.to_string()))
        .unwrap_or_default()
}

fn owner_from_key(key: &str) -> String {
    key.to_owned()
}

impl ClassInfo {
    fn package_class_name(&self, key: &str) -> String {
        self.members
            .first()
            .map(|_| key.to_owned())
            .unwrap_or_else(|| key.to_owned())
    }
}

fn member_signature(member: &ResolvedMember, return_ty: TypeId) -> String {
    let params = member.param_types();
    member_signature_with_params(member, &params, return_ty)
}

fn member_signature_stored(member: &ResolvedMember, return_ty: TypeId) -> String {
    let params = member.param_types();
    member_signature_with_params_stored(member, &params, return_ty)
}

fn type_contains_non_inference_var(ty_id: TypeId) -> bool {
    match ty::get(ty_id) {
        ty::Ty::Var(var) => !ty::is_inference_var(var),
        ty::Ty::Class(class_ty) => class_ty
            .args
            .iter()
            .any(|&a| type_contains_non_inference_var(a)),
        ty::Ty::Array(element) => type_contains_non_inference_var(element),
        ty::Ty::Wildcard { bound, .. } => bound.is_some_and(type_contains_non_inference_var),
        _ => false,
    }
}

fn type_has_wildcard_with_non_inference_var(ty_id: TypeId) -> bool {
    match ty::get(ty_id) {
        ty::Ty::Wildcard { bound, .. } => bound.is_some_and(|bound| {
            type_contains_non_inference_var(bound)
                || type_has_wildcard_with_non_inference_var(bound)
        }),
        ty::Ty::Var(var) => {
            ty::var_capture_origin(var).is_some_and(type_has_wildcard_with_non_inference_var)
        }
        ty::Ty::Class(class_ty) => class_ty
            .args
            .iter()
            .any(|&arg| type_has_wildcard_with_non_inference_var(arg)),
        ty::Ty::Array(element) => type_has_wildcard_with_non_inference_var(element),
        _ => false,
    }
}

fn type_contains_wildcard(ty_id: TypeId) -> bool {
    match ty::get(ty_id) {
        ty::Ty::Wildcard { .. } => true,
        ty::Ty::Class(class_ty) => class_ty.args.iter().any(|&a| type_contains_wildcard(a)),
        ty::Ty::Array(element) => type_contains_wildcard(element),
        _ => false,
    }
}

fn type_contains_open_var(ty_id: TypeId) -> bool {
    match ty::get(ty_id) {
        ty::Ty::Var(_) | ty::Ty::Wildcard { .. } => true,
        ty::Ty::Class(class_ty) => class_ty.args.iter().any(|&a| type_contains_open_var(a)),
        ty::Ty::Array(element) => type_contains_open_var(element),
        ty::Ty::Intersection(parts) => parts.iter().any(|&p| type_contains_open_var(p)),
        _ => false,
    }
}

fn type_has_generic_shape(ty_id: TypeId) -> bool {
    match ty::get(ty_id) {
        ty::Ty::Var(_) | ty::Ty::Wildcard { .. } => true,
        ty::Ty::Class(class_ty) => !class_ty.args.is_empty(),
        ty::Ty::Array(element) => type_has_generic_shape(element),
        ty::Ty::Intersection(parts) => parts.iter().any(|&p| type_has_generic_shape(p)),
        _ => false,
    }
}

fn member_signature_with_params(
    member: &ResolvedMember,
    params: &[TypeId],
    return_ty: TypeId,
) -> String {
    member_signature_render(member, params, return_ty, false)
}

fn member_signature_with_params_stored(
    member: &ResolvedMember,
    params: &[TypeId],
    return_ty: TypeId,
) -> String {
    member_signature_render(member, params, return_ty, true)
}

fn member_signature_render(
    member: &ResolvedMember,
    params: &[TypeId],
    return_ty: TypeId,
    stored_names: bool,
) -> String {
    let render = |params: &[TypeId]| {
        if stored_names {
            member.render_params_stored(params)
        } else {
            member.render_params(params)
        }
    };
    if member.member.is_constructor() {
        return format!("{}({})", member.member.name, render(params));
    }
    let mut prefix = String::new();
    if !member.member.type_params.is_empty() {
        let list = member
            .member
            .type_params
            .iter()
            .map(|param| param.name.clone())
            .collect::<Vec<_>>()
            .join(", ");
        prefix = format!("<{list}> ");
    }
    let rendered = render(params);
    format!(
        "{prefix}{} {}({rendered})",
        ty::render_type(return_ty),
        member.member.name
    )
}

fn member_constructor_signature_stored(member: &ResolvedMember, _return_ty: TypeId) -> String {
    let params = member.render_params_stored(&member.param_types());
    format!("{}({params})", member.member.name)
}

enum NestedDecls<'a> {
    Class(&'a [ClassBodyDecl]),
    Interface(&'a [InterfaceMemberDecl]),
    Record(&'a [RecordBodyDecl]),
    Annotation(&'a [java_lang::ast::AnnotationInterfaceMember]),
}
