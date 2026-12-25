#![allow(
    clippy::too_many_arguments,
    clippy::type_complexity,
    clippy::collapsible_if,
    clippy::collapsible_match,
    clippy::if_same_then_else,
    clippy::question_mark,
    clippy::manual_map,
    clippy::single_match,
    clippy::match_like_matches_macro
)]

//! Definite assignment and definite unassignment (JLS chapter 16) on the AST.
//!
//! The analysis tracks two sets for every variable in scope: variables that
//! are definitely assigned (DA) and variables that are definitely unassigned
//! (DU).  A read requires membership in DA, an assignment to a final variable
//! requires membership in DU.  If a construct cannot be represented faithfully
//! the affected variable simply stays silent: no diagnostic is emitted.

use std::collections::{HashMap, HashSet};

use java_lang::Span;
use java_lang::ast::{
    AnnotationInterfaceDecl, AnnotationInterfaceMember, AssignOp, AssignTarget, BinOp, Block,
    ClassBodyDecl, CompactConstructorDecl, CompilationUnit, CompilationUnitKind, ConstructorDecl,
    EnumDecl, ExplicitConstructorCall, Expr, FieldDecl, ForInit, FormalParameter, IfStmt,
    InstanceofPattern, InterfaceDecl, InterfaceMemberDecl, LambdaBody, LambdaParams,
    LocalVarDeclStmt, MethodDecl, Pattern, RecordBodyDecl, RecordDecl, Stmt, SwitchArm, SwitchCase,
    SwitchStmt, TryResource, TryStmt, TypeDecl, UnaryOp,
};

use crate::model::{FlowIssue, SemanticModel};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct VarId(usize);

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct VarKey {
    start: usize,
    end: usize,
    tag: u8,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum VarKind {
    Local,
    Param,
    Field,
    Pattern,
}

#[derive(Clone, Debug)]
struct VarInfo {
    name: String,
    member: usize,
    kind: VarKind,
    is_final: bool,
    /// True for a final variable that has no initializer and must be assigned
    /// by an explicit assignment (blank final local/field).
    blank_final: bool,
    field_owner: Option<usize>,
    decl: Span,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct FlowState {
    da: HashSet<VarId>,
    du: HashSet<VarId>,
}

impl FlowState {
    fn intersect_with(&mut self, other: &FlowState) {
        self.da.retain(|id| other.da.contains(id));
        self.du.retain(|id| other.du.contains(id));
    }

    fn intersect_all(states: Vec<FlowState>) -> Option<FlowState> {
        let mut iter = states.into_iter();
        let mut first = iter.next()?;
        for state in iter {
            first.intersect_with(&state);
        }
        Some(first)
    }

    fn assign(&mut self, id: VarId) {
        self.da.insert(id);
        self.du.remove(&id);
    }

    fn unassign(&mut self, id: VarId) {
        self.da.remove(&id);
        self.du.insert(id);
    }
}

#[derive(Clone, Debug)]
struct FieldInfo {
    name: String,
    var: Option<VarId>,
    is_final: bool,
    is_static: bool,
    has_initializer: bool,
    owner: usize,
}

#[derive(Clone, Debug)]
struct ClassCtx {
    fields: HashMap<String, FieldInfo>,
    close_span: Span,
}

#[derive(Clone, Debug)]
struct JumpTarget {
    labels: Vec<String>,
    is_loop: bool,
    accepts_unlabeled_break: bool,
    break_states: Vec<FlowState>,
    continue_states: Vec<FlowState>,
}

#[derive(Clone, Copy, Debug)]
struct InitCtx {
    class_id: usize,
    is_static: bool,
}

#[derive(Clone, Debug)]
struct ReturnTarget {
    constructor_blank: Option<Vec<VarId>>,
}

#[derive(Clone, Debug)]
struct PendingReturn {
    state: FlowState,
    span: Span,
    blanks: Vec<VarId>,
}

#[derive(Clone, Copy, Debug)]
enum ConstVal {
    Bool(bool),
    Int(i64),
    Str(bool), // only equality/knownness matters
}

struct Analyzer<'a> {
    text: &'a str,
    vars: Vec<VarInfo>,
    vars_by_key: HashMap<VarKey, VarId>,
    issues: Vec<FlowIssue>,
    reported: HashSet<(usize, usize, &'static str)>,
    scopes: Vec<HashMap<String, VarId>>,
    pattern_vars: Vec<(String, VarId, usize)>,
    classes: Vec<ClassCtx>,
    capture_states: Vec<(usize, FlowState)>,
    current_member: usize,
    next_member: usize,
    next_class: usize,
    init_ctx: Option<InitCtx>,
    return_targets: Vec<ReturnTarget>,
    finally_frames: Vec<Vec<PendingReturn>>,
    jump_targets: Vec<JumpTarget>,
    yield_targets: Vec<Vec<FlowState>>,
    loop_depth: usize,
    silent_from: Option<usize>,
    consts: HashMap<VarId, ConstVal>,
    type_final_fields: HashMap<String, HashSet<String>>,
    emit: bool,
}

pub fn analyze(unit: &CompilationUnit, model: &SemanticModel, text: &str) -> Vec<FlowIssue> {
    let _ = model;
    let mut type_final_fields = HashMap::new();
    match &unit.kind {
        CompilationUnitKind::Ordinary { type_decls, .. } => {
            for decl in type_decls {
                collect_type_final_fields(decl, &mut type_final_fields);
            }
        }
        CompilationUnitKind::Compact(compact) => {
            let mut fields = HashSet::new();
            collect_class_final_fields(&compact.members, false, &mut fields);
            type_final_fields.insert("<compact>".to_owned(), fields);
        }
        CompilationUnitKind::Modular(_) => {}
    }
    let mut analyzer = Analyzer {
        text,
        vars: Vec::new(),
        vars_by_key: HashMap::new(),
        issues: Vec::new(),
        reported: HashSet::new(),
        scopes: Vec::new(),
        pattern_vars: Vec::new(),
        classes: Vec::new(),
        capture_states: Vec::new(),
        current_member: 0,
        next_member: 1,
        next_class: 1,
        init_ctx: None,
        return_targets: Vec::new(),
        finally_frames: Vec::new(),
        jump_targets: Vec::new(),
        yield_targets: Vec::new(),
        loop_depth: 0,
        silent_from: None,
        consts: HashMap::new(),
        type_final_fields,
        emit: true,
    };
    match &unit.kind {
        CompilationUnitKind::Ordinary { type_decls, .. } => {
            for decl in type_decls {
                analyzer.analyze_type_decl(decl, None);
            }
        }
        CompilationUnitKind::Compact(compact) => {
            analyzer.analyze_class_members(
                &compact.members,
                "<compact>",
                false,
                false,
                Vec::new(),
                compact.span(),
            );
        }
        CompilationUnitKind::Modular(_) => {}
    }
    analyzer.issues
}

impl Analyzer<'_> {
    fn new_member(&mut self) -> usize {
        let id = self.next_member;
        self.next_member += 1;
        id
    }

    fn emit_issue(
        &mut self,
        start: usize,
        end: usize,
        name: &str,
        code: &'static str,
        message: String,
    ) {
        if !self.emit {
            return;
        }
        if !self.reported.insert((start, end, code)) {
            return;
        }
        self.issues.push(FlowIssue {
            start,
            end: end.max(start),
            name: name.to_owned(),
            code,
            message,
        });
    }

    fn emit_not_initialized(&mut self, span: Span, name: &str) {
        let message = if name.is_empty() {
            "variable might not have been initialized".to_owned()
        } else {
            format!("variable '{name}' might not have been initialized")
        };
        self.emit_issue(span.start(), span.end(), name, "not-initialized", message);
    }

    fn emit_not_initialized_field(&mut self, span: Span, name: &str) {
        self.emit_issue(
            span.start(),
            span.end(),
            name,
            "not-initialized",
            format!("variable {name} might not have been initialized"),
        );
    }

    fn emit_final_assignment(
        &mut self,
        span: Span,
        name: &str,
        blank: bool,
        assigned_before: bool,
    ) {
        let message = if !blank {
            format!("cannot assign a value to final variable {name}")
        } else if self.loop_depth > 0 && !assigned_before && self.silent_from.is_none() {
            format!("variable {name} might be assigned in loop")
        } else if assigned_before {
            format!("variable {name} might already have been assigned")
        } else {
            format!("variable {name} might already have been assigned")
        };
        self.emit_issue(span.start(), span.end(), name, "assign-final", message);
    }

    fn alloc_var(
        &mut self,
        name: &str,
        key: VarKey,
        member: usize,
        kind: VarKind,
        is_final: bool,
        blank_final: bool,
        field_owner: Option<usize>,
        _static_field: bool,
        decl: Span,
    ) -> VarId {
        if let Some(&id) = self.vars_by_key.get(&key) {
            return id;
        }
        let id = VarId(self.vars.len());
        self.vars.push(VarInfo {
            name: name.to_owned(),
            member,
            kind,
            is_final,
            blank_final,
            field_owner,
            decl,
        });
        self.vars_by_key.insert(key, id);
        id
    }

    fn alloc_local(
        &mut self,
        name: &str,
        span: Span,
        is_final: bool,
        blank_final: bool,
        kind: VarKind,
    ) -> VarId {
        let key = VarKey {
            start: span.start(),
            end: span.end(),
            tag: 0,
        };
        let member = self.current_member;
        self.alloc_var(
            name,
            key,
            member,
            kind,
            is_final,
            blank_final,
            None,
            false,
            span,
        )
    }

    fn alloc_synth_local(
        &mut self,
        name: &str,
        member: usize,
        is_final: bool,
        blank_final: bool,
    ) -> VarId {
        let id = VarId(self.vars.len());
        // Synthetic key that cannot collide with source spans.
        let key = VarKey {
            start: usize::MAX - self.vars.len(),
            end: usize::MAX,
            tag: 2,
        };
        self.vars.push(VarInfo {
            name: name.to_owned(),
            member,
            kind: VarKind::Param,
            is_final,
            blank_final,
            field_owner: None,
            decl: Span::new(0, 0),
        });
        self.vars_by_key.insert(key, id);
        id
    }

    fn push_scope(&mut self) {
        self.scopes.push(HashMap::new());
    }

    fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    fn declare_in_scope(&mut self, name: &str, id: VarId) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name.to_owned(), id);
        }
    }

    fn resolve_local_any(&self, name: &str, offset: usize) -> Option<VarId> {
        for scope in self.scopes.iter().rev() {
            if let Some(&id) = scope.get(name) {
                return Some(id);
            }
        }
        for (pname, id, decl_start) in self.pattern_vars.iter().rev() {
            if pname == name && *decl_start <= offset {
                return Some(*id);
            }
        }
        None
    }

    fn resolve_local_where(&self, name: &str, offset: usize, current: bool) -> Option<VarId> {
        for scope in self.scopes.iter().rev() {
            if let Some(&id) = scope.get(name)
                && (self.vars[id.0].member == self.current_member) == current
            {
                return Some(id);
            }
        }
        for (pname, id, decl_start) in self.pattern_vars.iter().rev() {
            if pname == name
                && *decl_start <= offset
                && (self.vars[id.0].member == self.current_member) == current
            {
                return Some(*id);
            }
        }
        None
    }

    fn resolve_field(&self, name: &str) -> Option<FieldInfo> {
        for ctx in self.classes.iter().rev() {
            if let Some(field) = ctx.fields.get(name) {
                return Some(field.clone());
            }
        }
        None
    }

    fn resolve_field_current(&self, name: &str) -> Option<FieldInfo> {
        self.classes
            .last()
            .and_then(|ctx| ctx.fields.get(name).cloned())
    }

    fn resolve_field_outer(&self, name: &str) -> Option<FieldInfo> {
        if self.classes.len() < 2 {
            return None;
        }
        for ctx in self.classes[..self.classes.len() - 1].iter().rev() {
            if let Some(field) = ctx.fields.get(name) {
                return Some(field.clone());
            }
        }
        None
    }

    fn resolve_field_in_current(&self, name: &str) -> Option<FieldInfo> {
        self.classes
            .last()
            .and_then(|ctx| ctx.fields.get(name).cloned())
    }

    fn local_da(&self, id: VarId, state: &FlowState) -> bool {
        let info = &self.vars[id.0];
        if info.kind == VarKind::Pattern {
            return true;
        }
        if info.member == self.current_member {
            state.da.contains(&id)
        } else {
            for (member, captured) in self.capture_states.iter().rev() {
                if *member == info.member {
                    return captured.da.contains(&id);
                }
            }
            true
        }
    }

    fn local_du(&self, id: VarId, state: &FlowState) -> bool {
        let info = &self.vars[id.0];
        if info.kind == VarKind::Pattern {
            return true;
        }
        if info.member == self.current_member {
            state.du.contains(&id)
        } else {
            for (member, captured) in self.capture_states.iter().rev() {
                if *member == info.member {
                    return captured.du.contains(&id);
                }
            }
            true
        }
    }

    fn field_tracked(&self, field: &FieldInfo) -> bool {
        let Some(ctx) = self.init_ctx else {
            return false;
        };
        ctx.class_id == field.owner && ctx.is_static == field.is_static
    }

    fn check_read_field(&mut self, field: &FieldInfo, span: Span, state: &FlowState) {
        if !field.is_final || field.has_initializer {
            return;
        }
        if !self.field_tracked(field) {
            return;
        }
        let Some(var) = field.var else {
            return;
        };
        if !state.da.contains(&var) {
            self.emit_not_initialized_field(span, &field.name);
        }
    }

    fn check_ident_read(&mut self, ident: &java_lang::Ident, state: &FlowState) {
        let offset = ident.span().start();
        if let Some(id) = self.resolve_local_where(&ident.name, offset, true) {
            if self.vars[id.0].kind != VarKind::Pattern && !self.local_da(id, state) {
                self.emit_not_initialized(ident.span(), &ident.name);
            }
            return;
        }
        if let Some(field) = self.resolve_field_current(&ident.name) {
            let span = ident.span();
            self.check_read_field(&field, span, state);
            return;
        }
        if let Some(id) = self.resolve_local_where(&ident.name, offset, false) {
            if self.vars[id.0].kind != VarKind::Pattern && !self.local_da(id, state) {
                self.emit_not_initialized(ident.span(), &ident.name);
            }
            return;
        }
        if let Some(field) = self.resolve_field_outer(&ident.name) {
            let span = ident.span();
            self.check_read_field(&field, span, state);
        }
    }

    fn assign_local(&mut self, id: VarId, span: Span, state: &mut FlowState) {
        let info = self.vars[id.0].clone();
        if info.kind == VarKind::Pattern {
            return;
        }
        if info.is_final {
            let du = self.local_du(id, state);
            let da = self.local_da(id, state);
            if !du {
                self.emit_final_assignment(span, &info.name, info.blank_final, da);
                return;
            }
            if info.member == self.current_member {
                state.assign(id);
            }
            return;
        }
        if info.member == self.current_member {
            state.assign(id);
        }
    }

    fn assign_field(&mut self, field: &FieldInfo, span: Span, state: &mut FlowState) {
        if !field.is_final {
            return;
        }
        let allowed = self.init_ctx.is_some_and(|ctx| {
            ctx.class_id == field.owner
                && ctx.is_static == field.is_static
                && !field.has_initializer
        });
        if !allowed {
            self.emit_final_assignment(span, &field.name, false, true);
            return;
        }
        let Some(var) = field.var else {
            return;
        };
        if !state.du.contains(&var) {
            let da = state.da.contains(&var);
            self.emit_final_assignment(span, &field.name, true, da);
            return;
        }
        state.assign(var);
    }

    fn bool_const(&self, expr: &Expr) -> Option<bool> {
        match self.const_value(expr)? {
            ConstVal::Bool(value) => Some(value),
            _ => None,
        }
    }

    fn const_value(&self, expr: &Expr) -> Option<ConstVal> {
        match expr {
            Expr::Literal(lit) => match lit {
                java_lang::ast::Lit::Bool(b) => Some(ConstVal::Bool(b.value)),
                java_lang::ast::Lit::Int(i) => i.value.parse::<i64>().ok().map(ConstVal::Int),
                java_lang::ast::Lit::Char(c) => {
                    c.value.chars().next().map(|ch| ConstVal::Int(ch as i64))
                }
                java_lang::ast::Lit::Str(s) => Some(ConstVal::Str(!s.value.is_empty())),
                _ => None,
            },
            Expr::Paren { expr, .. } => self.const_value(expr),
            Expr::Ident(ident) => {
                let offset = ident.span().start();
                let id = if let Some(id) = self.resolve_local_where(&ident.name, offset, true) {
                    id
                } else if let Some(field) = self.resolve_field_current(&ident.name) {
                    field.var?
                } else if let Some(id) = self.resolve_local_where(&ident.name, offset, false) {
                    id
                } else {
                    self.resolve_field_outer(&ident.name)?.var?
                };
                self.consts.get(&id).copied()
            }
            Expr::Unary(unary) => {
                let value = self.const_value(&unary.expr)?;
                match (unary.op.clone(), value) {
                    (UnaryOp::Not, ConstVal::Bool(b)) => Some(ConstVal::Bool(!b)),
                    (UnaryOp::Neg, ConstVal::Int(v)) => Some(ConstVal::Int(v.wrapping_neg())),
                    (UnaryOp::BitNot, ConstVal::Int(v)) => Some(ConstVal::Int(!v)),
                    _ => None,
                }
            }
            Expr::Binary(binary) => {
                let left = self.const_value(&binary.left)?;
                let right = self.const_value(&binary.right)?;
                match (binary.op.op.clone(), left, right) {
                    (BinOp::LAnd, ConstVal::Bool(a), ConstVal::Bool(b)) => {
                        Some(ConstVal::Bool(a && b))
                    }
                    (BinOp::LOr, ConstVal::Bool(a), ConstVal::Bool(b)) => {
                        Some(ConstVal::Bool(a || b))
                    }
                    (op, ConstVal::Int(a), ConstVal::Int(b)) => {
                        let value = match op {
                            BinOp::Add => a.wrapping_add(b),
                            BinOp::Sub => a.wrapping_sub(b),
                            BinOp::Mul => a.wrapping_mul(b),
                            BinOp::Div if b != 0 => a / b,
                            BinOp::Rem if b != 0 => a % b,
                            BinOp::LShift => a.wrapping_shl(b as u32),
                            BinOp::RShift => a.wrapping_shr(b as u32),
                            BinOp::URShift => ((a as u64).wrapping_shr(b as u32)) as i64,
                            BinOp::And => a & b,
                            BinOp::Or => a | b,
                            BinOp::Xor => a ^ b,
                            BinOp::Eq => return Some(ConstVal::Bool(a == b)),
                            BinOp::Ne => return Some(ConstVal::Bool(a != b)),
                            BinOp::Lt => return Some(ConstVal::Bool(a < b)),
                            BinOp::Le => return Some(ConstVal::Bool(a <= b)),
                            BinOp::Gt => return Some(ConstVal::Bool(a > b)),
                            BinOp::Ge => return Some(ConstVal::Bool(a >= b)),
                            _ => return None,
                        };
                        Some(ConstVal::Int(value))
                    }
                    (BinOp::Eq, ConstVal::Bool(a), ConstVal::Bool(b)) => {
                        Some(ConstVal::Bool(a == b))
                    }
                    (BinOp::Ne, ConstVal::Bool(a), ConstVal::Bool(b)) => {
                        Some(ConstVal::Bool(a != b))
                    }
                    (BinOp::Eq, ConstVal::Str(a), ConstVal::Str(b)) => Some(ConstVal::Bool(a == b)),
                    (BinOp::Ne, ConstVal::Str(a), ConstVal::Str(b)) => Some(ConstVal::Bool(a != b)),
                    _ => None,
                }
            }
            Expr::Conditional(cond) => {
                let c = self.bool_const(&cond.cond)?;
                if c {
                    self.const_value(&cond.then_expr)
                } else {
                    self.const_value(&cond.else_expr)
                }
            }
            Expr::Cast(cast) => match (cast.target_type.clone(), self.const_value(&cast.expr)?) {
                (java_lang::ast::Type::Primitive(p), value) => match p.kind {
                    java_lang::ast::PrimitiveTypeKind::Boolean => match value {
                        ConstVal::Bool(b) => Some(ConstVal::Bool(b)),
                        _ => None,
                    },
                    _ => match value {
                        ConstVal::Int(v) => Some(ConstVal::Int(v)),
                        _ => None,
                    },
                },
                _ => None,
            },
            _ => None,
        }
    }

    fn text_at(&self, span: Span) -> &str {
        let start = span.start().min(self.text.len());
        let end = span.end().min(self.text.len()).max(start);
        &self.text[start..end]
    }

    fn is_arrow(&self, colon_span: Span) -> bool {
        self.text_at(colon_span).trim_start().starts_with('-')
    }

    fn block_is_static(&self, block: &Block) -> bool {
        let start = block.brace_span.0.start().min(self.text.len());
        self.text[..start].trim_end().ends_with("static")
    }

    // ------------------------------------------------------------------
    // Type declarations and members

    fn analyze_type_decl(&mut self, decl: &TypeDecl, capture: Option<FlowState>) {
        match decl {
            TypeDecl::Class(class) => {
                self.analyze_class(
                    &class.name.name,
                    &class.body.declarations,
                    false,
                    class.body.brace_span.1,
                    capture,
                );
            }
            TypeDecl::Interface(interface) => {
                self.analyze_interface(interface, capture);
            }
            TypeDecl::Enum(enum_decl) => {
                self.analyze_enum(enum_decl, capture);
            }
            TypeDecl::Record(record) => {
                self.analyze_record(record, capture);
            }
            TypeDecl::AnnotationType(annotation) => {
                self.analyze_annotation(annotation, capture);
            }
            TypeDecl::Empty(_) => {}
        }
    }

    fn collect_fields(
        &mut self,
        decls: &[ClassBodyDecl],
        class_id: usize,
        force_final_static: bool,
        record_components_nonblank: bool,
        component_vars: &HashMap<String, VarId>,
    ) -> (HashMap<String, FieldInfo>, Vec<(String, VarId)>, Vec<VarId>) {
        let mut fields = HashMap::new();
        let mut components = Vec::new();
        let mut blank_finals = Vec::new();
        let _ = record_components_nonblank;
        for (name, var) in component_vars {
            let is_blank = self.vars.get(var.0).is_some_and(|v| v.blank_final);
            fields.insert(
                name.clone(),
                FieldInfo {
                    name: name.clone(),
                    var: Some(*var),
                    is_final: true,
                    is_static: false,
                    has_initializer: !is_blank,
                    owner: class_id,
                },
            );
            components.push((name.clone(), *var));
            if is_blank {
                blank_finals.push(*var);
            }
        }
        for member in decls {
            let ClassBodyDecl::Field(field) = member else {
                continue;
            };
            let is_final = force_final_static
                || field
                    .modifiers
                    .iter()
                    .any(|m| matches!(m, java_lang::ast::Modifier::Final(_)));
            let is_static = force_final_static
                || field
                    .modifiers
                    .iter()
                    .any(|m| matches!(m, java_lang::ast::Modifier::Static(_)));
            for declarator in &field.declarators {
                let Some(name) = &declarator.name else {
                    continue;
                };
                let has_initializer = declarator.initializer.is_some();
                let blank = is_final && !has_initializer;
                let var = if is_final {
                    let key = VarKey {
                        start: name.span.start(),
                        end: name.span.end(),
                        tag: 1,
                    };
                    let member = self.new_member();
                    let id = self.alloc_var(
                        &name.name,
                        key,
                        member,
                        VarKind::Field,
                        true,
                        blank,
                        Some(class_id),
                        is_static,
                        name.span(),
                    );
                    if blank {
                        blank_finals.push(id);
                    }
                    Some(id)
                } else {
                    None
                };
                fields.insert(
                    name.name.clone(),
                    FieldInfo {
                        name: name.name.clone(),
                        var,
                        is_final,
                        is_static,
                        has_initializer,
                        owner: class_id,
                    },
                );
            }
        }
        (fields, components, blank_finals)
    }

    fn base_field_state(
        &self,
        fields: &HashMap<String, FieldInfo>,
        is_static: bool,
        include_instances: bool,
    ) -> FlowState {
        let mut state = FlowState::default();
        for field in fields.values() {
            if !field.is_final {
                continue;
            }
            if field.is_static != is_static && !include_instances {
                continue;
            }
            if let Some(var) = field.var {
                if field.has_initializer || !field_blank(&self.vars, var) {
                    state.da.insert(var);
                } else {
                    state.du.insert(var);
                }
            }
        }
        state
    }

    fn analyze_class(
        &mut self,
        name: &str,
        decls: &[ClassBodyDecl],
        is_interface: bool,
        close_span: Span,
        capture: Option<FlowState>,
    ) {
        self.analyze_class_with_components(
            name,
            decls,
            is_interface,
            close_span,
            capture,
            HashMap::new(),
            &[],
        );
    }

    fn analyze_class_with_components(
        &mut self,
        name: &str,
        decls: &[ClassBodyDecl],
        is_interface: bool,
        close_span: Span,
        capture: Option<FlowState>,
        component_vars: HashMap<String, VarId>,
        _component_names: &[String],
    ) {
        let pushed_capture = if let Some(state) = capture {
            self.capture_states.push((self.current_member, state));
            true
        } else {
            false
        };
        let provisional_id = self.next_class;
        self.next_class += 1;
        let record_components_nonblank = false;
        let (fields, components, blank_finals) = self.collect_fields(
            decls,
            provisional_id,
            is_interface,
            record_components_nonblank,
            &component_vars,
        );
        let mut fields_mut = fields.clone();
        for field in fields_mut.values_mut() {
            field.owner = provisional_id;
        }
        for field in fields_mut.values() {
            let _ = field;
        }
        let _class_id = self.push_class_with_id(
            provisional_id,
            name,
            is_interface,
            close_span,
            fields_mut.clone(),
            components.clone(),
        );
        // Update freshly allocated field variables with the real class id.
        for field in fields_mut.values() {
            if let Some(var) = field.var {
                self.vars[var.0].field_owner = Some(provisional_id);
            }
        }
        let class_fields = fields_mut.clone();
        let instance_blank: Vec<VarId> = blank_finals
            .iter()
            .copied()
            .filter(|&var| {
                class_fields
                    .values()
                    .find(|f| f.var == Some(var))
                    .is_some_and(|f| !f.is_static)
            })
            .collect();
        let static_blank: Vec<VarId> = blank_finals
            .iter()
            .copied()
            .filter(|&var| {
                class_fields
                    .values()
                    .find(|f| f.var == Some(var))
                    .is_some_and(|f| f.is_static)
            })
            .collect();

        // Debug helper: keep class fields accessible from methods.
        let _ = static_blank;

        // Analyze nested types and methods in this class context.
        let has_any_constructor = decls
            .iter()
            .any(|d| matches!(d, ClassBodyDecl::Constructor(_)));
        let mut implicit_ctor = !has_any_constructor;

        // Static initialization flow.
        self.analyze_static_prologue(decls, provisional_id, &class_fields, &static_blank);

        // Instance prologue (field initializers and instance initializer blocks).
        let prologue_start = self.base_field_state(&class_fields, false, false);
        let prologue_end =
            self.analyze_instance_prologue(decls, provisional_id, prologue_start.clone());

        let saved_init = self.init_ctx;
        let mut any_non_this_ctor = false;
        for member in decls {
            match member {
                ClassBodyDecl::Constructor(constructor) => {
                    let starts_with_this = matches!(
                        constructor.body.explicit_constructor_call,
                        Some(ExplicitConstructorCall::This { .. })
                    );
                    if !starts_with_this {
                        any_non_this_ctor = true;
                    }
                    self.analyze_constructor(
                        constructor,
                        provisional_id,
                        &class_fields,
                        &prologue_start,
                        prologue_end.as_ref(),
                        &instance_blank,
                        starts_with_this,
                    );
                }
                ClassBodyDecl::Method(method) => {
                    self.analyze_method(method);
                }
                ClassBodyDecl::Class(inner) => {
                    self.analyze_class(
                        &inner.name.name,
                        &inner.body.declarations,
                        false,
                        inner.body.brace_span.1,
                        None,
                    );
                }
                ClassBodyDecl::Interface(inner) => {
                    self.analyze_interface(inner, None);
                }
                ClassBodyDecl::Enum(inner) => {
                    self.analyze_enum(inner, None);
                }
                ClassBodyDecl::Record(inner) => {
                    self.analyze_record(inner, None);
                }
                ClassBodyDecl::AnnotationType(inner) => {
                    self.analyze_annotation(inner, None);
                }
                _ => {}
            }
        }
        if implicit_ctor && has_any_constructor {
            implicit_ctor = false;
        }
        if implicit_ctor {
            // Implicit default constructor: prologue then check blank finals.
            if let Some(state) = &prologue_end {
                self.report_missing_blanks(&instance_blank, state, close_span);
            } else {
                self.report_missing_blanks(&instance_blank, &prologue_start, close_span);
            }
        } else if !any_non_this_ctor && !instance_blank.is_empty() {
            // All constructors delegate with this(...); handled by chain analysis.
        }
        let _ = is_interface;
        self.init_ctx = saved_init;
        self.classes.pop();
        if pushed_capture {
            self.capture_states.pop();
        }
    }

    fn push_class_with_id(
        &mut self,
        id: usize,
        _name: &str,
        is_interface: bool,
        close_span: Span,
        fields: HashMap<String, FieldInfo>,
        record_components: Vec<(String, VarId)>,
    ) -> usize {
        let _ = (is_interface, record_components);
        self.classes.push(ClassCtx { fields, close_span });
        id
    }

    fn report_missing_blanks(&mut self, blanks: &[VarId], state: &FlowState, span: Span) {
        // Report one diagnostic per missing variable; javac also reports at
        // the closing brace of the constructor/initializer.
        let mut missing = Vec::new();
        for &var in blanks {
            if !state.da.contains(&var) {
                let info = self.vars[var.0].clone();
                missing.push((info.decl, info.name));
            }
        }
        for (decl, name) in missing {
            let _ = decl;
            self.emit_not_initialized_field(span, &name);
        }
    }

    fn analyze_static_prologue(
        &mut self,
        decls: &[ClassBodyDecl],
        class_id: usize,
        fields: &HashMap<String, FieldInfo>,
        static_blank: &[VarId],
    ) {
        let mut state = self.base_field_state(fields, true, false);
        let saved_init = self.init_ctx;
        let saved_member = self.current_member;
        let saved_emit = self.emit;
        self.init_ctx = Some(InitCtx {
            class_id,
            is_static: true,
        });
        self.current_member = self.new_member();
        let close_span = self
            .classes
            .last()
            .map(|c| c.close_span)
            .unwrap_or(Span::new(0, 0));
        let mut member_items: Vec<(&ClassBodyDecl, &FieldDecl)> = Vec::new();
        for item in decls {
            if let ClassBodyDecl::Field(field) = item {
                if field
                    .modifiers
                    .iter()
                    .any(|m| matches!(m, java_lang::ast::Modifier::Static(_)))
                {
                    member_items.push((item, field));
                }
            }
        }
        for item in decls {
            match item {
                ClassBodyDecl::Field(field) => {
                    let is_static = field
                        .modifiers
                        .iter()
                        .any(|m| matches!(m, java_lang::ast::Modifier::Static(_)));
                    if !is_static {
                        continue;
                    }
                    for declarator in &field.declarators {
                        if let Some(init) = &declarator.initializer {
                            let _ = self.eval_expr(init, &mut state);
                        }
                        if let Some(name) = &declarator.name {
                            let constant = field
                                .modifiers
                                .iter()
                                .any(|m| matches!(m, java_lang::ast::Modifier::Final(_)))
                                && declarator.initializer.is_some();
                            if constant {
                                // Export boolean/integer constant values for conditions.
                                if let Some(init) = &declarator.initializer
                                    && let Some(value) = self.const_value(init)
                                {
                                    if let Some(field) = fields.get(&name.name)
                                        && let Some(var) = field.var
                                    {
                                        self.consts.insert(var, value);
                                    }
                                }
                            }
                        }
                    }
                }
                ClassBodyDecl::StaticInit(init) => {
                    self.push_scope();
                    let out = self.eval_block(&init.block, state.clone());
                    self.pop_scope();
                    if let Some(out) = out {
                        state = out;
                    }
                }
                ClassBodyDecl::InstanceInit(init) if self.block_is_static(&init.block) => {
                    self.push_scope();
                    let out = self.eval_block(&init.block, state.clone());
                    self.pop_scope();
                    if let Some(out) = out {
                        state = out;
                    }
                }
                _ => {}
            }
        }
        let _ = member_items;
        self.emit = saved_emit;
        self.report_missing_blanks(static_blank, &state, close_span);
        self.init_ctx = saved_init;
        self.current_member = saved_member;
    }

    fn analyze_instance_prologue(
        &mut self,
        decls: &[ClassBodyDecl],
        class_id: usize,
        mut state: FlowState,
    ) -> Option<FlowState> {
        let saved_init = self.init_ctx;
        let saved_member = self.current_member;
        self.init_ctx = Some(InitCtx {
            class_id,
            is_static: false,
        });
        self.current_member = self.new_member();
        for item in decls {
            match item {
                ClassBodyDecl::Field(field) => {
                    let is_static = field
                        .modifiers
                        .iter()
                        .any(|m| matches!(m, java_lang::ast::Modifier::Static(_)));
                    if is_static {
                        continue;
                    }
                    for declarator in &field.declarators {
                        if let Some(init) = &declarator.initializer {
                            let next = self.eval_expr(init, &mut state);
                            match next {
                                Some(n) => state = n,
                                None => return None,
                            }
                        }
                        if let Some(name) = &declarator.name
                            && field
                                .modifiers
                                .iter()
                                .any(|m| matches!(m, java_lang::ast::Modifier::Final(_)))
                            && declarator.initializer.is_some()
                            && let Some(init) = &declarator.initializer
                            && let Some(value) = self.const_value(init)
                            && let Some(field) = self.resolve_field_in_current(&name.name)
                            && let Some(var) = field.var
                        {
                            self.consts.insert(var, value);
                        }
                    }
                }
                ClassBodyDecl::InstanceInit(init) => {
                    if self.block_is_static(&init.block) {
                        continue;
                    }
                    self.push_scope();
                    let out = self.eval_block(&init.block, state.clone());
                    self.pop_scope();
                    match out {
                        Some(n) => state = n,
                        None => return None,
                    }
                }
                _ => {}
            }
        }
        self.init_ctx = saved_init;
        self.current_member = saved_member;
        Some(state)
    }

    fn analyze_constructor(
        &mut self,
        constructor: &ConstructorDecl,
        class_id: usize,
        fields: &HashMap<String, FieldInfo>,
        prologue_start: &FlowState,
        prologue_end: Option<&FlowState>,
        blank_finals: &[VarId],
        starts_with_this: bool,
    ) {
        let saved_init = self.init_ctx;
        let saved_member = self.current_member;
        let saved_patterns = self.pattern_vars.len();
        let saved_returns = std::mem::take(&mut self.return_targets);
        let saved_finally = std::mem::take(&mut self.finally_frames);
        let saved_jumps = std::mem::take(&mut self.jump_targets);
        let saved_yields = std::mem::take(&mut self.yield_targets);
        let saved_loop_depth = self.loop_depth;
        self.loop_depth = 0;
        self.init_ctx = Some(InitCtx {
            class_id,
            is_static: false,
        });
        self.current_member = self.new_member();
        self.push_scope();
        let mut param_ids = Vec::new();
        for param in &constructor.params {
            if let Some((ident, is_final)) = formal_param(param) {
                let id =
                    self.alloc_local(&ident.name, ident.span(), is_final, false, VarKind::Param);
                self.declare_in_scope(&ident.name, id);
                param_ids.push(id);
            }
        }
        let mut state = prologue_start.clone();
        for &id in &param_ids {
            state.da.insert(id);
        }
        let restore_params = |state: &mut FlowState| {
            for &id in &param_ids {
                state.da.insert(id);
                state.du.remove(&id);
            }
        };
        if let Some(call) = &constructor.body.explicit_constructor_call {
            match call {
                ExplicitConstructorCall::This { args, .. } => {
                    for arg in args {
                        let next = self.eval_expr(arg, &mut state);
                        match next {
                            Some(n) => state = n,
                            None => break,
                        }
                    }
                    for &var in blank_finals {
                        state.assign(var);
                    }
                    restore_params(&mut state);
                }
                ExplicitConstructorCall::Super { args, .. } => {
                    for arg in args {
                        match self.eval_expr(arg, &mut state) {
                            Some(n) => state = n,
                            None => break,
                        }
                    }
                    if let Some(end) = prologue_end {
                        state = end.clone();
                    }
                    restore_params(&mut state);
                }
                ExplicitConstructorCall::SuperFromExpr { target, args, .. } => {
                    if let Some(n) = self.eval_expr(target, &mut state) {
                        state = n;
                    }
                    for arg in args {
                        match self.eval_expr(arg, &mut state) {
                            Some(n) => state = n,
                            None => break,
                        }
                    }
                    if let Some(end) = prologue_end {
                        state = end.clone();
                    }
                    restore_params(&mut state);
                }
            }
        } else if let Some(end) = prologue_end {
            state = end.clone();
            restore_params(&mut state);
        } else if !starts_with_this {
            // Prologue did not complete normally; be conservative.
            state = prologue_start.clone();
            restore_params(&mut state);
        }
        self.return_targets.push(ReturnTarget {
            constructor_blank: Some(blank_finals.to_vec()),
        });
        let end_state = self.eval_stmts(&constructor.body.stmts, state);
        if let Some(end) = &end_state {
            self.report_missing_blanks(blank_finals, end, constructor.body.brace_span.1);
        }
        self.return_targets = saved_returns;
        self.finally_frames = saved_finally;
        self.jump_targets = saved_jumps;
        self.yield_targets = saved_yields;
        self.init_ctx = saved_init;
        self.current_member = saved_member;
        self.pattern_vars.truncate(saved_patterns);
        self.loop_depth = saved_loop_depth;
        self.pop_scope();
        let _ = fields;
    }

    fn analyze_method(&mut self, method: &MethodDecl) {
        let Some(body) = &method.body else {
            return;
        };
        let saved_init = self.init_ctx;
        let saved_member = self.current_member;
        let saved_patterns = self.pattern_vars.len();
        let saved_returns = std::mem::take(&mut self.return_targets);
        let saved_finally = std::mem::take(&mut self.finally_frames);
        let saved_jumps = std::mem::take(&mut self.jump_targets);
        let saved_yields = std::mem::take(&mut self.yield_targets);
        let saved_loop_depth = self.loop_depth;
        self.init_ctx = None;
        self.loop_depth = 0;
        self.current_member = self.new_member();
        self.push_scope();
        let mut state = FlowState::default();
        for param in &method.params {
            if let Some((ident, is_final)) = formal_param(param) {
                let id =
                    self.alloc_local(&ident.name, ident.span(), is_final, false, VarKind::Param);
                self.declare_in_scope(&ident.name, id);
                state.da.insert(id);
            }
        }
        self.return_targets.push(ReturnTarget {
            constructor_blank: None,
        });
        let result = self.eval_block(body, state);
        let _ = result;
        self.return_targets = saved_returns;
        self.finally_frames = saved_finally;
        self.jump_targets = saved_jumps;
        self.yield_targets = saved_yields;
        self.init_ctx = saved_init;
        self.current_member = saved_member;
        self.pattern_vars.truncate(saved_patterns);
        self.loop_depth = saved_loop_depth;
        self.pop_scope();
    }

    fn analyze_interface(&mut self, interface: &InterfaceDecl, capture: Option<FlowState>) {
        let pushed_capture = if let Some(state) = capture {
            self.capture_states.push((self.current_member, state));
            true
        } else {
            false
        };
        let mut class_decls: Vec<ClassBodyDecl> = Vec::new();
        for member in &interface.body.members {
            match member {
                InterfaceMemberDecl::Field(field) => {
                    class_decls.push(ClassBodyDecl::Field(field.clone()));
                }
                InterfaceMemberDecl::Method(method) => {
                    class_decls.push(ClassBodyDecl::Method(method.clone()));
                }
                InterfaceMemberDecl::Class(c) => {
                    class_decls.push(ClassBodyDecl::Class(c.clone()));
                }
                InterfaceMemberDecl::Interface(i) => {
                    class_decls.push(ClassBodyDecl::Interface(i.clone()));
                }
                InterfaceMemberDecl::Enum(e) => {
                    class_decls.push(ClassBodyDecl::Enum(e.clone()));
                }
                InterfaceMemberDecl::Record(r) => {
                    class_decls.push(ClassBodyDecl::Record(r.clone()));
                }
                InterfaceMemberDecl::AnnotationInterface(a) => {
                    class_decls.push(ClassBodyDecl::AnnotationType(a.clone()));
                }
                _ => {}
            }
        }
        self.analyze_class(
            &interface.name.name,
            &class_decls,
            true,
            interface.body.brace_span.1,
            None,
        );
        if pushed_capture {
            self.capture_states.pop();
        }
    }

    fn analyze_annotation(
        &mut self,
        annotation: &AnnotationInterfaceDecl,
        capture: Option<FlowState>,
    ) {
        let pushed_capture = if let Some(state) = capture {
            self.capture_states.push((self.current_member, state));
            true
        } else {
            false
        };
        let mut class_decls: Vec<ClassBodyDecl> = Vec::new();
        for member in &annotation.body.members {
            match member {
                AnnotationInterfaceMember::Field(field) => {
                    class_decls.push(ClassBodyDecl::Field(field.clone()));
                }
                AnnotationInterfaceMember::Class(c) => {
                    class_decls.push(ClassBodyDecl::Class(c.clone()));
                }
                AnnotationInterfaceMember::Interface(i) => {
                    class_decls.push(ClassBodyDecl::Interface(i.clone()));
                }
                AnnotationInterfaceMember::Enum(e) => {
                    class_decls.push(ClassBodyDecl::Enum(e.clone()));
                }
                AnnotationInterfaceMember::Record(r) => {
                    class_decls.push(ClassBodyDecl::Record(r.clone()));
                }
                AnnotationInterfaceMember::AnnotationInterface(a) => {
                    class_decls.push(ClassBodyDecl::AnnotationType(a.clone()));
                }
                _ => {}
            }
        }
        self.analyze_class(
            &annotation.name.name,
            &class_decls,
            true,
            annotation.body.brace_span.1,
            None,
        );
        if pushed_capture {
            self.capture_states.pop();
        }
    }

    fn analyze_enum(&mut self, enum_decl: &EnumDecl, capture: Option<FlowState>) {
        let pushed_capture = if let Some(state) = capture {
            self.capture_states.push((self.current_member, state));
            true
        } else {
            false
        };
        let class_id = self.next_class;
        self.next_class += 1;
        let mut fields = HashMap::new();
        // Enum constants are implicitly static final fields.
        for constant in &enum_decl.body.constants {
            let name = &constant.name;
            let key = VarKey {
                start: name.span.start(),
                end: name.span.end(),
                tag: 1,
            };
            let member = self.new_member();
            let var = self.alloc_var(
                &name.name,
                key,
                member,
                VarKind::Field,
                true,
                false,
                Some(class_id),
                true,
                name.span(),
            );
            fields.insert(
                name.name.clone(),
                FieldInfo {
                    name: name.name.clone(),
                    var: Some(var),
                    is_final: true,
                    is_static: true,
                    has_initializer: true,
                    owner: class_id,
                },
            );
        }
        let mut decls: Vec<ClassBodyDecl> = enum_decl.body.members.clone();
        // Keep declaration order for static prologue.
        let _ = &mut decls;
        let (mut collected_fields, components, blank_finals) =
            self.collect_fields(&decls, class_id, false, false, &HashMap::new());
        for (name, field) in collected_fields.drain() {
            fields.insert(name, field);
        }
        let _ = components;
        let static_blank: Vec<VarId> = blank_finals
            .iter()
            .copied()
            .filter(|&var| {
                fields
                    .values()
                    .find(|f| f.var == Some(var))
                    .is_some_and(|f| f.is_static)
            })
            .collect();
        let instance_blank: Vec<VarId> = blank_finals
            .iter()
            .copied()
            .filter(|&var| {
                fields
                    .values()
                    .find(|f| f.var == Some(var))
                    .is_some_and(|f| !f.is_static)
            })
            .collect();
        let close_span = enum_decl.body.brace_span.1;
        let fields_clone = fields.clone();
        let _ = self.push_class_with_id(
            class_id,
            &enum_decl.name.name,
            false,
            close_span,
            fields_clone.clone(),
            Vec::new(),
        );
        // Enum constant arguments are evaluated before static field initializers.
        let saved_init = self.init_ctx;
        let saved_member = self.current_member;
        let saved_emit = self.emit;
        self.init_ctx = Some(InitCtx {
            class_id,
            is_static: true,
        });
        self.current_member = self.new_member();
        let mut static_state = self.base_field_state(&fields_clone, true, false);
        for constant in &enum_decl.body.constants {
            for arg in &constant.args {
                if let Some(next) = self.eval_expr(arg, &mut static_state) {
                    static_state = next;
                }
            }
        }
        let _ = saved_emit;
        self.analyze_static_prologue_enum(
            &decls,
            class_id,
            &fields_clone,
            &static_blank,
            static_state,
            close_span,
        );
        self.init_ctx = saved_init;
        self.current_member = saved_member;

        let prologue_start = self.base_field_state(&fields_clone, false, false);
        let prologue_end = self.analyze_instance_prologue(&decls, class_id, prologue_start.clone());
        let has_constructor = decls
            .iter()
            .any(|d| matches!(d, ClassBodyDecl::Constructor(_)));
        for member in &decls {
            match member {
                ClassBodyDecl::Constructor(constructor) => {
                    let starts_with_this = matches!(
                        constructor.body.explicit_constructor_call,
                        Some(ExplicitConstructorCall::This { .. })
                    );
                    self.analyze_constructor(
                        constructor,
                        class_id,
                        &fields_clone,
                        &prologue_start,
                        prologue_end.as_ref(),
                        &instance_blank,
                        starts_with_this,
                    );
                }
                ClassBodyDecl::Method(method) => self.analyze_method(method),
                ClassBodyDecl::Class(inner) => {
                    self.analyze_class(
                        &inner.name.name,
                        &inner.body.declarations,
                        false,
                        inner.body.brace_span.1,
                        None,
                    );
                }
                ClassBodyDecl::Interface(inner) => self.analyze_interface(inner, None),
                ClassBodyDecl::Enum(inner) => self.analyze_enum(inner, None),
                ClassBodyDecl::Record(inner) => self.analyze_record(inner, None),
                ClassBodyDecl::AnnotationType(inner) => self.analyze_annotation(inner, None),
                _ => {}
            }
        }
        if !has_constructor {
            if let Some(state) = &prologue_end {
                self.report_missing_blanks(&instance_blank, state, close_span);
            } else {
                self.report_missing_blanks(&instance_blank, &prologue_start, close_span);
            }
        }
        for constant in &enum_decl.body.constants {
            if let Some(body) = &constant.body {
                self.analyze_anonymous_body(body, &constant.name.name, None);
            }
        }
        self.classes.pop();
        if pushed_capture {
            self.capture_states.pop();
        }
    }

    fn analyze_static_prologue_enum(
        &mut self,
        decls: &[ClassBodyDecl],
        class_id: usize,
        fields: &HashMap<String, FieldInfo>,
        static_blank: &[VarId],
        mut state: FlowState,
        close_span: Span,
    ) {
        let saved_init = self.init_ctx;
        let saved_member = self.current_member;
        self.init_ctx = Some(InitCtx {
            class_id,
            is_static: true,
        });
        self.current_member = self.new_member();
        for item in decls {
            match item {
                ClassBodyDecl::Field(field) => {
                    let is_static = field
                        .modifiers
                        .iter()
                        .any(|m| matches!(m, java_lang::ast::Modifier::Static(_)));
                    if !is_static {
                        continue;
                    }
                    for declarator in &field.declarators {
                        if let Some(init) = &declarator.initializer {
                            match self.eval_expr(init, &mut state) {
                                Some(n) => state = n,
                                None => break,
                            }
                        }
                    }
                }
                ClassBodyDecl::StaticInit(init) => {
                    self.push_scope();
                    let out = self.eval_block(&init.block, state.clone());
                    self.pop_scope();
                    if let Some(n) = out {
                        state = n;
                    }
                }
                _ => {}
            }
        }
        let _ = fields;
        self.report_missing_blanks(static_blank, &state, close_span);
        self.init_ctx = saved_init;
        self.current_member = saved_member;
    }

    fn analyze_record(&mut self, record: &RecordDecl, capture: Option<FlowState>) {
        let pushed_capture = if let Some(state) = capture {
            self.capture_states.push((self.current_member, state));
            true
        } else {
            false
        };
        let class_id = self.next_class;
        self.next_class += 1;
        let component_names: Vec<String> = record
            .components
            .components
            .iter()
            .map(|c| match c {
                java_lang::ast::RecordComponent::Normal { name, .. }
                | java_lang::ast::RecordComponent::VarArgs { name, .. } => name.name.clone(),
            })
            .collect();
        let has_compact = record
            .body
            .members
            .iter()
            .any(|m| matches!(m, RecordBodyDecl::CompactConstructor(_)));
        let has_explicit_canonical = record.body.members.iter().any(|m| match m {
            RecordBodyDecl::Constructor(c) => c.params.len() == component_names.len(),
            _ => false,
        });
        let components_blank = has_explicit_canonical && !has_compact;
        let mut component_vars = HashMap::new();
        for component in &record.components.components {
            let name = match component {
                java_lang::ast::RecordComponent::Normal { name, .. }
                | java_lang::ast::RecordComponent::VarArgs { name, .. } => name,
            };
            let key = VarKey {
                start: name.span.start(),
                end: name.span.end(),
                tag: 1,
            };
            let member = self.new_member();
            let var = self.alloc_var(
                &name.name,
                key,
                member,
                VarKind::Field,
                true,
                components_blank,
                Some(class_id),
                false,
                name.span(),
            );
            component_vars.insert(name.name.clone(), var);
        }
        let mut decls: Vec<ClassBodyDecl> = Vec::new();
        let mut compact_ctors: Vec<&CompactConstructorDecl> = Vec::new();
        let mut record_decls_for_prologue: Vec<ClassBodyDecl> = Vec::new();
        for member in &record.body.members {
            match member {
                RecordBodyDecl::Field(field) => {
                    decls.push(ClassBodyDecl::Field(field.clone()));
                    record_decls_for_prologue.push(ClassBodyDecl::Field(field.clone()));
                }
                RecordBodyDecl::Method(method) => {
                    decls.push(ClassBodyDecl::Method(method.clone()));
                }
                RecordBodyDecl::Constructor(constructor) => {
                    decls.push(ClassBodyDecl::Constructor(constructor.clone()));
                }
                RecordBodyDecl::CompactConstructor(compact) => {
                    compact_ctors.push(compact);
                }
                RecordBodyDecl::InstanceInit(init) => {
                    if self.block_is_static(&init.block) {
                        decls.push(ClassBodyDecl::StaticInit(java_lang::ast::StaticInit {
                            static_span: init.block.brace_span.0,
                            block: init.block.clone(),
                        }));
                    } else {
                        decls.push(ClassBodyDecl::InstanceInit(init.clone()));
                        record_decls_for_prologue.push(ClassBodyDecl::InstanceInit(init.clone()));
                    }
                }
                RecordBodyDecl::StaticInit(init) => {
                    decls.push(ClassBodyDecl::StaticInit(init.clone()));
                }
                RecordBodyDecl::Class(c) => decls.push(ClassBodyDecl::Class(c.clone())),
                RecordBodyDecl::Interface(i) => decls.push(ClassBodyDecl::Interface(i.clone())),
                RecordBodyDecl::Enum(e) => decls.push(ClassBodyDecl::Enum(e.clone())),
                RecordBodyDecl::Record(r) => decls.push(ClassBodyDecl::Record(r.clone())),
                _ => {}
            }
        }
        let (mut fields, components, blank_finals) =
            self.collect_fields(&decls, class_id, false, !components_blank, &component_vars);
        // Components must always be present even if collect_fields recomputed.
        for (name, var) in &components {
            if !fields.contains_key(name) {
                fields.insert(
                    name.clone(),
                    FieldInfo {
                        name: name.clone(),
                        var: Some(*var),
                        is_final: true,
                        is_static: false,
                        has_initializer: !components_blank,
                        owner: class_id,
                    },
                );
            }
        }
        let mut fields_fixed = fields;
        for field in fields_fixed.values_mut() {
            field.owner = class_id;
        }
        let static_blank: Vec<VarId> = blank_finals
            .iter()
            .copied()
            .filter(|&var| {
                fields_fixed
                    .values()
                    .find(|f| f.var == Some(var))
                    .is_some_and(|f| f.is_static)
            })
            .collect();
        let instance_blank: Vec<VarId> = blank_finals
            .iter()
            .copied()
            .filter(|&var| {
                fields_fixed
                    .values()
                    .find(|f| f.var == Some(var))
                    .is_some_and(|f| !f.is_static)
            })
            .collect();
        let close_span = record.body.brace_span.1;
        let _ = self.push_class_with_id(
            class_id,
            &record.name.name,
            false,
            close_span,
            fields_fixed.clone(),
            components.clone(),
        );
        self.analyze_static_prologue(&decls, class_id, &fields_fixed, &static_blank);
        let prologue_start = self.base_field_state(&fields_fixed, false, false);
        let prologue_end = self.analyze_instance_prologue(
            &record_decls_for_prologue,
            class_id,
            prologue_start.clone(),
        );
        let has_any_ctor = decls
            .iter()
            .any(|d| matches!(d, ClassBodyDecl::Constructor(_)))
            || !compact_ctors.is_empty();
        for member in &decls {
            match member {
                ClassBodyDecl::Constructor(constructor) => {
                    let starts_with_this = matches!(
                        constructor.body.explicit_constructor_call,
                        Some(ExplicitConstructorCall::This { .. })
                    );
                    self.analyze_constructor(
                        constructor,
                        class_id,
                        &fields_fixed,
                        &prologue_start,
                        prologue_end.as_ref(),
                        &instance_blank,
                        starts_with_this,
                    );
                }
                ClassBodyDecl::Method(method) => self.analyze_method(method),
                ClassBodyDecl::Class(c) => {
                    self.analyze_class(
                        &c.name.name,
                        &c.body.declarations,
                        false,
                        c.body.brace_span.1,
                        None,
                    );
                }
                ClassBodyDecl::Interface(i) => self.analyze_interface(i, None),
                ClassBodyDecl::Enum(e) => self.analyze_enum(e, None),
                ClassBodyDecl::Record(r) => self.analyze_record(r, None),
                ClassBodyDecl::AnnotationType(a) => self.analyze_annotation(a, None),
                _ => {}
            }
        }
        for compact in &compact_ctors {
            self.analyze_compact_constructor(
                compact,
                class_id,
                &fields_fixed,
                &prologue_start,
                prologue_end.as_ref(),
                &instance_blank,
                &component_names,
            );
        }
        if !has_any_ctor {
            if let Some(state) = &prologue_end {
                self.report_missing_blanks(&instance_blank, state, close_span);
            } else {
                self.report_missing_blanks(&instance_blank, &prologue_start, close_span);
            }
        }
        self.classes.pop();
        if pushed_capture {
            self.capture_states.pop();
        }
    }

    fn analyze_compact_constructor(
        &mut self,
        compact: &CompactConstructorDecl,
        class_id: usize,
        fields: &HashMap<String, FieldInfo>,
        prologue_start: &FlowState,
        prologue_end: Option<&FlowState>,
        blank_finals: &[VarId],
        component_names: &[String],
    ) {
        let saved_init = self.init_ctx;
        let saved_member = self.current_member;
        let saved_patterns = self.pattern_vars.len();
        let saved_returns = std::mem::take(&mut self.return_targets);
        let saved_finally = std::mem::take(&mut self.finally_frames);
        let saved_jumps = std::mem::take(&mut self.jump_targets);
        let saved_yields = std::mem::take(&mut self.yield_targets);
        let saved_loop_depth = self.loop_depth;
        self.loop_depth = 0;
        self.init_ctx = Some(InitCtx {
            class_id,
            is_static: false,
        });
        self.current_member = self.new_member();
        self.push_scope();
        let mut compact_params = Vec::new();
        for name in component_names {
            let id = self.alloc_synth_local(name, self.current_member, false, false);
            self.declare_in_scope(name, id);
            compact_params.push(id);
        }
        let mut state = prologue_end
            .cloned()
            .unwrap_or_else(|| prologue_start.clone());
        for id in compact_params {
            state.assign(id);
        }
        self.return_targets.push(ReturnTarget {
            constructor_blank: Some(blank_finals.to_vec()),
        });
        let end_state = self.eval_stmts(&compact.body.stmts, state.clone());
        if let Some(end) = &end_state {
            self.report_missing_blanks(blank_finals, end, compact.body.brace_span.1);
        }
        let _ = &mut state;
        self.return_targets = saved_returns;
        self.finally_frames = saved_finally;
        self.jump_targets = saved_jumps;
        self.yield_targets = saved_yields;
        self.init_ctx = saved_init;
        self.current_member = saved_member;
        self.pattern_vars.truncate(saved_patterns);
        self.loop_depth = saved_loop_depth;
        self.pop_scope();
        let _ = fields;
    }

    fn analyze_anonymous_body(
        &mut self,
        body: &java_lang::ast::ClassBodyDeclList,
        name: &str,
        capture: Option<FlowState>,
    ) {
        self.analyze_class(name, &body.declarations, false, body.brace_span.1, capture);
    }

    fn analyze_class_members(
        &mut self,
        members: &[ClassBodyDecl],
        name: &str,
        is_interface: bool,
        _is_record: bool,
        _components: Vec<String>,
        close_span: Span,
    ) {
        self.analyze_class(name, members, is_interface, close_span, None);
    }

    // ------------------------------------------------------------------
    // Statements

    fn eval_block(&mut self, block: &Block, state: FlowState) -> Option<FlowState> {
        self.push_scope();
        let result = self.eval_block_inner(block, state);
        self.pop_scope();
        result
    }

    fn eval_block_inner(&mut self, block: &Block, state: FlowState) -> Option<FlowState> {
        self.eval_stmts(&block.stmts, state)
    }

    fn eval_stmts(&mut self, stmts: &[Stmt], mut state: FlowState) -> Option<FlowState> {
        for stmt in stmts {
            state = self.eval_stmt(stmt, state)?;
        }
        Some(state)
    }

    fn eval_stmt(&mut self, stmt: &Stmt, state: FlowState) -> Option<FlowState> {
        match stmt {
            Stmt::Empty(_) => Some(state),
            Stmt::Block(block) => self.eval_block(block, state),
            Stmt::Labeled(labeled) => self.eval_labeled(labeled, state),
            Stmt::Expr(expr_stmt) => {
                let mut next = state;
                match self.eval_expr(&expr_stmt.expr, &mut next) {
                    Some(updated) => Some(updated),
                    None => None,
                }
            }
            Stmt::LocalVarDecl(decl) => {
                let mut next = state;
                self.eval_local_decl(decl, &mut next);
                Some(next)
            }
            Stmt::If(if_stmt) => self.eval_if(if_stmt, state),
            Stmt::Assert(assert_stmt) => {
                let before = state;
                let mut cond_state = before.clone();
                let cond = self.eval_cond(&assert_stmt.cond, before.clone());
                if let Some(true_state) = cond.true_state {
                    cond_state = true_state;
                }
                if let Some((_, detail)) = &assert_stmt.detail {
                    let _ = self.eval_expr(detail, &mut cond_state);
                }
                Some(before)
            }
            Stmt::Switch(switch_stmt) => self.eval_switch_stmt(switch_stmt, state),
            Stmt::While(while_stmt) => self.eval_while(while_stmt, state, Vec::new()),
            Stmt::DoWhile(do_while) => self.eval_do_while(do_while, state, Vec::new()),
            Stmt::For(for_stmt) => self.eval_for(for_stmt, state, Vec::new()),
            Stmt::EnhancedFor(enhanced) => self.eval_enhanced_for(enhanced, state, Vec::new()),
            Stmt::Break(jump) => {
                let label = jump.label.as_ref().map(|l| l.name.clone());
                if let Some(index) = self.find_jump_target(label.as_deref(), false) {
                    self.record_jump(index, true, &state);
                }
                None
            }
            Stmt::Continue(jump) => {
                let label = jump.label.as_ref().map(|l| l.name.clone());
                if let Some(index) = self.find_jump_target(label.as_deref(), true) {
                    self.record_jump(index, false, &state);
                }
                None
            }
            Stmt::Return(return_stmt) => {
                let mut next = state;
                if let Some(value) = &return_stmt.value {
                    if let Some(updated) = self.eval_expr(value, &mut next) {
                        next = updated;
                    }
                }
                if let Some(target) = self.return_targets.last().cloned()
                    && let Some(blanks) = target.constructor_blank
                    && !blanks.is_empty()
                {
                    if let Some(frame) = self.finally_frames.last_mut() {
                        frame.push(PendingReturn {
                            state: next,
                            span: return_stmt.return_span,
                            blanks,
                        });
                    } else {
                        self.report_missing_blanks(&blanks, &next, return_stmt.return_span);
                    }
                }
                None
            }
            Stmt::Throw(throw_stmt) => {
                let mut next = state;
                let _ = self.eval_expr(&throw_stmt.expr, &mut next);
                None
            }
            Stmt::Synchronized(sync_stmt) => {
                let mut next = state;
                let updated = self.eval_expr(&sync_stmt.lock, &mut next);
                if let Some(updated) = updated {
                    next = updated;
                }
                self.eval_block(&sync_stmt.body, next)
            }
            Stmt::Try(try_stmt) => self.eval_try(try_stmt, state),
            Stmt::Yield(yield_stmt) => {
                let mut next = state;
                if let Some(updated) = self.eval_expr(&yield_stmt.value, &mut next) {
                    next = updated;
                }
                if let Some(target) = self.yield_targets.last_mut() {
                    target.push(next);
                }
                None
            }
            Stmt::ClassDecl(decl) => {
                self.analyze_type_decl(decl, Some(state.clone()));
                Some(state)
            }
        }
    }

    fn eval_resource_decl(&mut self, decl: &LocalVarDeclStmt, state: &mut FlowState) {
        let is_final = decl
            .modifiers
            .iter()
            .any(|m| matches!(m, java_lang::ast::Modifier::Final(_)));
        for declarator in &decl.declarators {
            let Some(name) = &declarator.name else {
                if let Some(init) = &declarator.initializer {
                    if let Some(updated) = self.eval_expr(init, state) {
                        *state = updated;
                    }
                }
                continue;
            };
            let has_init = declarator.initializer.is_some();
            let id = self.alloc_local(&name.name, name.span(), true, !has_init, VarKind::Local);
            self.declare_in_scope(&name.name, id);
            state.unassign(id);
            if let Some(init) = &declarator.initializer {
                if let Some(updated) = self.eval_expr(init, state) {
                    *state = updated;
                }
                if self.vars[id.0].member == self.current_member {
                    state.assign(id);
                }
            }
        }
        let _ = is_final;
    }

    fn eval_local_decl(&mut self, decl: &LocalVarDeclStmt, state: &mut FlowState) {
        let is_final = decl
            .modifiers
            .iter()
            .any(|m| matches!(m, java_lang::ast::Modifier::Final(_)));
        for declarator in &decl.declarators {
            let Some(name) = &declarator.name else {
                if let Some(init) = &declarator.initializer {
                    if let Some(updated) = self.eval_expr(init, state) {
                        *state = updated;
                    }
                }
                continue;
            };
            let has_init = declarator.initializer.is_some();
            let id = self.alloc_local(
                &name.name,
                name.span(),
                is_final,
                is_final && !has_init,
                VarKind::Local,
            );
            self.declare_in_scope(&name.name, id);
            state.unassign(id);
            if let Some(init) = &declarator.initializer {
                if let Some(updated) = self.eval_expr(init, state) {
                    *state = updated;
                }
                if self.vars[id.0].member == self.current_member {
                    state.assign(id);
                }
                if is_final && let Some(value) = self.const_value(init) {
                    self.consts.insert(id, value);
                }
            }
        }
    }

    fn eval_labeled(
        &mut self,
        labeled: &java_lang::ast::LabeledStmt,
        state: FlowState,
    ) -> Option<FlowState> {
        let label = labeled.label.name.clone();
        // A label directly on a loop belongs to the loop's continue target.
        if let Stmt::While(while_stmt) = labeled.stmt.as_ref() {
            return self.eval_while(while_stmt, state, vec![label]);
        }
        if let Stmt::DoWhile(do_while) = labeled.stmt.as_ref() {
            return self.eval_do_while(do_while, state, vec![label]);
        }
        if let Stmt::For(for_stmt) = labeled.stmt.as_ref() {
            return self.eval_for(for_stmt, state, vec![label]);
        }
        if let Stmt::EnhancedFor(enhanced) = labeled.stmt.as_ref() {
            return self.eval_enhanced_for(enhanced, state, vec![label]);
        }
        if let Stmt::Labeled(inner) = labeled.stmt.as_ref() {
            // Chain labels around a loop: collect all labels.
            let mut labels = vec![label.clone()];
            let mut current: &Stmt = labeled.stmt.as_ref();
            while let Stmt::Labeled(next) = current {
                labels.push(next.label.name.clone());
                current = next.stmt.as_ref();
            }
            match current {
                Stmt::While(w) => return self.eval_while(w, state, labels),
                Stmt::DoWhile(d) => return self.eval_do_while(d, state, labels),
                Stmt::For(f) => return self.eval_for(f, state, labels),
                Stmt::EnhancedFor(e) => return self.eval_enhanced_for(e, state, labels),
                _ => {
                    let _ = inner;
                }
            }
        }
        let target_index = self.jump_targets.len();
        self.jump_targets.push(JumpTarget {
            labels: vec![label],
            is_loop: false,
            accepts_unlabeled_break: false,
            break_states: Vec::new(),
            continue_states: Vec::new(),
        });
        let normal = self.eval_stmt(&labeled.stmt, state);
        let target = self.jump_targets.pop().unwrap_or(JumpTarget {
            labels: Vec::new(),
            is_loop: false,
            accepts_unlabeled_break: false,
            break_states: Vec::new(),
            continue_states: Vec::new(),
        });
        let _ = target_index;
        let mut exits = target.break_states;
        if let Some(normal) = normal {
            exits.push(normal);
        }
        FlowState::intersect_all(exits)
    }

    fn find_jump_target(&self, label: Option<&str>, is_continue: bool) -> Option<usize> {
        for (index, target) in self.jump_targets.iter().enumerate().rev() {
            if let Some(label) = label {
                if target.labels.iter().any(|l| l == label) && (!is_continue || target.is_loop) {
                    return Some(index);
                }
            } else if is_continue {
                if target.is_loop {
                    return Some(index);
                }
            } else if target.accepts_unlabeled_break {
                return Some(index);
            }
        }
        None
    }

    fn record_jump(&mut self, index: usize, is_break: bool, state: &FlowState) {
        if let Some(silent_from) = self.silent_from
            && index < silent_from
        {
            return;
        }
        if let Some(target) = self.jump_targets.get_mut(index) {
            if is_break {
                target.break_states.push(state.clone());
            } else {
                target.continue_states.push(state.clone());
            }
        }
    }

    fn eval_if(&mut self, if_stmt: &IfStmt, state: FlowState) -> Option<FlowState> {
        let cond = self.eval_cond(&if_stmt.cond, state);
        let constant = self.bool_const(&if_stmt.cond);
        let true_input = cond.true_state;
        let false_input = cond.false_state;
        let then_result = match true_input.clone() {
            Some(input) => self.eval_stmt(&if_stmt.then_stmt, input),
            None => None,
        };
        let else_result = if let Some((_, else_stmt)) = &if_stmt.else_clause {
            match false_input.clone() {
                Some(input) => self.eval_stmt(else_stmt, input),
                None => None,
            }
        } else {
            false_input.clone()
        };
        match constant {
            Some(true) => then_result,
            Some(false) => else_result,
            None => {
                let mut exits = Vec::new();
                if let Some(result) = then_result {
                    exits.push(result);
                }
                if let Some(result) = else_result {
                    exits.push(result);
                }
                FlowState::intersect_all(exits)
            }
        }
    }

    fn eval_switch_stmt(
        &mut self,
        switch_stmt: &SwitchStmt,
        state: FlowState,
    ) -> Option<FlowState> {
        let base = match self.eval_expr(&switch_stmt.selector, &mut { state.clone() }) {
            Some(updated) => updated,
            None => state.clone(),
        };
        self.push_scope();
        let target_index = self.jump_targets.len();
        self.jump_targets.push(JumpTarget {
            labels: Vec::new(),
            is_loop: false,
            accepts_unlabeled_break: true,
            break_states: Vec::new(),
            continue_states: Vec::new(),
        });
        let arrow_style = switch_stmt
            .cases
            .iter()
            .any(|group| self.is_arrow(group.colon_span));
        let mut has_default = false;
        let mut has_pattern = false;
        let mut exits: Vec<FlowState> = Vec::new();
        if arrow_style {
            for group in &switch_stmt.cases {
                let mut label_state = base.clone();
                let _ = self.visit_switch_labels(
                    &group.labels,
                    &mut label_state,
                    &mut has_default,
                    &mut has_pattern,
                );
                if let Some(result) = self.eval_stmts(&group.stmts, label_state) {
                    exits.push(result);
                }
            }
        } else {
            let mut fallthrough: Option<FlowState> = None;
            for group in &switch_stmt.cases {
                let mut direct: Vec<FlowState> = Vec::new();
                for label in &group.labels {
                    let mut label_state = base.clone();
                    let _ = self.visit_switch_case_label(
                        label,
                        &mut label_state,
                        &mut has_default,
                        &mut has_pattern,
                    );
                    direct.push(label_state);
                }
                let direct_state = if direct.is_empty() {
                    Some(base.clone())
                } else {
                    FlowState::intersect_all(direct)
                };
                let entry = match (direct_state, fallthrough.clone()) {
                    (Some(direct), Some(fall)) => {
                        let mut merged = direct;
                        merged.intersect_with(&fall);
                        Some(merged)
                    }
                    (Some(direct), None) => Some(direct),
                    (None, Some(fall)) => Some(fall),
                    (None, None) => None,
                };
                let result = match entry {
                    Some(entry_state) => self.eval_stmts(&group.stmts, entry_state),
                    None => None,
                };
                fallthrough = result;
            }
            if let Some(result) = fallthrough {
                exits.push(result);
            }
        }
        let target = self.jump_targets.pop().unwrap_or(JumpTarget {
            labels: Vec::new(),
            is_loop: false,
            accepts_unlabeled_break: false,
            break_states: Vec::new(),
            continue_states: Vec::new(),
        });
        let _ = target_index;
        exits.extend(target.break_states);
        if !has_default && !has_pattern {
            exits.push(base);
        }
        self.pop_scope();
        FlowState::intersect_all(exits)
    }

    fn visit_switch_case_label(
        &mut self,
        label: &SwitchCase,
        state: &mut FlowState,
        has_default: &mut bool,
        has_pattern: &mut bool,
    ) -> Option<FlowState> {
        match label {
            SwitchCase::CaseValues { values, .. } => {
                for value in values {
                    if let Some(updated) = self.eval_expr(value, state) {
                        *state = updated;
                    }
                }
            }
            SwitchCase::CasePattern { pattern, guard, .. } => {
                *has_pattern = true;
                self.bind_pattern(pattern, state);
                if let Some(guard) = guard.as_ref() {
                    let _ = self.eval_expr(&guard.expr, state);
                }
            }
            SwitchCase::CaseNull { .. } => {}
            SwitchCase::CaseNullDefault { .. } => *has_default = true,
            SwitchCase::Default { .. } => *has_default = true,
        }
        Some(state.clone())
    }

    fn visit_switch_labels(
        &mut self,
        labels: &[SwitchCase],
        state: &mut FlowState,
        has_default: &mut bool,
        has_pattern: &mut bool,
    ) -> Option<FlowState> {
        for label in labels {
            self.visit_switch_case_label(label, state, has_default, has_pattern);
        }
        Some(state.clone())
    }

    fn bind_pattern(&mut self, pattern: &Pattern, _state: &mut FlowState) {
        match pattern {
            Pattern::TypePattern(type_pattern) => {
                if let Some(name) = &type_pattern.name {
                    let id =
                        self.alloc_local(&name.name, name.span(), false, false, VarKind::Pattern);
                    self.pattern_vars
                        .push((name.name.clone(), id, name.span().start()));
                    if let Some(scope) = self.scopes.last_mut() {
                        // Pattern variables stay visible through the global
                        // flow-scoped list; do not leak into block scopes.
                        let _ = scope;
                    }
                }
            }
            Pattern::RecordPattern(record) => {
                for component in &record.components {
                    self.bind_pattern(component, _state);
                }
            }
            Pattern::Unnamed(_) => {}
        }
    }

    fn loop_header_fixed_point<F>(&mut self, entry: FlowState, mut step: F) -> FlowState
    where
        F: FnMut(&mut Self, &FlowState) -> (Vec<FlowState>, Vec<FlowState>),
    {
        let mut header = entry.clone();
        let saved_emit = self.emit;
        self.emit = false;
        for _ in 0..64 {
            let saved_silent = self.silent_from;
            self.silent_from = Some(self.jump_targets.len());
            let (backs, _breaks) = step(self, &header);
            self.silent_from = saved_silent;
            let mut next = entry.clone();
            for back in &backs {
                next.intersect_with(back);
            }
            if next == header {
                break;
            }
            header = next;
        }
        self.emit = saved_emit;
        header
    }

    fn eval_while(
        &mut self,
        while_stmt: &java_lang::ast::WhileStmt,
        state: FlowState,
        labels: Vec<String>,
    ) -> Option<FlowState> {
        let entry = state;
        let constant = self.bool_const(&while_stmt.cond);
        let header = if constant == Some(false) {
            entry.clone()
        } else {
            self.loop_header_fixed_point(entry.clone(), |this, header| {
                let cond = this.eval_cond(&while_stmt.cond, header.clone());
                let mut backs = Vec::new();
                if let Some(true_state) = cond.true_state {
                    this.jump_targets.push(JumpTarget {
                        labels: labels.clone(),
                        is_loop: true,
                        accepts_unlabeled_break: true,
                        break_states: Vec::new(),
                        continue_states: Vec::new(),
                    });
                    let body_exit = this.eval_stmt(&while_stmt.body, true_state);
                    let target = this.jump_targets.pop().unwrap_or(JumpTarget {
                        labels: Vec::new(),
                        is_loop: true,
                        accepts_unlabeled_break: true,
                        break_states: Vec::new(),
                        continue_states: Vec::new(),
                    });
                    if let Some(exit) = body_exit {
                        backs.push(exit);
                    }
                    backs.extend(target.continue_states);
                    (backs.clone(), target.break_states)
                } else {
                    (Vec::new(), Vec::new())
                }
            })
        };
        let cond = self.eval_cond(&while_stmt.cond, header.clone());
        let target_index = self.jump_targets.len();
        self.jump_targets.push(JumpTarget {
            labels,
            is_loop: true,
            accepts_unlabeled_break: true,
            break_states: Vec::new(),
            continue_states: Vec::new(),
        });
        self.loop_depth += 1;
        let _body = if let Some(true_state) = cond.true_state.clone() {
            self.eval_stmt(&while_stmt.body, true_state)
        } else {
            None
        };
        self.loop_depth = self.loop_depth.saturating_sub(1);
        let target = self.jump_targets.pop().unwrap_or(JumpTarget {
            labels: Vec::new(),
            is_loop: true,
            accepts_unlabeled_break: true,
            break_states: Vec::new(),
            continue_states: Vec::new(),
        });
        let _ = target_index;
        let mut exits = target.break_states;
        if constant != Some(true)
            && let Some(false_state) = cond.false_state
        {
            exits.push(false_state);
        }
        FlowState::intersect_all(exits)
    }

    fn eval_do_while(
        &mut self,
        do_while: &java_lang::ast::DoWhileStmt,
        state: FlowState,
        labels: Vec<String>,
    ) -> Option<FlowState> {
        let entry = state;
        let mut body_header = entry.clone();
        let saved_emit = self.emit;
        self.emit = false;
        for _ in 0..64 {
            self.silent_from = Some(self.jump_targets.len());
            self.jump_targets.push(JumpTarget {
                labels: labels.clone(),
                is_loop: true,
                accepts_unlabeled_break: true,
                break_states: Vec::new(),
                continue_states: Vec::new(),
            });
            let body_exit = self.eval_stmt(&do_while.body, body_header.clone());
            let target = self.jump_targets.pop().unwrap_or(JumpTarget {
                labels: Vec::new(),
                is_loop: true,
                accepts_unlabeled_break: true,
                break_states: Vec::new(),
                continue_states: Vec::new(),
            });
            self.silent_from = None;
            let mut cond_inputs = Vec::new();
            if let Some(exit) = body_exit {
                cond_inputs.push(exit);
            }
            cond_inputs.extend(target.continue_states);
            let cond_input = FlowState::intersect_all(cond_inputs);
            let next_header = if let Some(cond_input) = cond_input {
                let cond = self.eval_cond(&do_while.cond, cond_input);
                if let Some(true_state) = cond.true_state {
                    let mut next = entry.clone();
                    next.intersect_with(&true_state);
                    next
                } else {
                    entry.clone()
                }
            } else {
                entry.clone()
            };
            if next_header == body_header {
                break;
            }
            body_header = next_header;
        }
        self.emit = saved_emit;
        self.jump_targets.push(JumpTarget {
            labels,
            is_loop: true,
            accepts_unlabeled_break: true,
            break_states: Vec::new(),
            continue_states: Vec::new(),
        });
        self.loop_depth += 1;
        let body_exit = self.eval_stmt(&do_while.body, body_header);
        self.loop_depth = self.loop_depth.saturating_sub(1);
        let target = self.jump_targets.pop().unwrap_or(JumpTarget {
            labels: Vec::new(),
            is_loop: true,
            accepts_unlabeled_break: true,
            break_states: Vec::new(),
            continue_states: Vec::new(),
        });
        let mut cond_inputs = Vec::new();
        if let Some(exit) = body_exit {
            cond_inputs.push(exit);
        }
        cond_inputs.extend(target.continue_states);
        let mut exits = target.break_states;
        if let Some(cond_input) = FlowState::intersect_all(cond_inputs) {
            let cond = self.eval_cond(&do_while.cond, cond_input);
            if let Some(false_state) = cond.false_state {
                exits.push(false_state);
            }
        }
        FlowState::intersect_all(exits)
    }

    fn eval_for(
        &mut self,
        for_stmt: &java_lang::ast::ForStmt,
        state: FlowState,
        labels: Vec<String>,
    ) -> Option<FlowState> {
        self.push_scope();
        let mut entry = state;
        match &for_stmt.init {
            ForInit::Exprs(exprs) => {
                for expr in exprs {
                    if let Some(updated) = self.eval_expr(expr, &mut entry) {
                        entry = updated;
                    }
                }
            }
            ForInit::LocalVarDecl(decl) => {
                self.eval_local_decl(decl, &mut entry);
            }
        }
        let constant = for_stmt
            .cond
            .as_ref()
            .map(|c| self.bool_const(c))
            .unwrap_or(Some(true));
        let update = |this: &mut Self, input: &FlowState| -> Option<FlowState> {
            let mut state = input.clone();
            for expr in &for_stmt.update {
                match this.eval_expr(expr, &mut state) {
                    Some(updated) => state = updated,
                    None => return None,
                }
            }
            Some(state)
        };
        let header = self.loop_header_fixed_point(entry.clone(), |this, header| {
            let (cond_true, cond_false) = match &for_stmt.cond {
                Some(cond) => {
                    let result = this.eval_cond(cond, header.clone());
                    (result.true_state, result.false_state)
                }
                None => (Some(header.clone()), None),
            };
            let mut backs = Vec::new();
            if let Some(true_state) = cond_true {
                this.jump_targets.push(JumpTarget {
                    labels: labels.clone(),
                    is_loop: true,
                    accepts_unlabeled_break: true,
                    break_states: Vec::new(),
                    continue_states: Vec::new(),
                });
                let body_exit = this.eval_stmt(&for_stmt.body, true_state);
                let target = this.jump_targets.pop().unwrap_or(JumpTarget {
                    labels: Vec::new(),
                    is_loop: true,
                    accepts_unlabeled_break: true,
                    break_states: Vec::new(),
                    continue_states: Vec::new(),
                });
                let mut inputs = Vec::new();
                if let Some(exit) = body_exit {
                    inputs.push(exit);
                }
                inputs.extend(target.continue_states);
                if let Some(input) = FlowState::intersect_all(inputs)
                    && let Some(out) = update(this, &input)
                {
                    backs.push(out);
                }
            }
            let _ = cond_false;
            (backs, Vec::new())
        });
        let cond = match &for_stmt.cond {
            Some(cond) => self.eval_cond(cond, header.clone()),
            None => CondResult {
                true_state: Some(header.clone()),
                false_state: None,
                base_state: Some(header.clone()),
            },
        };
        let target_index = self.jump_targets.len();
        self.jump_targets.push(JumpTarget {
            labels,
            is_loop: true,
            accepts_unlabeled_break: true,
            break_states: Vec::new(),
            continue_states: Vec::new(),
        });
        self.loop_depth += 1;
        let body_exit = if let Some(true_state) = cond.true_state.clone() {
            self.eval_stmt(&for_stmt.body, true_state)
        } else {
            None
        };
        let mut update_inputs = Vec::new();
        if let Some(exit) = body_exit {
            update_inputs.push(exit);
        }
        let continues = self.jump_targets[target_index].continue_states.clone();
        update_inputs.extend(continues);
        if let Some(input) = FlowState::intersect_all(update_inputs) {
            let _ = update(self, &input);
        }
        self.loop_depth = self.loop_depth.saturating_sub(1);
        let target = self.jump_targets.pop().unwrap_or(JumpTarget {
            labels: Vec::new(),
            is_loop: true,
            accepts_unlabeled_break: true,
            break_states: Vec::new(),
            continue_states: Vec::new(),
        });
        let mut exits = target.break_states;
        if constant != Some(true)
            && let Some(false_state) = cond.false_state
        {
            exits.push(false_state);
        }
        self.pop_scope();
        FlowState::intersect_all(exits)
    }

    fn eval_enhanced_for(
        &mut self,
        enhanced: &java_lang::ast::EnhancedForStmt,
        state: FlowState,
        labels: Vec<String>,
    ) -> Option<FlowState> {
        self.push_scope();
        let mut base = state;
        if let Some(updated) = self.eval_expr(&enhanced.iterable, &mut base) {
            base = updated;
        }
        let mut var_ids = Vec::new();
        let is_final = enhanced
            .var_decl
            .modifiers
            .iter()
            .any(|m| matches!(m, java_lang::ast::Modifier::Final(_)));
        for declarator in &enhanced.var_decl.declarators {
            if let Some(name) = &declarator.name {
                let id = self.alloc_local(&name.name, name.span(), is_final, false, VarKind::Local);
                self.declare_in_scope(&name.name, id);
                base.assign(id);
                var_ids.push(id);
            }
        }
        let _ = var_ids;
        let entry = base.clone();
        let body_header = self.loop_header_fixed_point(entry.clone(), |this, header| {
            this.jump_targets.push(JumpTarget {
                labels: labels.clone(),
                is_loop: true,
                accepts_unlabeled_break: true,
                break_states: Vec::new(),
                continue_states: Vec::new(),
            });
            let body_exit = this.eval_stmt(&enhanced.body, header.clone());
            let target = this.jump_targets.pop().unwrap_or(JumpTarget {
                labels: Vec::new(),
                is_loop: true,
                accepts_unlabeled_break: true,
                break_states: Vec::new(),
                continue_states: Vec::new(),
            });
            let mut backs = Vec::new();
            if let Some(exit) = body_exit {
                backs.push(exit);
            }
            backs.extend(target.continue_states);
            (backs, target.break_states)
        });
        self.jump_targets.push(JumpTarget {
            labels,
            is_loop: true,
            accepts_unlabeled_break: true,
            break_states: Vec::new(),
            continue_states: Vec::new(),
        });
        self.loop_depth += 1;
        let _ = self.eval_stmt(&enhanced.body, body_header);
        self.loop_depth = self.loop_depth.saturating_sub(1);
        let target = self.jump_targets.pop().unwrap_or(JumpTarget {
            labels: Vec::new(),
            is_loop: true,
            accepts_unlabeled_break: true,
            break_states: Vec::new(),
            continue_states: Vec::new(),
        });
        let mut exits = vec![entry];
        exits.extend(target.break_states);
        self.pop_scope();
        FlowState::intersect_all(exits)
    }

    fn transfer_finally(
        &mut self,
        block: &Block,
        state: FlowState,
        barrier: usize,
    ) -> Option<FlowState> {
        let saved_emit = self.emit;
        let saved_silent = self.silent_from;
        self.emit = false;
        self.silent_from = Some(barrier);
        let out = self.eval_block(block, state);
        self.emit = saved_emit;
        self.silent_from = saved_silent;
        out
    }

    fn take_new_jumps(
        &mut self,
        barrier: usize,
        pre_breaks: &[usize],
        pre_continues: &[usize],
    ) -> Vec<(usize, bool, FlowState)> {
        let mut extracted = Vec::new();
        for index in 0..barrier.min(self.jump_targets.len()) {
            let target = &mut self.jump_targets[index];
            if target.break_states.len() > pre_breaks[index] {
                let tail = target.break_states.split_off(pre_breaks[index]);
                for state in tail {
                    extracted.push((index, true, state));
                }
            }
            if target.continue_states.len() > pre_continues[index] {
                let tail = target.continue_states.split_off(pre_continues[index]);
                for state in tail {
                    extracted.push((index, false, state));
                }
            }
        }
        extracted
    }

    fn after_finally(
        &mut self,
        finally_block: &Block,
        barrier: usize,
        pre_breaks: &[usize],
        pre_continues: &[usize],
        pending: &[PendingReturn],
        normal_input: Option<FlowState>,
        before: FlowState,
    ) -> Option<FlowState> {
        let extracted = self.take_new_jumps(barrier, pre_breaks, pre_continues);
        let _ = self.eval_block(finally_block, before);
        let normal_after =
            normal_input.and_then(|input| self.transfer_finally(finally_block, input, barrier));
        for (index, is_break, state) in extracted {
            if let Some(out) = self.transfer_finally(finally_block, state, barrier)
                && let Some(target) = self.jump_targets.get_mut(index)
            {
                if is_break {
                    target.break_states.push(out);
                } else {
                    target.continue_states.push(out);
                }
            }
        }
        for pending in pending {
            if let Some(out) = self.transfer_finally(finally_block, pending.state.clone(), barrier)
            {
                if let Some(outer) = self.finally_frames.last_mut() {
                    outer.push(PendingReturn {
                        state: out,
                        span: pending.span,
                        blanks: pending.blanks.clone(),
                    });
                } else {
                    self.report_missing_blanks(&pending.blanks, &out, pending.span);
                }
            }
        }
        normal_after
    }

    fn eval_try(&mut self, try_stmt: &TryStmt, state: FlowState) -> Option<FlowState> {
        match try_stmt {
            TryStmt::Basic {
                block,
                catches,
                finally_block,
                ..
            } => {
                let before = state.clone();
                let barrier = self.jump_targets.len();
                let pre_breaks: Vec<usize> = self
                    .jump_targets
                    .iter()
                    .map(|t| t.break_states.len())
                    .collect();
                let pre_continues: Vec<usize> = self
                    .jump_targets
                    .iter()
                    .map(|t| t.continue_states.len())
                    .collect();
                if finally_block.is_some() {
                    self.finally_frames.push(Vec::new());
                }
                let try_normal = self.eval_block(block, before.clone());
                let mut normal_inputs = Vec::new();
                if let Some(n) = try_normal {
                    normal_inputs.push(n);
                }
                for catch in catches {
                    self.push_scope();
                    if let Some(name) = &catch.param.name {
                        let is_final = catch
                            .param
                            .modifiers
                            .iter()
                            .any(|m| matches!(m, java_lang::ast::Modifier::Final(_)));
                        let id = self.alloc_local(
                            &name.name,
                            name.span(),
                            is_final,
                            false,
                            VarKind::Param,
                        );
                        self.declare_in_scope(&name.name, id);
                        let mut st = before.clone();
                        st.assign(id);
                        let catch_state = self.eval_block_inner(&catch.block, st);
                        self.pop_scope();
                        if let Some(n) = catch_state {
                            normal_inputs.push(n);
                        }
                        continue;
                    }
                    let catch_state = self.eval_block_inner(&catch.block, before.clone());
                    self.pop_scope();
                    if let Some(n) = catch_state {
                        normal_inputs.push(n);
                    }
                }
                let normal_input = FlowState::intersect_all(normal_inputs);
                if let Some((_, finally_block)) = finally_block {
                    let pending = self.finally_frames.pop().unwrap_or_default();
                    self.after_finally(
                        finally_block,
                        barrier,
                        &pre_breaks,
                        &pre_continues,
                        &pending,
                        normal_input,
                        before,
                    )
                } else {
                    normal_input
                }
            }
            TryStmt::TryWithResources {
                resources,
                block,
                catches,
                finally_block,
                ..
            } => {
                let before = state.clone();
                let barrier = self.jump_targets.len();
                let pre_breaks: Vec<usize> = self
                    .jump_targets
                    .iter()
                    .map(|t| t.break_states.len())
                    .collect();
                let pre_continues: Vec<usize> = self
                    .jump_targets
                    .iter()
                    .map(|t| t.continue_states.len())
                    .collect();
                if finally_block.is_some() {
                    self.finally_frames.push(Vec::new());
                }
                self.push_scope();
                let mut resource_state = before.clone();
                for resource in resources {
                    match resource {
                        TryResource::Decl(decl) => {
                            self.eval_resource_decl(decl, &mut resource_state);
                        }
                        TryResource::VarRef(ident) => {
                            self.check_ident_read(ident, &resource_state);
                        }
                    }
                }
                let try_normal = self.eval_block(block, resource_state.clone());
                self.pop_scope();
                let mut normal_inputs = Vec::new();
                if let Some(n) = try_normal {
                    normal_inputs.push(n);
                }
                for catch in catches {
                    self.push_scope();
                    if let Some(name) = &catch.param.name {
                        let id =
                            self.alloc_local(&name.name, name.span(), false, false, VarKind::Param);
                        self.declare_in_scope(&name.name, id);
                        let mut st = before.clone();
                        st.assign(id);
                        let catch_state = self.eval_block_inner(&catch.block, st);
                        self.pop_scope();
                        if let Some(n) = catch_state {
                            normal_inputs.push(n);
                        }
                        continue;
                    }
                    let catch_state = self.eval_block_inner(&catch.block, before.clone());
                    self.pop_scope();
                    if let Some(n) = catch_state {
                        normal_inputs.push(n);
                    }
                }
                let normal_input = FlowState::intersect_all(normal_inputs);
                if let Some((_, finally_block)) = finally_block {
                    let pending = self.finally_frames.pop().unwrap_or_default();
                    self.after_finally(
                        finally_block,
                        barrier,
                        &pre_breaks,
                        &pre_continues,
                        &pending,
                        normal_input,
                        before,
                    )
                } else {
                    normal_input
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Expressions

    fn eval_expr(&mut self, expr: &Expr, state: &mut FlowState) -> Option<FlowState> {
        match expr {
            Expr::Literal(_) | Expr::This(_) | Expr::Super(_) | Expr::ClassLit { .. } => {
                Some(state.clone())
            }
            Expr::Ident(ident) => {
                self.check_ident_read(ident, state);
                Some(state.clone())
            }
            Expr::Paren { expr, .. } => self.eval_expr(expr, state),
            Expr::FieldAccess(access) => {
                if matches!(access.field.name.as_str(), "this" | "super") {
                    return Some(state.clone());
                }
                if let Some(updated) = self.eval_expr(&access.target, state) {
                    *state = updated;
                }
                if matches!(access.target.as_ref(), Expr::This(_)) {
                    if let Some(field) = self.resolve_field_in_current(&access.field.name) {
                        self.check_read_field(&field, access.field.span(), state);
                    }
                }
                Some(state.clone())
            }
            Expr::MethodCall(call) => {
                if let Some(receiver) = &call.receiver {
                    match self.eval_expr(receiver, state) {
                        Some(n) => *state = n,
                        None => {}
                    }
                }
                for arg in &call.args {
                    match self.eval_expr(arg, state) {
                        Some(n) => *state = n,
                        None => {}
                    }
                }
                Some(state.clone())
            }
            Expr::ArrayAccess(access) => {
                if let Some(n) = self.eval_expr(&access.array, state) {
                    *state = n;
                }
                if let Some(n) = self.eval_expr(&access.index, state) {
                    *state = n;
                }
                Some(state.clone())
            }
            Expr::MethodRef(method_ref) => {
                if let java_lang::ast::MethodRefTarget::Expr(target) = &method_ref.target {
                    if let Some(n) = self.eval_expr(target, state) {
                        *state = n;
                    }
                }
                Some(state.clone())
            }
            Expr::ArrayNew(array) => {
                for dim in &array.dim_exprs {
                    if let Some(n) = self.eval_expr(&dim.expr, state) {
                        *state = n;
                    }
                }
                if let Some(init) = &array.initializer {
                    for element in &init.elements {
                        if let Some(n) = self.eval_expr(element, state) {
                            *state = n;
                        }
                    }
                }
                Some(state.clone())
            }
            Expr::Cast(cast) => self.eval_expr(&cast.expr, state),
            Expr::Binary(binary) => match binary.op.op {
                BinOp::LAnd | BinOp::LOr => {
                    let result = self.eval_cond(expr, state.clone());
                    let mut exits = Vec::new();
                    if let Some(t) = result.true_state {
                        exits.push(t);
                    }
                    if let Some(f) = result.false_state {
                        exits.push(f);
                    }
                    FlowState::intersect_all(exits)
                }
                _ => {
                    if let Some(n) = self.eval_expr(&binary.left, state) {
                        *state = n;
                    }
                    if let Some(n) = self.eval_expr(&binary.right, state) {
                        *state = n;
                    }
                    Some(state.clone())
                }
            },
            Expr::Unary(unary) => match unary.op {
                UnaryOp::PreInc | UnaryOp::PreDec | UnaryOp::PostInc | UnaryOp::PostDec => {
                    if let Expr::Ident(ident) = unary.expr.as_ref() {
                        self.check_ident_read(ident, state);
                        self.assign_ident_target(ident, state);
                        Some(state.clone())
                    } else {
                        self.eval_expr(&unary.expr, state)
                    }
                }
                UnaryOp::Not => {
                    let result = self.eval_cond(expr, state.clone());
                    let mut exits = Vec::new();
                    if let Some(t) = result.true_state {
                        exits.push(t);
                    }
                    if let Some(f) = result.false_state {
                        exits.push(f);
                    }
                    FlowState::intersect_all(exits)
                }
                _ => self.eval_expr(&unary.expr, state),
            },
            Expr::Instanceof(instanceof) => {
                if let Some(n) = self.eval_expr(&instanceof.expr, state) {
                    *state = n;
                }
                if let InstanceofPattern::Pattern(pattern) = &instanceof.pattern {
                    self.bind_pattern(pattern, state);
                }
                Some(state.clone())
            }
            Expr::Assign(assign) => self.eval_assign(assign, state),
            Expr::Conditional(conditional) => {
                let cond = self.eval_cond(&conditional.cond, state.clone());
                let constant = self.bool_const(&conditional.cond);
                let mut then_state = if constant == Some(false) {
                    None
                } else {
                    cond.true_state.clone()
                };
                let mut else_state = if constant == Some(true) {
                    None
                } else {
                    cond.false_state.clone()
                };
                let then_out = then_state
                    .take()
                    .and_then(|mut s| self.eval_expr(&conditional.then_expr, &mut s));
                let else_out = else_state
                    .take()
                    .and_then(|mut s| self.eval_expr(&conditional.else_expr, &mut s));
                match constant {
                    Some(true) => then_out,
                    Some(false) => else_out,
                    None => {
                        FlowState::intersect_all(then_out.into_iter().chain(else_out).collect())
                    }
                }
            }
            Expr::Lambda(lambda) => {
                self.eval_lambda(lambda, state);
                Some(state.clone())
            }
            Expr::Switch(switch_expr) => self.eval_switch_expr(switch_expr, state.clone()),
            Expr::NewClass(new_class) => {
                for arg in &new_class.args {
                    if let Some(n) = self.eval_expr(arg, state) {
                        *state = n;
                    }
                }
                if let Some(body) = &new_class.body {
                    self.analyze_anonymous_body(body, "<anonymous>", Some(state.clone()));
                }
                Some(state.clone())
            }
            Expr::ArrayInit(init) => {
                for element in &init.elements {
                    if let Some(n) = self.eval_expr(element, state) {
                        *state = n;
                    }
                }
                Some(state.clone())
            }
        }
    }

    fn assign_ident_target(&mut self, ident: &java_lang::Ident, state: &mut FlowState) {
        let offset = ident.span().start();
        if let Some(id) = self.resolve_local_where(&ident.name, offset, true) {
            self.assign_local(id, ident.span(), state);
            return;
        }
        if let Some(field) = self.resolve_field_current(&ident.name) {
            self.assign_field(&field, ident.span(), state);
            return;
        }
        if let Some(id) = self.resolve_local_where(&ident.name, offset, false) {
            self.assign_local(id, ident.span(), state);
            return;
        }
        if let Some(field) = self.resolve_field_outer(&ident.name) {
            self.assign_field(&field, ident.span(), state);
        }
    }

    fn eval_assign(
        &mut self,
        assign: &java_lang::ast::AssignExpr,
        state: &mut FlowState,
    ) -> Option<FlowState> {
        let simple = matches!(assign.op.op, AssignOp::Assign);
        match &assign.target {
            AssignTarget::Ident(ident) => {
                if !simple {
                    self.check_ident_read(ident, state);
                }
                if let Some(n) = self.eval_expr(&assign.value, state) {
                    *state = n;
                }
                if simple {
                    self.assign_ident_target(ident, state);
                } else {
                    self.assign_ident_target(ident, state);
                }
                Some(state.clone())
            }
            AssignTarget::FieldAccess(access) => {
                let is_this = matches!(access.target.as_ref(), Expr::This(_));
                if !matches!(access.field.name.as_str(), "this" | "super") {
                    if let Some(n) = self.eval_expr(&access.target, state) {
                        *state = n;
                    }
                }
                if !simple {
                    if matches!(access.target.as_ref(), Expr::This(_))
                        && let Some(field) = self.resolve_field_in_current(&access.field.name)
                    {
                        self.check_read_field(&field, access.field.span(), state);
                    }
                }
                if let Some(n) = self.eval_expr(&assign.value, state) {
                    *state = n;
                }
                if is_this {
                    if let Some(field) = self.resolve_field_in_current(&access.field.name) {
                        self.assign_field(&field, access.field.span(), state);
                    }
                } else if !matches!(access.target.as_ref(), Expr::Super(_)) {
                    if let Expr::Ident(type_ident) = access.target.as_ref()
                        && self
                            .resolve_local_any(&type_ident.name, type_ident.span().start())
                            .is_none()
                        && self.resolve_field(&type_ident.name).is_none()
                        && self
                            .type_final_fields
                            .get(&type_ident.name)
                            .is_some_and(|fields| fields.contains(&access.field.name))
                    {
                        self.emit_final_assignment(
                            access.field.span(),
                            &access.field.name,
                            false,
                            true,
                        );
                    }
                }
                Some(state.clone())
            }
            AssignTarget::ArrayAccess(access) => {
                if let Some(n) = self.eval_expr(&access.array, state) {
                    *state = n;
                }
                if let Some(n) = self.eval_expr(&access.index, state) {
                    *state = n;
                }
                if let Some(n) = self.eval_expr(&assign.value, state) {
                    *state = n;
                }
                Some(state.clone())
            }
        }
    }

    fn eval_lambda(&mut self, lambda: &java_lang::ast::LambdaExpr, outer_state: &FlowState) {
        let saved_member = self.current_member;
        let saved_returns = std::mem::take(&mut self.return_targets);
        let saved_finally = std::mem::take(&mut self.finally_frames);
        let saved_jumps = std::mem::take(&mut self.jump_targets);
        let saved_yields = std::mem::take(&mut self.yield_targets);
        let saved_loop_depth = self.loop_depth;
        let saved_patterns = self.pattern_vars.len();
        self.loop_depth = 0;
        self.return_targets.push(ReturnTarget {
            constructor_blank: None,
        });
        self.push_scope();
        let mut state = outer_state.clone();
        match &lambda.params {
            LambdaParams::Single(name) => {
                if let java_lang::ast::LambdaParamName::Named(ident) = name {
                    let id =
                        self.alloc_local(&ident.name, ident.span(), false, false, VarKind::Param);
                    self.declare_in_scope(&ident.name, id);
                    state.assign(id);
                }
            }
            LambdaParams::IdentList { idents, .. } => {
                for name in idents {
                    if let java_lang::ast::LambdaParamName::Named(ident) = name {
                        let id = self.alloc_local(
                            &ident.name,
                            ident.span(),
                            false,
                            false,
                            VarKind::Param,
                        );
                        self.declare_in_scope(&ident.name, id);
                        state.assign(id);
                    }
                }
            }
            LambdaParams::List { params, .. } => {
                for param in params {
                    if let java_lang::ast::LambdaParamName::Named(ident) = &param.name {
                        let is_final = param
                            .modifiers
                            .iter()
                            .any(|m| matches!(m, java_lang::ast::Modifier::Final(_)));
                        let id = self.alloc_local(
                            &ident.name,
                            ident.span(),
                            is_final,
                            false,
                            VarKind::Param,
                        );
                        self.declare_in_scope(&ident.name, id);
                        state.assign(id);
                    }
                }
            }
        }
        match &lambda.body {
            LambdaBody::Expr(expr) => {
                let _ = self.eval_expr(expr, &mut state);
            }
            LambdaBody::Block(block) => {
                let _ = self.eval_block_inner(block, state);
            }
        }
        self.pattern_vars.truncate(saved_patterns);
        self.pop_scope();
        self.current_member = saved_member;
        self.return_targets = saved_returns;
        self.finally_frames = saved_finally;
        self.jump_targets = saved_jumps;
        self.yield_targets = saved_yields;
        self.loop_depth = saved_loop_depth;
    }

    fn eval_switch_expr(
        &mut self,
        switch_expr: &java_lang::ast::SwitchExpr,
        state: FlowState,
    ) -> Option<FlowState> {
        let mut base = state;
        if let Some(n) = self.eval_expr(&switch_expr.selector, &mut base) {
            base = n;
        }
        self.push_scope();
        self.yield_targets.push(Vec::new());
        let mut has_default = false;
        let mut has_pattern = false;
        let mut exits: Vec<FlowState> = Vec::new();
        let mut colon_fallthrough: Option<FlowState> = None;
        for arm in &switch_expr.cases {
            match arm {
                SwitchArm::Expr(case, _, body) => {
                    let mut entry = base.clone();
                    let _ = self.visit_switch_case_label(
                        case,
                        &mut entry,
                        &mut has_default,
                        &mut has_pattern,
                    );
                    if let Some(out) = self.eval_expr(body, &mut entry) {
                        exits.push(out);
                    }
                    colon_fallthrough = None;
                }
                SwitchArm::Block(case, _, block) => {
                    let mut entry = base.clone();
                    let _ = self.visit_switch_case_label(
                        case,
                        &mut entry,
                        &mut has_default,
                        &mut has_pattern,
                    );
                    let _ = self.eval_block(block, entry);
                    colon_fallthrough = None;
                }
                SwitchArm::Throw(case, _, body) => {
                    let mut entry = base.clone();
                    let _ = self.visit_switch_case_label(
                        case,
                        &mut entry,
                        &mut has_default,
                        &mut has_pattern,
                    );
                    let _ = self.eval_expr(body, &mut entry);
                    colon_fallthrough = None;
                }
                SwitchArm::Colon(case, stmts) => {
                    let mut direct = base.clone();
                    let _ = self.visit_switch_case_label(
                        case,
                        &mut direct,
                        &mut has_default,
                        &mut has_pattern,
                    );
                    let entry = if let Some(fall) = colon_fallthrough.take() {
                        let mut merged = direct;
                        merged.intersect_with(&fall);
                        Some(merged)
                    } else {
                        Some(direct)
                    };
                    if let Some(entry) = entry {
                        colon_fallthrough = self.eval_stmts(stmts, entry);
                    }
                }
            }
        }
        let yields = self.yield_targets.pop().unwrap_or_default();
        exits.extend(yields);
        if !has_default && !has_pattern {
            exits.push(base);
        }
        self.pop_scope();
        FlowState::intersect_all(exits)
    }

    fn eval_cond(&mut self, expr: &Expr, state: FlowState) -> CondResult {
        let constant = self.bool_const(expr);
        match expr {
            Expr::Paren { expr, .. } => self.eval_cond(expr, state),
            Expr::Literal(_) | Expr::Ident(_) | Expr::FieldAccess(_) => {
                let mut next = state;
                let _ = self.eval_expr(expr, &mut next);
                let true_state = if constant == Some(false) {
                    None
                } else {
                    Some(next.clone())
                };
                let false_state = if constant == Some(true) {
                    None
                } else {
                    Some(next.clone())
                };
                CondResult {
                    true_state,
                    false_state,
                    base_state: Some(next),
                }
            }
            Expr::Unary(unary) if matches!(unary.op, UnaryOp::Not) => {
                let inner = self.eval_cond(&unary.expr, state);
                CondResult {
                    true_state: inner.false_state,
                    false_state: inner.true_state,
                    base_state: inner.base_state,
                }
            }
            Expr::Binary(binary) if matches!(binary.op.op, BinOp::LAnd) => {
                let left = self.eval_cond(&binary.left, state.clone());
                let base_state = left.base_state.clone();
                let false_from_left = left.false_state.clone();
                let (right_true, right_false) = match left.true_state.clone() {
                    Some(left_true) => {
                        let right = self.eval_cond(&binary.right, left_true);
                        (right.true_state, right.false_state)
                    }
                    None => (None, None),
                };
                let mut false_exits = Vec::new();
                if let Some(f) = false_from_left {
                    false_exits.push(f);
                }
                if let Some(f) = right_false {
                    false_exits.push(f);
                }
                CondResult {
                    true_state: right_true,
                    false_state: FlowState::intersect_all(false_exits),
                    base_state,
                }
            }
            Expr::Binary(binary) if matches!(binary.op.op, BinOp::LOr) => {
                let left = self.eval_cond(&binary.left, state.clone());
                let base_state = left.base_state.clone();
                let true_from_left = left.true_state.clone();
                let (right_true, right_false) = match left.false_state.clone() {
                    Some(left_false) => {
                        let right = self.eval_cond(&binary.right, left_false);
                        (right.true_state, right.false_state)
                    }
                    None => (None, None),
                };
                let mut true_exits = Vec::new();
                if let Some(t) = true_from_left {
                    true_exits.push(t);
                }
                if let Some(t) = right_true {
                    true_exits.push(t);
                }
                CondResult {
                    true_state: FlowState::intersect_all(true_exits),
                    false_state: right_false,
                    base_state,
                }
            }
            Expr::Conditional(conditional) => {
                let cond = self.eval_cond(&conditional.cond, state);
                let (then_true, then_false) = match cond.true_state.clone() {
                    Some(input) => {
                        let r = self.eval_cond(&conditional.then_expr, input);
                        (r.true_state, r.false_state)
                    }
                    None => (None, None),
                };
                let (else_true, else_false) = match cond.false_state.clone() {
                    Some(input) => {
                        let r = self.eval_cond(&conditional.else_expr, input);
                        (r.true_state, r.false_state)
                    }
                    None => (None, None),
                };
                match constant {
                    Some(true) => CondResult {
                        true_state: then_true,
                        false_state: then_false,
                        base_state: cond.base_state,
                    },
                    Some(false) => CondResult {
                        true_state: else_true,
                        false_state: else_false,
                        base_state: cond.base_state,
                    },
                    None => CondResult {
                        true_state: FlowState::intersect_all(
                            then_true.into_iter().chain(else_true).collect(),
                        ),
                        false_state: FlowState::intersect_all(
                            then_false.into_iter().chain(else_false).collect(),
                        ),
                        base_state: cond.base_state,
                    },
                }
            }
            Expr::Instanceof(instanceof) => {
                let mut next = state;
                let _ = self.eval_expr(&instanceof.expr, &mut next);
                if let InstanceofPattern::Pattern(pattern) = &instanceof.pattern {
                    self.bind_pattern(pattern, &mut next);
                }
                CondResult {
                    true_state: Some(next.clone()),
                    false_state: Some(next.clone()),
                    base_state: Some(next),
                }
            }
            _ => {
                let mut next = state;
                let updated = self.eval_expr(expr, &mut next);
                let base = Some(next.clone());
                let reachable = updated.is_some();
                let true_state = if constant == Some(false) || !reachable {
                    if constant == Some(false) {
                        None
                    } else {
                        base.clone()
                    }
                } else {
                    Some(next.clone())
                };
                let false_state = if constant == Some(true) || !reachable {
                    if constant == Some(true) {
                        None
                    } else {
                        base.clone()
                    }
                } else {
                    Some(next)
                };
                CondResult {
                    true_state,
                    false_state,
                    base_state: base,
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
struct CondResult {
    true_state: Option<FlowState>,
    false_state: Option<FlowState>,
    base_state: Option<FlowState>,
}

fn collect_class_final_fields(
    decls: &[ClassBodyDecl],
    interface_like: bool,
    out: &mut HashSet<String>,
) {
    for member in decls {
        match member {
            ClassBodyDecl::Field(field) => {
                let is_final = interface_like
                    || field
                        .modifiers
                        .iter()
                        .any(|m| matches!(m, java_lang::ast::Modifier::Final(_)));
                if is_final {
                    for declarator in &field.declarators {
                        if let Some(name) = &declarator.name {
                            out.insert(name.name.clone());
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn collect_type_final_fields(decl: &TypeDecl, out: &mut HashMap<String, HashSet<String>>) {
    match decl {
        TypeDecl::Class(class) => {
            let mut fields = HashSet::new();
            collect_class_final_fields(&class.body.declarations, false, &mut fields);
            out.insert(class.name.name.clone(), fields);
            for member in &class.body.declarations {
                match member {
                    ClassBodyDecl::Class(inner) => {
                        collect_type_final_fields(&TypeDecl::Class(inner.clone()), out)
                    }
                    ClassBodyDecl::Interface(inner) => {
                        collect_type_final_fields(&TypeDecl::Interface(inner.clone()), out)
                    }
                    ClassBodyDecl::Enum(inner) => {
                        collect_type_final_fields(&TypeDecl::Enum(inner.clone()), out)
                    }
                    ClassBodyDecl::Record(inner) => {
                        collect_type_final_fields(&TypeDecl::Record(inner.clone()), out)
                    }
                    ClassBodyDecl::AnnotationType(inner) => {
                        collect_type_final_fields(&TypeDecl::AnnotationType(inner.clone()), out)
                    }
                    _ => {}
                }
            }
        }
        TypeDecl::Interface(interface) => {
            let mut fields = HashSet::new();
            let mut decls = Vec::new();
            for member in &interface.body.members {
                match member {
                    InterfaceMemberDecl::Field(field) => {
                        decls.push(ClassBodyDecl::Field(field.clone()))
                    }
                    InterfaceMemberDecl::Class(c) => decls.push(ClassBodyDecl::Class(c.clone())),
                    InterfaceMemberDecl::Interface(i) => {
                        decls.push(ClassBodyDecl::Interface(i.clone()))
                    }
                    InterfaceMemberDecl::Enum(e) => decls.push(ClassBodyDecl::Enum(e.clone())),
                    InterfaceMemberDecl::Record(r) => decls.push(ClassBodyDecl::Record(r.clone())),
                    InterfaceMemberDecl::AnnotationInterface(a) => {
                        decls.push(ClassBodyDecl::AnnotationType(a.clone()))
                    }
                    _ => {}
                }
            }
            collect_class_final_fields(&decls, true, &mut fields);
            out.insert(interface.name.name.clone(), fields);
            for decl in &decls {
                match decl {
                    ClassBodyDecl::Class(inner) => {
                        collect_type_final_fields(&TypeDecl::Class(inner.clone()), out)
                    }
                    ClassBodyDecl::Interface(inner) => {
                        collect_type_final_fields(&TypeDecl::Interface(inner.clone()), out)
                    }
                    ClassBodyDecl::Enum(inner) => {
                        collect_type_final_fields(&TypeDecl::Enum(inner.clone()), out)
                    }
                    ClassBodyDecl::Record(inner) => {
                        collect_type_final_fields(&TypeDecl::Record(inner.clone()), out)
                    }
                    ClassBodyDecl::AnnotationType(inner) => {
                        collect_type_final_fields(&TypeDecl::AnnotationType(inner.clone()), out)
                    }
                    _ => {}
                }
            }
        }
        TypeDecl::Enum(enum_decl) => {
            let mut fields = HashSet::new();
            for constant in &enum_decl.body.constants {
                fields.insert(constant.name.name.clone());
            }
            collect_class_final_fields(&enum_decl.body.members, false, &mut fields);
            out.insert(enum_decl.name.name.clone(), fields);
            for member in &enum_decl.body.members {
                match member {
                    ClassBodyDecl::Class(inner) => {
                        collect_type_final_fields(&TypeDecl::Class(inner.clone()), out)
                    }
                    ClassBodyDecl::Interface(inner) => {
                        collect_type_final_fields(&TypeDecl::Interface(inner.clone()), out)
                    }
                    ClassBodyDecl::Enum(inner) => {
                        collect_type_final_fields(&TypeDecl::Enum(inner.clone()), out)
                    }
                    ClassBodyDecl::Record(inner) => {
                        collect_type_final_fields(&TypeDecl::Record(inner.clone()), out)
                    }
                    ClassBodyDecl::AnnotationType(inner) => {
                        collect_type_final_fields(&TypeDecl::AnnotationType(inner.clone()), out)
                    }
                    _ => {}
                }
            }
        }
        TypeDecl::Record(record) => {
            let mut fields = HashSet::new();
            for component in &record.components.components {
                match component {
                    java_lang::ast::RecordComponent::Normal { name, .. }
                    | java_lang::ast::RecordComponent::VarArgs { name, .. } => {
                        fields.insert(name.name.clone());
                    }
                }
            }
            let mut decls = Vec::new();
            for member in &record.body.members {
                match member {
                    RecordBodyDecl::Field(field) => decls.push(ClassBodyDecl::Field(field.clone())),
                    RecordBodyDecl::Class(c) => decls.push(ClassBodyDecl::Class(c.clone())),
                    RecordBodyDecl::Interface(i) => decls.push(ClassBodyDecl::Interface(i.clone())),
                    RecordBodyDecl::Enum(e) => decls.push(ClassBodyDecl::Enum(e.clone())),
                    RecordBodyDecl::Record(r) => decls.push(ClassBodyDecl::Record(r.clone())),
                    _ => {}
                }
            }
            collect_class_final_fields(&decls, false, &mut fields);
            out.insert(record.name.name.clone(), fields);
        }
        TypeDecl::AnnotationType(annotation) => {
            let mut fields = HashSet::new();
            let mut decls = Vec::new();
            for member in &annotation.body.members {
                match member {
                    AnnotationInterfaceMember::Field(field) => {
                        decls.push(ClassBodyDecl::Field(field.clone()))
                    }
                    AnnotationInterfaceMember::Class(c) => {
                        decls.push(ClassBodyDecl::Class(c.clone()))
                    }
                    AnnotationInterfaceMember::Interface(i) => {
                        decls.push(ClassBodyDecl::Interface(i.clone()))
                    }
                    AnnotationInterfaceMember::Enum(e) => {
                        decls.push(ClassBodyDecl::Enum(e.clone()))
                    }
                    AnnotationInterfaceMember::Record(r) => {
                        decls.push(ClassBodyDecl::Record(r.clone()))
                    }
                    AnnotationInterfaceMember::AnnotationInterface(a) => {
                        decls.push(ClassBodyDecl::AnnotationType(a.clone()))
                    }
                    _ => {}
                }
            }
            collect_class_final_fields(&decls, true, &mut fields);
            out.insert(annotation.name.name.clone(), fields);
        }
        TypeDecl::Empty(_) => {}
    }
}

fn formal_param(param: &FormalParameter) -> Option<(&java_lang::Ident, bool)> {
    match param {
        FormalParameter::Normal {
            modifiers,
            name: Some(name),
            ..
        }
        | FormalParameter::VarArgs {
            modifiers,
            name: Some(name),
            ..
        } => Some((
            name,
            modifiers
                .iter()
                .any(|m| matches!(m, java_lang::ast::Modifier::Final(_))),
        )),
        _ => None,
    }
}

fn field_blank(vars: &[VarInfo], id: VarId) -> bool {
    vars.get(id.0).is_some_and(|v| v.blank_final)
}

#[cfg(test)]
mod tests {

    fn flow_codes(src: &str) -> Vec<(String, String)> {
        crate::builtins::builtins();
        let (model, _) = crate::model::with_flow_analysis(|| {
            crate::model::with_builtin_fallback(|| {
                crate::model::SemanticModel::parse_with_error_analyzed(src)
            })
        });
        model
            .expect("model")
            .flow_issues
            .iter()
            .map(|issue| (issue.code.to_owned(), issue.name.clone()))
            .collect()
    }

    #[test]
    fn reports_locals_and_final_variables() {
        let issues = flow_codes(
            "class A { void f(boolean b) { int x; int y = x; final int z; if (b) z = 1; z = 2; final int w; for (int i = 0; i < 2; i++) w = i; } }",
        );
        assert!(
            issues.contains(&("not-initialized".into(), "x".into())),
            "{issues:?}"
        );
        assert!(
            issues.iter().any(|(c, n)| c == "assign-final" && n == "z"),
            "{issues:?}"
        );
        assert!(
            issues.iter().any(|(c, n)| c == "assign-final" && n == "w"),
            "{issues:?}"
        );
    }

    #[test]
    fn handles_constant_conditions_boolean_operators_and_switch() {
        let issues = flow_codes(
            "class A { static final boolean F = false; void f(boolean b, int n) { int a; if (F) System.out.println(a); int c; if (b && (c = 1) > 0) { } System.out.println(c); int d; switch (n) { case 1 -> d = 1; default -> d = 2; } System.out.println(d); int e; int r = switch (n) { case 1 -> { e = 1; yield 1; } default -> 2; }; System.out.println(e + r); } }",
        );
        assert!(
            !issues.iter().any(|(_, n)| n == "a"),
            "constant-false branch is unreachable: {issues:?}"
        );
        assert_eq!(
            issues
                .iter()
                .filter(|(c, n)| c == "not-initialized" && (n == "c" || n == "e"))
                .count(),
            2,
            "{issues:?}"
        );
        assert!(!issues.iter().any(|(_, n)| n == "d"), "{issues:?}");
    }

    #[test]
    fn handles_try_finally_and_resources() {
        let issues = flow_codes(
            "class A { void f() throws Exception { int x; try { x = 1; } finally { System.out.println(x); } int y; label: { try { break label; } finally { y = 1; } } System.out.println(y); int z; try (AutoCloseable c = null) { z = 1; } catch (Exception e) { } System.out.println(z); } }",
        );
        assert!(
            issues
                .iter()
                .any(|(c, n)| c == "not-initialized" && n == "x"),
            "{issues:?}"
        );
        assert!(
            issues
                .iter()
                .any(|(c, n)| c == "not-initialized" && n == "z"),
            "{issues:?}"
        );
        assert!(!issues.iter().any(|(_, n)| n == "y"), "{issues:?}");
    }

    #[test]
    fn handles_blank_finals_and_records() {
        let issues = flow_codes(
            "class A { final int f; A() { } } interface I { int X = 1; } class B { void g() { I.X = 2; } } record R(int x) { R { this.x = 1; } } record Q(int x) { Q(int x) { } }",
        );
        assert!(
            issues
                .iter()
                .any(|(c, n)| c == "not-initialized" && n == "f"),
            "{issues:?}"
        );
        assert!(
            issues.iter().any(|(c, n)| c == "assign-final" && n == "X"),
            "{issues:?}"
        );
        assert!(
            issues.iter().any(|(c, n)| c == "assign-final" && n == "x"),
            "{issues:?}"
        );
        assert!(
            issues
                .iter()
                .any(|(c, n)| c == "not-initialized" && n == "x"),
            "{issues:?}"
        );
    }

    #[test]
    fn handles_lambdas_local_classes_and_patterns() {
        let issues = flow_codes(
            "class A { void f(Object o) { int x; Runnable r = () -> System.out.println(x); class L { void m() { System.out.println(x); } } x = 1; if (o instanceof String s) { System.out.println(s); } int y; if (o instanceof String t && (y = 1) > 0) { } System.out.println(y); } }",
        );
        assert_eq!(
            issues
                .iter()
                .filter(|(c, n)| c == "not-initialized" && (n == "x" || n == "y"))
                .count(),
            3,
            "{issues:?}"
        );
    }

    #[test]
    fn accepts_valid_definite_assignment_patterns() {
        let issues = flow_codes(
            "class A { static final boolean F = false; final int f; A() { try { return; } finally { f = 1; } } void g(boolean b) { int x; while (true) { if (b) { x = 1; continue; } x = 2; break; } System.out.println(x); int y; if (true) y = 1; System.out.println(y); final int z; for (;;) { z = 1; break; } System.out.println(z); int q; label: { try { break label; } finally { q = 1; } } System.out.println(q); switch (b ? 1 : 2) { case 1 -> { } default -> { } } } }",
        );
        assert!(issues.is_empty(), "{issues:?}");
    }
}
