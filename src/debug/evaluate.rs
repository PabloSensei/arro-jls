//! Expression evaluation over JDWP: parsing with the resilient Java parser and
//! interpreting the AST against the values of a stopped frame.

#![allow(
    clippy::collapsible_if,
    clippy::collapsible_match,
    clippy::too_many_arguments,
    clippy::if_same_then_else,
    clippy::manual_inspect,
    clippy::manual_is_multiple_of,
    clippy::manual_strip,
    clippy::manual_unwrap_or_default,
    clippy::map_identity,
    clippy::match_like_matches_macro,
    clippy::needless_question_mark,
    clippy::needless_return,
    clippy::single_match,
    clippy::useless_conversion,
    clippy::useless_format,
    clippy::wrong_self_convention,
    clippy::bool_comparison,
    clippy::drain_collect,
    clippy::identity_op,
    clippy::io_other_error
)]
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use java_lang::ast::{
    AssignOp, AssignTarget, BinOp, Block, CompilationUnit, Expr, ImportDecl, InstanceofPattern,
    Lit, Pattern, Stmt, Type, UnaryOp,
};

use super::oracle::{CallInfo, FieldInfo, Oracle};
use super::protocol::Value as JValue;
use super::session::{FrameRef, JdwpMethod, Session, descriptor_tag, jvm_type_to_name};
use super::sources::class_name_of_signature;

const EXPR_PREFIX: &str = "class __ArroEval__ { void __m__() { Object __v__ = ";
const EXPR_SUFFIX: &str = "; } }";
const STMT_PREFIX: &str = "class __ArroEval__ { void __m__() { ";
const STMT_SUFFIX: &str = " } }";

pub(super) const EVAL_TIMEOUT: Duration = Duration::from_secs(8);

pub(crate) mod lambda;
pub(crate) use lambda::LambdaCache;

#[derive(Clone, Debug, Default)]
pub struct EvalContext {
    pub package: String,
    pub single_imports: HashMap<String, String>,
    pub wildcard_imports: Vec<String>,
    pub static_single: Vec<(String, String)>,
    pub static_wildcards: Vec<String>,
}

impl EvalContext {
    fn build(source: Option<PathBuf>) -> Self {
        let mut ctx = Self::default();
        let Some(path) = source else {
            return ctx;
        };
        let Ok(text) = std::fs::read_to_string(path) else {
            return ctx;
        };
        let Some(parsed) = crate::resilient::parse_repaired(&text) else {
            return ctx;
        };
        let unit = parsed.unit;
        ctx.package = unit
            .package()
            .map(|pkg| path_text(&pkg.name))
            .unwrap_or_default();
        for import in &unit.imports {
            match import {
                ImportDecl::SingleType { path, .. } => {
                    let full = path_text(path);
                    if let Some(simple) = full.rsplit('.').next() {
                        ctx.single_imports.insert(simple.to_owned(), full);
                    }
                }
                ImportDecl::TypeOnDemand { path, .. } => {
                    ctx.wildcard_imports.push(path_text(path));
                }
                ImportDecl::SingleStatic { path, member, .. } => {
                    ctx.static_single
                        .push((path_text(path), member.name.clone()));
                }
                ImportDecl::StaticOnDemand { path, .. } => {
                    ctx.static_wildcards.push(path_text(path));
                }
                _ => {}
            }
        }
        ctx
    }
}

fn path_text(path: &java_lang::ast::Path) -> String {
    path.segments
        .iter()
        .map(|segment| segment.ident.name.as_str())
        .collect::<Vec<_>>()
        .join(".")
}

#[derive(Clone, Debug)]
enum Resolved {
    Value(JValue),
    Type(TypeRef),
}

#[derive(Clone, Debug)]
struct TypeRef {
    name: String,
    descriptor: String,
    id: Option<u64>,
    tag: u8,
}

enum LValue {
    Slot {
        slot: i32,
        descriptor: String,
    },
    Field {
        object: Option<u64>,
        class_id: u64,
        field_id: u64,
        descriptor: String,
    },
    Array {
        array_id: u64,
        index: i32,
        element_descriptor: String,
    },
    Pattern {
        name: String,
    },
}

struct Env<'a> {
    session: &'a mut Session,
    thread_id: u64,
    frame: FrameRef,
    ctx: EvalContext,
    locals: HashMap<String, (i32, String)>,
    virtuals: HashMap<String, (JValue, String)>,
    pattern_vars: HashMap<String, JValue>,
    oracle: Option<Arc<Oracle>>,
    local_values: Option<HashMap<i32, JValue>>,
    pub(super) expr_text: String,
    statement_text: Option<String>,
    statement_origin: usize,
    depth: u32,
}

impl Session {
    pub(crate) fn evaluate_text(
        &mut self,
        thread_id: u64,
        frame: &FrameRef,
        text: &str,
    ) -> Result<JValue, String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err("empty expression".to_owned());
        }
        let (expr, statements) = parse_eval_input_cached(self, trimmed)?;
        let ctx = self.cached_eval_context(frame.source.as_deref());
        let oracle = if expr.is_some() {
            self.oracle_cache
                .analyze_cached(frame.source.as_deref(), frame.line as i64, trimmed)
        } else {
            None
        };
        let mut env = Env::new(self, thread_id, frame.clone(), ctx);
        env.expr_text = trimmed.to_owned();
        env.oracle = oracle;
        if let Some(expr) = expr {
            let resolved = env.eval(&expr)?;
            match resolved {
                Resolved::Value(value) => Ok(value),
                Resolved::Type(_) => Err("the expression names a type, not a value".to_owned()),
            }
        } else if let Some(statements) = statements {
            env.statement_text = Some(trimmed.to_owned());
            env.statement_origin = STMT_PREFIX.len();
            let mut last = JValue::Void;
            for stmt in &statements {
                last = env.eval_statement(stmt)?;
            }
            Ok(last)
        } else {
            Err("cannot parse expression".to_owned())
        }
    }

    fn cached_eval_context(&mut self, source: Option<&std::path::Path>) -> EvalContext {
        let Some(path) = source else {
            return EvalContext::default();
        };
        let Ok(metadata) = std::fs::metadata(path) else {
            return EvalContext::default();
        };
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let length = metadata.len();
        if let Some((cached_modified, cached_length, context)) = self.eval_context_cache.get(path)
            && *cached_modified == modified
            && *cached_length == length
        {
            return context.clone();
        }
        let context = EvalContext::build(Some(path.to_path_buf()));
        if self.eval_context_cache.len() >= 16 {
            self.eval_context_cache.clear();
        }
        self.eval_context_cache
            .insert(path.to_path_buf(), (modified, length, context.clone()));
        context
    }

    pub(crate) fn eval_condition(
        &mut self,
        thread_id: u64,
        frame: &FrameRef,
        text: &str,
    ) -> Result<bool, String> {
        let value = self.evaluate_text(thread_id, frame, text)?;
        self.truthy(&value)
    }

    pub(crate) fn truthy(&mut self, value: &JValue) -> Result<bool, String> {
        match value {
            JValue::Bool(value) => Ok(*value),
            JValue::Obj { id, .. } => {
                let signature = self.object_signature(*id).unwrap_or_default();
                if signature == "Ljava/lang/Boolean;" {
                    let (_, type_id) = self
                        .object_type(*id)
                        .ok_or_else(|| "the condition is not a boolean".to_owned())?;
                    if let Some((field_id, _)) = self.find_field_in_hierarchy(type_id, "value") {
                        if let Ok(values) = self.get_object_fields(*id, &[field_id])
                            && let Some(JValue::Bool(value)) = values.first()
                        {
                            return Ok(*value);
                        }
                    }
                }
                Err("the condition is not a boolean".to_owned())
            }
            _ => Err("the condition is not a boolean".to_owned()),
        }
    }

    pub(crate) fn coerce_to_descriptor(
        &mut self,
        value: &JValue,
        descriptor: &str,
    ) -> Result<JValue, String> {
        let thread_id = self.active_thread().unwrap_or(0);
        let mut env = Env::new(
            self,
            thread_id,
            FrameRef {
                dap_id: 0,
                thread_id,
                frame_id: 0,
                depth: 0,
                class_id: 0,
                method_id: 0,
                index: 0,
                line: 0,
                method_name: String::new(),
                class_name: String::new(),
                source: None,
                source_ref: None,
                is_static: true,
            },
            EvalContext::default(),
        );
        env.convert_value(value, descriptor)
    }
}

impl<'a> Env<'a> {
    fn new(session: &'a mut Session, thread_id: u64, frame: FrameRef, ctx: EvalContext) -> Self {
        let mut locals = HashMap::new();
        if frame.class_id != 0
            && frame.method_id != 0
            && let Some((_, entries)) = session.variable_table(frame.class_id, frame.method_id)
        {
            for entry in entries {
                if entry.name == "this" || entry.name.is_empty() {
                    continue;
                }
                if entry.code_index <= frame.index
                    && (entry.length == 0 || frame.index < entry.code_index + entry.length)
                {
                    locals
                        .entry(entry.name)
                        .or_insert((entry.slot, entry.signature));
                }
            }
        }
        Self {
            session,
            thread_id,
            frame,
            ctx,
            locals,
            virtuals: HashMap::new(),
            pattern_vars: HashMap::new(),
            oracle: None,
            local_values: None,
            expr_text: String::new(),
            statement_text: None,
            statement_origin: 0,
            depth: 0,
        }
    }

    fn relative_span(&self, span: java_lang::Span) -> Option<usize> {
        span.start().checked_sub(EXPR_PREFIX.len())
    }

    fn oracle_call(&self, name_span: java_lang::Span) -> Option<CallInfo> {
        let rel = self.relative_span(name_span)?;
        self.oracle.as_ref()?.calls.get(&rel).cloned()
    }

    fn oracle_field(&self, name_span: java_lang::Span) -> Option<FieldInfo> {
        let rel = self.relative_span(name_span)?;
        self.oracle.as_ref()?.fields.get(&rel).cloned()
    }

    fn oracle_type_of(&self, span: java_lang::Span) -> Option<String> {
        let start = self.relative_span(span)?;
        let end = span.end().checked_sub(EXPR_PREFIX.len())?;
        self.oracle.as_ref()?.expr_types.get(&(start, end)).cloned()
    }

    fn oracle_type_for_expr(&mut self, span: java_lang::Span) -> Option<String> {
        if let Some(name) = self.oracle_type_of(span) {
            return Some(name);
        }
        let text = self.statement_text.as_deref()?;
        let start = span.start().checked_sub(self.statement_origin)?;
        let end = span.end().checked_sub(self.statement_origin)?;
        let snippet = text.get(start..end)?.trim();
        if snippet.is_empty() {
            return None;
        }
        let oracle = self.session.oracle_cache.analyze_cached(
            self.frame.source.as_deref(),
            self.frame.line as i64,
            snippet,
        )?;
        oracle.expr_types.get(&(0, snippet.len())).cloned()
    }

    fn read_oracle_field(
        &mut self,
        info: &FieldInfo,
        name: &str,
        target: Option<&JValue>,
    ) -> Result<JValue, String> {
        let owner_id = self
            .session
            .resolve_type_owner(&info.owner_key)
            .ok_or_else(|| format!("cannot resolve type '{}'", info.owner_key))?;
        let field_id = self
            .session
            .fields_of(owner_id)
            .and_then(|fields| fields.into_iter().find(|field| field.name == name))
            .map(|field| field.id)
            .or_else(|| {
                self.session
                    .find_field_in_hierarchy(owner_id, name)
                    .map(|(id, _)| id)
            })
            .ok_or_else(|| format!("cannot find field '{name}' in '{}'", info.owner_key))?;
        if info.is_static {
            let mut values = self
                .session
                .get_static_fields(owner_id, &[field_id])
                .map_err(|error| format!("cannot read field '{name}': {error}"))?;
            return Ok(values.pop().unwrap_or(JValue::Null));
        }
        if let Some(target) = target {
            let object_id = match target {
                JValue::Null => {
                    return Err(format!(
                        "java.lang.NullPointerException: Cannot read field '{name}' because the value is null"
                    ));
                }
                JValue::Obj { id, .. } => *id,
                other => {
                    return Err(format!(
                        "cannot read field '{name}' from a primitive value ({})",
                        format_value(self.session, other, None).0
                    ));
                }
            };
            let mut values = self
                .session
                .get_object_fields(object_id, &[field_id])
                .map_err(|error| format!("cannot read field '{name}': {error}"))?;
            return Ok(values.pop().unwrap_or(JValue::Null));
        }
        let Some(this) = self.frame_this() else {
            return Err("there is no 'this' for the field".to_owned());
        };
        let mut current_id = this
            .object_id()
            .ok_or_else(|| "there is no 'this' for the field".to_owned())?;
        let owner_sig = self.session.class_signature(owner_id).unwrap_or_default();
        for _ in 0..8 {
            let (_, current_type) = self
                .session
                .object_type(current_id)
                .ok_or_else(|| "the object type is unknown".to_owned())?;
            let current_sig = self
                .session
                .class_signature(current_type)
                .unwrap_or_default();
            if current_sig == owner_sig
                || self
                    .session
                    .is_assignable_signature(&current_sig, &owner_sig)
                    .unwrap_or(false)
            {
                let mut values = self
                    .session
                    .get_object_fields(current_id, &[field_id])
                    .map_err(|error| format!("cannot read field '{name}': {error}"))?;
                return Ok(values.pop().unwrap_or(JValue::Null));
            }
            let outer = self.session.fields_of(current_type).and_then(|fields| {
                fields
                    .into_iter()
                    .find(|field| !field.is_static() && field.signature == owner_sig)
            });
            let Some(outer) = outer else {
                break;
            };
            let mut values = self
                .session
                .get_object_fields(current_id, &[outer.id])
                .map_err(|error| format!("cannot read field '{name}': {error}"))?;
            let Some(JValue::Obj { id, .. }) = values.pop() else {
                return Err(format!(
                    "java.lang.NullPointerException: Cannot read field '{name}' because the enclosing instance is null"
                ));
            };
            current_id = id;
        }
        Err(format!(
            "cannot read field '{name}' of '{}'",
            info.owner_key
        ))
    }

    fn static_type_ref(&mut self, class_name: &str) -> Result<TypeRef, String> {
        let id = self
            .session
            .resolve_class(class_name)
            .or_else(|| {
                let mut current = class_name.to_owned();
                for _ in 0..6 {
                    if let Some((left, right)) = current.rsplit_once('.') {
                        current = format!("{left}${right}");
                        if let Some(id) = self.session.resolve_class(&current) {
                            return Some(id);
                        }
                    } else {
                        break;
                    }
                }
                None
            })
            .ok_or_else(|| format!("cannot resolve type '{class_name}'"))?;
        let descriptor = self
            .session
            .class_signature(id)
            .unwrap_or_else(|| format!("L{};", class_name.replace('.', "/")));
        Ok(TypeRef {
            name: class_name
                .rsplit('.')
                .next()
                .unwrap_or(class_name)
                .to_owned(),
            descriptor,
            id: Some(id),
            tag: self.session.class_tag(id),
        })
    }

    fn invoke_static_named(
        &mut self,
        class_name: &str,
        name: &str,
        args: Vec<JValue>,
    ) -> Result<JValue, String> {
        let type_ref = self.static_type_ref(class_name)?;
        let (value, _) = self.invoke_method(type_ref, true, name, args)?;
        Ok(value)
    }

    fn class_object_for_descriptor(&mut self, descriptor: &str) -> Result<JValue, String> {
        let wrapper = match descriptor {
            "V" => Some("java.lang.Void"),
            "Z" => Some("java.lang.Boolean"),
            "B" => Some("java.lang.Byte"),
            "C" => Some("java.lang.Character"),
            "S" => Some("java.lang.Short"),
            "I" => Some("java.lang.Integer"),
            "J" => Some("java.lang.Long"),
            "F" => Some("java.lang.Float"),
            "D" => Some("java.lang.Double"),
            _ => None,
        };
        if let Some(wrapper) = wrapper {
            let class_id = self
                .session
                .resolve_class(wrapper)
                .ok_or_else(|| format!("cannot resolve {wrapper}"))?;
            if let Some((field_id, _)) = self.session.find_field_in_hierarchy(class_id, "TYPE") {
                let mut values = self
                    .session
                    .get_static_fields(class_id, &[field_id])
                    .map_err(|error| format!("cannot read {wrapper}.TYPE: {error}"))?;
                if let Some(value) = values.pop() {
                    return Ok(value);
                }
            }
            return Err(format!("cannot read {wrapper}.TYPE"));
        }
        let class_id = self
            .session
            .resolve_class(descriptor)
            .or_else(|| {
                let dotted = descriptor
                    .strip_prefix('L')
                    .and_then(|d| d.strip_suffix(';'))
                    .map(|d| d.replace('/', "."));
                dotted.and_then(|name| self.session.resolve_type_owner(&name))
            })
            .ok_or_else(|| format!("cannot resolve class {descriptor}"))?;
        self.class_object_for(class_id)
    }

    fn invoke_super_handle(
        &mut self,
        owner_key: &str,
        name: &str,
        method: &JdwpMethod,
        receiver: u64,
        call_args: &[JValue],
    ) -> Result<Option<(JValue, String)>, String> {
        let Some(owner_id) = self.session.resolve_type_owner(owner_key) else {
            return Ok(None);
        };
        let Some(method_handles) = self.session.resolve_class("java.lang.invoke.MethodHandles")
        else {
            return Ok(None);
        };
        let _ = method_handles;
        if self
            .session
            .resolve_class("java.lang.invoke.MethodHandles$Lookup")
            .is_none()
        {
            return Ok(None);
        }
        // MethodHandles.privateLookupIn(DeclaringClass.class, MethodHandles.lookup())
        let caller_lookup =
            self.invoke_static_named("java.lang.invoke.MethodHandles", "lookup", Vec::new())?;
        let frame_class = self.class_object_for(self.frame.class_id)?;
        let lookup = self.invoke_static_named(
            "java.lang.invoke.MethodHandles",
            "privateLookupIn",
            vec![frame_class.clone(), caller_lookup],
        )?;
        let owner_class = self.class_object_for(owner_id)?;
        let return_class = self.class_object_for_descriptor(&method.return_type)?;
        let mut param_classes = Vec::with_capacity(method.params.len());
        for param in &method.params {
            param_classes.push(self.class_object_for_descriptor(param)?);
        }
        let params_array = self.create_array_from_values("Ljava/lang/Class;", &param_classes)?;
        let method_type = self.invoke_static_named(
            "java.lang.invoke.MethodType",
            "methodType",
            vec![return_class, params_array],
        )?;
        let method_name = self
            .session
            .create_string(name)
            .map_err(|error| format!("cannot create the method name: {error}"))?;
        let method_name = JValue::Obj {
            tag: b's',
            id: method_name,
        };
        let lookup_id = lookup
            .object_id()
            .ok_or_else(|| "MethodHandles.lookup returned no lookup".to_owned())?;
        let lookup_ty = self.static_type_ref("java.lang.invoke.MethodHandles$Lookup")?;
        let handle = {
            let (value, _) = self.invoke_method_on_value(
                Some(lookup_id),
                lookup_ty,
                false,
                "findSpecial",
                vec![owner_class, method_name, method_type, frame_class],
            )?;
            value
        };
        let handle_id = handle
            .object_id()
            .ok_or_else(|| "Lookup.findSpecial returned no method handle".to_owned())?;
        let mut invoke_args: Vec<JValue> = Vec::with_capacity(call_args.len() + 1);
        invoke_args.push(JValue::Obj {
            tag: b'L',
            id: receiver,
        });
        invoke_args.extend(call_args.iter().cloned());
        let boxed = self.create_array_from_values("Ljava/lang/Object;", &invoke_args)?;
        let handle_ty = self.static_type_ref("java.lang.invoke.MethodHandle")?;
        let (value, _) = self.invoke_method_on_value(
            Some(handle_id),
            handle_ty,
            false,
            "invokeWithArguments",
            vec![boxed],
        )?;
        let converted = if method.return_type == "V" {
            JValue::Void
        } else {
            self.convert_value(&value, &method.return_type)?
        };
        Ok(Some((converted, method.return_type.clone())))
    }

    fn call_chosen(
        &mut self,
        info: &CallInfo,
        name: &str,
        receiver: Option<u64>,
        args: Vec<JValue>,
        super_call: bool,
    ) -> Result<Option<(JValue, String)>, String> {
        let Some(owner_id) = self.session.resolve_type_owner(&info.owner_key) else {
            return Ok(None);
        };
        let Some(method) = self
            .session
            .find_method_exact(owner_id, name, &info.erased_params)
        else {
            return Ok(None);
        };
        let is_static = method.is_static() || info.is_static;
        let varargs = method.mods & 0x0080 != 0;
        let (call_args, descriptors) = self.prepare_arguments(&method, &args, varargs)?;
        if super_call && !is_static {
            if let Some(receiver) = receiver {
                if let Some(found) =
                    self.invoke_super_handle(&info.owner_key, name, &method, receiver, &call_args)?
                {
                    return Ok(Some(found));
                }
            }
        }
        let mut pairs: Vec<(&str, JValue)> = Vec::new();
        for (descriptor, value) in descriptors.iter().zip(call_args.iter()) {
            pairs.push((descriptor.as_str(), value.clone()));
        }
        let target = if is_static {
            super::session::InvokeTarget::Class {
                class_id: owner_id,
                tag: self.session.class_tag(owner_id),
            }
        } else {
            let Some(object_id) = receiver else {
                return Err(format!("method '{name}' needs a receiver"));
            };
            super::session::InvokeTarget::Object {
                object_id,
                class_id: owner_id,
            }
        };
        self.session.eval_depth += 1;
        self.session.suppress_events = true;
        let result = self.session.invoke_raw_with_timeout(
            target,
            self.thread_id,
            method.id,
            pairs,
            EVAL_TIMEOUT,
        );
        self.session.eval_depth -= 1;
        self.session.suppress_events = self.session.eval_depth > 0;
        let (value, exception) = result?;
        if !matches!(exception, JValue::Null | JValue::Void) {
            let text = self
                .session
                .exception_text(exception.object_id().unwrap_or(0));
            return Err(text);
        }
        Ok(Some((value, method.return_type.clone())))
    }

    fn eval_statement(&mut self, stmt: &Stmt) -> Result<JValue, String> {
        match stmt {
            Stmt::Expr(expr_stmt) => {
                let resolved = self.eval(&expr_stmt.expr)?;
                match resolved {
                    Resolved::Value(value) => Ok(value),
                    Resolved::Type(_) => Ok(JValue::Void),
                }
            }
            Stmt::LocalVarDecl(decl) => {
                let mut last = JValue::Void;
                for declarator in &decl.declarators {
                    let mut descriptor = match &decl.ty {
                        java_lang::ast::LocalVarType::Type(ty) => {
                            self.type_descriptor(ty).unwrap_or_default()
                        }
                        java_lang::ast::LocalVarType::Var(_) => String::new(),
                    };
                    for _ in &declarator.dims {
                        descriptor = format!("[{descriptor}");
                    }
                    let value = match &declarator.initializer {
                        Some(expr) => {
                            let expected = if descriptor.is_empty() {
                                None
                            } else {
                                Some(descriptor.as_str())
                            };
                            self.eval_initializer_expr(expr, expected)?
                        }
                        None => JValue::Null,
                    };
                    if let Some(name) = &declarator.name {
                        self.virtuals
                            .insert(name.name.clone(), (value.clone(), descriptor));
                    }
                    last = value;
                }
                Ok(last)
            }
            Stmt::Block(block) => self.eval_block(block),
            _ => Err(
                "only expressions, assignments and local declarations are supported in the REPL"
                    .to_owned(),
            ),
        }
    }

    fn eval_initializer_expr(
        &mut self,
        expr: &Expr,
        expected: Option<&str>,
    ) -> Result<JValue, String> {
        if let Some(descriptor) = expected
            && descriptor.starts_with('[')
            && let Expr::ArrayInit(init) = expr
        {
            return self.eval_array_init_expr(init, descriptor);
        }
        let value = match self.eval(expr)? {
            Resolved::Value(value) => value,
            Resolved::Type(_) => JValue::Null,
        };
        match expected {
            Some(descriptor) if !descriptor.is_empty() => self.convert_value(&value, descriptor),
            _ => Ok(value),
        }
    }

    fn eval_array_init_expr(
        &mut self,
        init: &java_lang::ast::ArrayInitExpr,
        array_desc: &str,
    ) -> Result<JValue, String> {
        let component = array_desc
            .strip_prefix('[')
            .ok_or_else(|| "an array initializer needs an array type".to_owned())?;
        let mut values = Vec::with_capacity(init.elements.len());
        for element in &init.elements {
            values.push(self.eval_initializer_expr(element, Some(component))?);
        }
        self.create_array_from_values(component, &values)
    }

    fn eval_block(&mut self, block: &Block) -> Result<JValue, String> {
        let mut last = JValue::Void;
        for stmt in &block.stmts {
            last = self.eval_statement(stmt)?;
        }
        Ok(last)
    }

    fn eval(&mut self, expr: &Expr) -> Result<Resolved, String> {
        self.depth += 1;
        if self.depth > 64 {
            self.depth -= 1;
            return Err("expression is nested too deeply".to_owned());
        }
        let result = self.eval_inner(expr);
        self.depth -= 1;
        result
    }

    fn eval_inner(&mut self, expr: &Expr) -> Result<Resolved, String> {
        match expr {
            Expr::Literal(lit) => Ok(Resolved::Value(self.eval_literal(lit)?)),
            Expr::Ident(ident) => self.eval_ident(&ident.name, Some(ident.span())),
            Expr::This(_) => {
                let value = self
                    .frame_this()
                    .ok_or_else(|| "there is no 'this' in this frame".to_owned())?;
                Ok(Resolved::Value(value))
            }
            Expr::Super(_) => {
                let value = self
                    .frame_this()
                    .ok_or_else(|| "there is no 'super' in this frame".to_owned())?;
                Ok(Resolved::Value(value))
            }
            Expr::Paren { expr, .. } => self.eval(expr),
            Expr::ClassLit { type_expr, .. } => {
                let value = self.class_literal(type_expr)?;
                Ok(Resolved::Value(value))
            }
            Expr::FieldAccess(access) => self.eval_field_access(access),
            Expr::MethodCall(call) => self.eval_method_call(call),
            Expr::ArrayAccess(access) => {
                let array = self.eval_value(&access.array)?;
                let index = self.eval_int(&access.index)?;
                let array_id = match &array {
                    JValue::Obj { id, .. } => *id,
                    _ => return Err("the array is null".to_owned()),
                };
                let signature = self
                    .session
                    .object_signature(array_id)
                    .unwrap_or_else(|| "[Ljava/lang/Object;".to_owned());
                let len = self.session.array_length(array_id).unwrap_or(0);
                if index < 0 || index >= len {
                    return Err(format!(
                        "java.lang.ArrayIndexOutOfBoundsException: Index {index} out of bounds for length {len}"
                    ));
                }
                let mut values = self
                    .session
                    .array_get(array_id, index, 1)
                    .map_err(|error| format!("array access failed: {error}"))?;
                let value = values.pop().unwrap_or(JValue::Null);
                let _ = signature;
                Ok(Resolved::Value(value))
            }
            Expr::Cast(cast) => {
                let value = self.eval_value(&cast.expr)?;
                let target = self.type_descriptor(&cast.target_type)?;
                let converted = self.cast_value(&value, &cast.target_type, &target)?;
                Ok(Resolved::Value(converted))
            }
            Expr::Binary(binary) => self.eval_binary(binary),
            Expr::Unary(unary) => self.eval_unary(unary),
            Expr::Instanceof(instanceof) => {
                let value = self.eval_value(&instanceof.expr)?;
                let (type_ref, name): (Type, Option<String>) = match &instanceof.pattern {
                    InstanceofPattern::Type(ty) => (ty.clone(), None),
                    InstanceofPattern::Pattern(Pattern::TypePattern(pattern)) => (
                        pattern.ty.clone(),
                        pattern.name.as_ref().map(|name| name.name.clone()),
                    ),
                    InstanceofPattern::Pattern(Pattern::RecordPattern(_)) => {
                        return Err("record patterns are not supported in evaluation".to_owned());
                    }
                    InstanceofPattern::Pattern(Pattern::Unnamed(_)) => {
                        return Err("unnamed patterns are not supported in evaluation".to_owned());
                    }
                };
                let target = self.type_descriptor(&type_ref)?;
                let matched = match &value {
                    JValue::Null => false,
                    JValue::Obj { id, .. } => self.is_instance_of(*id, &target)?,
                    _ => false,
                };
                if matched && let Some(name) = name {
                    self.pattern_vars.insert(name, value);
                }
                Ok(Resolved::Value(JValue::Bool(matched)))
            }
            Expr::Assign(assign) => self.eval_assign(assign),
            Expr::Conditional(conditional) => {
                let cond = self.eval_value(&conditional.cond)?;
                let chosen = if self.session.truthy(&cond)? {
                    self.eval(&conditional.then_expr)?
                } else {
                    self.eval(&conditional.else_expr)?
                };
                if let Resolved::Value(value) = chosen {
                    if let Some(name) = self.oracle_type_for_expr(conditional.span())
                        && let Some(descriptor) = self.descriptor_from_type_name(&name)
                        && !matches!(value, JValue::Void)
                    {
                        let converted = self.convert_value(&value, &descriptor)?;
                        return Ok(Resolved::Value(converted));
                    }
                    Ok(Resolved::Value(value))
                } else {
                    Ok(chosen)
                }
            }
            Expr::Lambda(lambda) => Ok(Resolved::Value(self.eval_lambda_expr(lambda)?)),
            Expr::MethodRef(method_ref) => {
                Ok(Resolved::Value(self.eval_method_ref_expr(method_ref)?))
            }
            Expr::NewClass(new_class) => self.eval_new(new_class),
            Expr::ArrayNew(array_new) => self.eval_array_new(array_new),
            Expr::ArrayInit(_) => Err("an array initializer needs an array creation".to_owned()),
            Expr::Switch(switch) => self.eval_switch_expr(switch),
        }
    }

    fn eval_value(&mut self, expr: &Expr) -> Result<JValue, String> {
        match self.eval(expr)? {
            Resolved::Value(value) => Ok(value),
            Resolved::Type(_) => Err("a type name is not a value".to_owned()),
        }
    }

    fn eval_literal(&mut self, lit: &Lit) -> Result<JValue, String> {
        match lit {
            Lit::Bool(value) => Ok(JValue::Bool(value.value)),
            Lit::Char(value) => {
                let text = unescape_java(&value.value);
                let ch = text.chars().next().unwrap_or('\0');
                Ok(JValue::Char(ch as u16))
            }
            Lit::Str(value) => {
                let text = unescape_java(&value.value);
                let id = self.session.create_string(&text).map_err(|error| {
                    format!("cannot create the string in the debuggee: {error}")
                })?;
                Ok(JValue::Obj { tag: b's', id })
            }
            Lit::Int(value) => parse_int_literal(&value.value),
            Lit::Float(value) => parse_float_literal(&value.value),
            Lit::Null(_) => Ok(JValue::Null),
        }
    }

    fn eval_ident(
        &mut self,
        name: &str,
        span: Option<java_lang::Span>,
    ) -> Result<Resolved, String> {
        if let Some(value) = self.pattern_vars.get(name) {
            return Ok(Resolved::Value(value.clone()));
        }
        if let Some((value, _)) = self.virtuals.get(name) {
            return Ok(Resolved::Value(value.clone()));
        }
        if let Some((slot, signature)) = self.locals.get(name).cloned() {
            let value = self.read_slot(slot, &signature)?;
            return Ok(Resolved::Value(value));
        }
        // A field of this, of an enclosing instance, or of a superclass, with the
        // owner chosen by the type engine when the source is known.
        if let Some(span) = span
            && let Some(info) = self.oracle_field(span)
            && let Ok(value) = self.read_oracle_field(&info, name, None)
        {
            return Ok(Resolved::Value(value));
        }
        // Field of this or a static field of the current class.
        if let Some((field_id, field_class)) = self
            .session
            .find_field_in_hierarchy(self.frame.class_id, name)
        {
            let field = self
                .session
                .fields_of(field_class)
                .and_then(|fields| fields.into_iter().find(|field| field.id == field_id));
            if let Some(field) = field {
                if field.is_static() {
                    let values = self
                        .session
                        .get_static_fields(field_class, &[field.id])
                        .map_err(|error| format!("cannot read field '{name}': {error}"))?;
                    return Ok(Resolved::Value(
                        values.into_iter().next().unwrap_or(JValue::Null),
                    ));
                }
                if let Some(this) = self.frame_this() {
                    let object_id = this.object_id().ok_or_else(|| "this is null".to_owned())?;
                    let values = self
                        .session
                        .get_object_fields(object_id, &[field.id])
                        .map_err(|error| format!("cannot read field '{name}': {error}"))?;
                    return Ok(Resolved::Value(
                        values.into_iter().next().unwrap_or(JValue::Null),
                    ));
                }
            }
        }
        // Static import of a field.
        for (class_name, member) in self.ctx.static_single.clone() {
            if member == name {
                if let Some(type_ref) = self.try_type(&class_name)? {
                    if let Some(id) = type_ref.id {
                        if let Some((field_id, field_class)) =
                            self.session.find_field_in_hierarchy(id, name)
                        {
                            let values = self
                                .session
                                .get_static_fields(field_class, &[field_id])
                                .map_err(|error| {
                                format!("cannot read field '{name}': {error}")
                            })?;
                            return Ok(Resolved::Value(
                                values.into_iter().next().unwrap_or(JValue::Null),
                            ));
                        }
                    }
                }
            }
        }
        for class_name in self.ctx.static_wildcards.clone() {
            if let Some(type_ref) = self.try_type(&class_name)? {
                if let Some(id) = type_ref.id {
                    if let Some((field_id, field_class)) =
                        self.session.find_field_in_hierarchy(id, name)
                    {
                        if let Some(field) =
                            self.session.fields_of(field_class).and_then(|fields| {
                                fields.into_iter().find(|field| field.id == field_id)
                            })
                        {
                            if field.is_static() {
                                let values = self
                                    .session
                                    .get_static_fields(field_class, &[field_id])
                                    .map_err(|error| {
                                        format!("cannot read field '{name}': {error}")
                                    })?;
                                return Ok(Resolved::Value(
                                    values.into_iter().next().unwrap_or(JValue::Null),
                                ));
                            }
                        }
                    }
                }
            }
        }
        // A type name, useful as the receiver of a static access.
        if let Some(type_ref) = self.try_type(name)? {
            return Ok(Resolved::Type(type_ref));
        }
        Err(format!("cannot resolve name '{name}'"))
    }

    fn load_frame_locals(&mut self) -> Result<(), String> {
        if self.local_values.is_some() {
            return Ok(());
        }
        let mut slot_signatures: HashMap<i32, String> = HashMap::new();
        for (slot, signature) in self.locals.values() {
            slot_signatures
                .entry(*slot)
                .or_insert_with(|| signature.clone());
        }
        let mut slots: Vec<(i32, String)> = slot_signatures.into_iter().collect();
        slots.sort_by_key(|(slot, _)| *slot);
        if slots.is_empty() {
            self.local_values = Some(HashMap::new());
            return Ok(());
        }
        self.session.ensure_frame_current(&mut self.frame);
        let values = self
            .session
            .read_frame_values(&self.frame, &slots)
            .map_err(|error| format!("cannot read the local variables: {error}"))?;
        self.local_values = Some(values);
        Ok(())
    }

    fn read_slot(&mut self, slot: i32, signature: &str) -> Result<JValue, String> {
        if let Some(values) = &self.local_values
            && let Some(value) = values.get(&slot)
        {
            return Ok(value.clone());
        }
        self.load_frame_locals()?;
        if let Some(values) = &self.local_values
            && let Some(value) = values.get(&slot)
        {
            return Ok(value.clone());
        }
        self.session.ensure_frame_current(&mut self.frame);
        let mut builder = self.session.builder();
        builder
            .object_id(self.frame.thread_id)
            .frame_id(self.frame.frame_id)
            .u32(1)
            .i32(slot)
            .u8(descriptor_tag(signature));
        let reply = self
            .session
            .call_string(16, 1, builder.into_vec())
            .map_err(|error| format!("cannot read the local variable: {error}"))?;
        let mut cursor = self.session.cursor(&reply);
        let _count = cursor.i32().map_err(|error| error.message)?;
        cursor.tagged_value().map_err(|error| error.message)
    }

    fn frame_this(&mut self) -> Option<JValue> {
        self.session.ensure_frame_current(&mut self.frame);
        self.session.frame_this_for(&self.frame)
    }

    fn class_literal(&mut self, ty: &Type) -> Result<JValue, String> {
        match ty {
            Type::Primitive(primitive) => {
                let wrapper = match primitive.kind {
                    java_lang::ast::PrimitiveTypeKind::Boolean => "java.lang.Boolean",
                    java_lang::ast::PrimitiveTypeKind::Byte => "java.lang.Byte",
                    java_lang::ast::PrimitiveTypeKind::Char => "java.lang.Character",
                    java_lang::ast::PrimitiveTypeKind::Short => "java.lang.Short",
                    java_lang::ast::PrimitiveTypeKind::Int => "java.lang.Integer",
                    java_lang::ast::PrimitiveTypeKind::Long => "java.lang.Long",
                    java_lang::ast::PrimitiveTypeKind::Float => "java.lang.Float",
                    java_lang::ast::PrimitiveTypeKind::Double => "java.lang.Double",
                };
                let class_id = self
                    .session
                    .resolve_class(wrapper)
                    .ok_or_else(|| "java.lang.Class is not available".to_owned())?;
                if let Some((field_id, _)) = self.session.find_field_in_hierarchy(class_id, "TYPE")
                    && let Ok(mut values) = self.session.get_static_fields(class_id, &[field_id])
                {
                    if let Some(value) = values.pop() {
                        return Ok(value);
                    }
                }
                Err("cannot read the primitive class literal".to_owned())
            }
            Type::Reference(reference) => {
                let descriptor = self.type_descriptor(&Type::Reference(reference.clone()))?;
                let class_id = self
                    .session
                    .resolve_class(&descriptor)
                    .ok_or_else(|| format!("cannot resolve the class {descriptor}"))?;
                self.class_object_for(class_id)
            }
            Type::Void(_) => Err("void.class is not supported".to_owned()),
        }
    }

    fn class_object_for(&mut self, class_id: u64) -> Result<JValue, String> {
        let thread_id = self.thread_id;
        let class_class = self
            .session
            .resolve_class("java.lang.Class")
            .ok_or_else(|| "java.lang.Class is not available".to_owned())?;
        // Use Class.forName with the class signature converted to a binary name for
        // arrays and classes; this works for every loaded type.
        let signature = self
            .session
            .class_signature(class_id)
            .ok_or_else(|| "the class has no signature".to_owned())?;
        let binary = if signature.starts_with('[') {
            signature.replace('/', ".")
        } else {
            class_name_of_signature(&signature)
        };
        let binary_id = self.session.create_string(&binary)?;
        self.invoke_method(
            TypeRef {
                name: "java.lang.Class".to_owned(),
                descriptor: "Ljava/lang/Class;".to_owned(),
                id: Some(class_class),
                tag: self.session.class_tag(class_class),
            },
            true,
            "forName",
            vec![JValue::Obj {
                tag: b's',
                id: binary_id,
            }],
        )
        .map(|(value, _)| value)
        .map_err(|error| {
            let _ = thread_id;
            error
        })
    }

    fn try_type(&mut self, name: &str) -> Result<Option<TypeRef>, String> {
        let name = name.trim();
        if name.is_empty() {
            return Ok(None);
        }
        if let Some(found) = self.resolve_type_name(name)? {
            return Ok(Some(found));
        }
        Ok(None)
    }

    fn resolve_type_name(&mut self, name: &str) -> Result<Option<TypeRef>, String> {
        let found = super::names::resolve_type_id(
            self.session,
            &self.ctx,
            self.frame.class_id,
            &self.frame.class_name,
            name,
        );
        if let Some(id) = found {
            let signature = self
                .session
                .class_signature(id)
                .unwrap_or_else(|| format!("L{};", name.replace('.', "/")));
            return Ok(Some(TypeRef {
                name: class_name_of_signature(&signature),
                descriptor: signature,
                id: Some(id),
                tag: self.session.class_tag(id),
            }));
        }
        Ok(None)
    }

    fn type_descriptor(&mut self, ty: &Type) -> Result<String, String> {
        match ty {
            Type::Primitive(primitive) => Ok(match primitive.kind {
                java_lang::ast::PrimitiveTypeKind::Boolean => "Z",
                java_lang::ast::PrimitiveTypeKind::Byte => "B",
                java_lang::ast::PrimitiveTypeKind::Char => "C",
                java_lang::ast::PrimitiveTypeKind::Short => "S",
                java_lang::ast::PrimitiveTypeKind::Int => "I",
                java_lang::ast::PrimitiveTypeKind::Long => "J",
                java_lang::ast::PrimitiveTypeKind::Float => "F",
                java_lang::ast::PrimitiveTypeKind::Double => "D",
            }
            .to_owned()),
            Type::Void(_) => Ok("V".to_owned()),
            Type::Reference(reference) => match reference {
                java_lang::ast::ReferenceType::Array(array) => {
                    let element = self.type_descriptor(&array.elem_type)?;
                    let mut descriptor = String::new();
                    for _ in 0..array.dims.len().max(1) {
                        descriptor.push('[');
                    }
                    descriptor.push_str(&element);
                    Ok(descriptor)
                }
                java_lang::ast::ReferenceType::ClassOrInterfaceType(class_ty) => {
                    let name = path_text(&class_ty.path);
                    let type_ref = self
                        .resolve_type_name(&name)?
                        .ok_or_else(|| format!("cannot resolve type '{name}'"))?;
                    Ok(type_ref.descriptor)
                }
                java_lang::ast::ReferenceType::TypeVar(ident) => Err(format!(
                    "cannot resolve the type variable '{}' in evaluation",
                    ident.name
                )),
            },
        }
    }

    fn eval_field_access(
        &mut self,
        access: &java_lang::ast::FieldAccessExpr,
    ) -> Result<Resolved, String> {
        // A chain of identifiers may name a type (`java.lang.System`, `Outer.Inner`).
        if let Some(path) = dotted_path(access)
            && self.looks_like_type_path(&path)?
        {
            if let Some(type_ref) = self.try_type(&path)? {
                return Ok(Resolved::Type(type_ref));
            }
        }
        let target = self.eval(&access.target)?;
        let field_name = &access.field.name;
        if let Some(info) = self.oracle_field(access.field.span()) {
            if info.is_static {
                if let Ok(value) = self.read_oracle_field(&info, field_name, None) {
                    return Ok(Resolved::Value(value));
                }
            } else if let Resolved::Value(value) = &target {
                match value {
                    JValue::Null => {
                        return Err(format!(
                            "java.lang.NullPointerException: Cannot read field '{field_name}' because the value is null"
                        ));
                    }
                    JValue::Obj { .. } => {
                        if let Ok(read) = self.read_oracle_field(&info, field_name, Some(value)) {
                            return Ok(Resolved::Value(read));
                        }
                    }
                    _ => {}
                }
            }
        }
        match target {
            Resolved::Type(type_ref) => {
                let id = type_ref
                    .id
                    .ok_or_else(|| format!("cannot resolve type '{}'", type_ref.name))?;
                if let Some((field_id, declaring)) =
                    self.session.find_field_in_hierarchy(id, field_name)
                {
                    let values = if let Some(fields) = self.session.fields_of(declaring) {
                        let is_static = fields
                            .iter()
                            .find(|field| field.id == field_id)
                            .map(|field| field.is_static())
                            .unwrap_or(true);
                        if is_static {
                            self.session
                                .get_static_fields(declaring, &[field_id])
                                .map_err(|error| {
                                    format!("cannot read field '{field_name}': {error}")
                                })?
                        } else {
                            return Err(format!(
                                "the field '{field_name}' is not static in '{}'",
                                type_ref.name
                            ));
                        }
                    } else {
                        Vec::new()
                    };
                    return Ok(Resolved::Value(
                        values.into_iter().next().unwrap_or(JValue::Null),
                    ));
                }
                Err(format!(
                    "cannot find field '{field_name}' in '{}'",
                    type_ref.name
                ))
            }
            Resolved::Value(value) => match value {
                JValue::Null => {
                    return Err(format!(
                        "java.lang.NullPointerException: Cannot read field '{field_name}' because the value is null"
                    ));
                }
                JValue::Obj { id, .. } => {
                    let signature = self.session.object_signature(id).unwrap_or_default();
                    if field_name == "length" && signature.starts_with('[') {
                        let len = self
                            .session
                            .array_length(id)
                            .map_err(|error| format!("cannot read array length: {error}"))?;
                        return Ok(Resolved::Value(JValue::Int(len)));
                    }
                    let (_, type_id) = self
                        .session
                        .object_type(id)
                        .ok_or_else(|| "the object type is unknown".to_owned())?;
                    let Some((field_id, _)) =
                        self.session.find_field_in_hierarchy(type_id, field_name)
                    else {
                        return Err(format!(
                            "cannot find field '{field_name}' in '{}'",
                            class_name_of_signature(&signature)
                        ));
                    };
                    let values = self
                        .session
                        .get_object_fields(id, &[field_id])
                        .map_err(|error| format!("cannot read field '{field_name}': {error}"))?;
                    Ok(Resolved::Value(
                        values.into_iter().next().unwrap_or(JValue::Null),
                    ))
                }
                other => Err(format!(
                    "cannot read field '{field_name}' from a primitive value ({})",
                    format_value(self.session, &other, None).0
                )),
            },
        }
    }

    fn looks_like_type_path(&mut self, path: &str) -> Result<bool, String> {
        if let Some(first) = path.split('.').next() {
            if self.locals.contains_key(first)
                || self.virtuals.contains_key(first)
                || self.pattern_vars.contains_key(first)
            {
                return Ok(false);
            }
            if self
                .session
                .find_field_in_hierarchy(self.frame.class_id, first)
                .is_some()
            {
                return Ok(false);
            }
        }
        Ok(self.try_type(path)?.is_some())
    }

    fn eval_method_call(
        &mut self,
        call: &java_lang::ast::MethodCallExpr,
    ) -> Result<Resolved, String> {
        let args: Vec<JValue> = {
            let mut values = Vec::with_capacity(call.args.len());
            for arg in &call.args {
                values.push(self.eval_value(arg)?);
            }
            values
        };
        let name = &call.method.name;
        if let Some(info) = self.oracle_call(call.method.span()) {
            if matches!(call.receiver.as_deref(), Some(Expr::Super(_))) {
                let receiver = self.frame_this().and_then(|value| value.object_id());
                if let Ok(Some((value, _))) =
                    self.call_chosen(&info, name, receiver, args.clone(), true)
                {
                    return Ok(Resolved::Value(value));
                }
            } else if call.receiver.is_none() {
                let receiver = if info.is_static {
                    None
                } else {
                    self.frame_this().and_then(|value| value.object_id())
                };
                if info.is_static || receiver.is_some() {
                    if let Ok(Some((value, _))) =
                        self.call_chosen(&info, name, receiver, args.clone(), true)
                    {
                        return Ok(Resolved::Value(value));
                    }
                }
            } else if let Some(receiver_expr) = &call.receiver {
                if !info.is_static {
                    let receiver_value = self.eval(receiver_expr)?;
                    if let Resolved::Value(receiver) = receiver_value {
                        let receiver_id = match &receiver {
                            JValue::Null => {
                                return Err(format!(
                                    "java.lang.NullPointerException: Cannot invoke '{name}()' because the receiver is null"
                                ));
                            }
                            JValue::Obj { id, .. } => Some(*id),
                            _ => None,
                        };
                        if let Some(object_id) = receiver_id {
                            if let Ok(Some((value, _))) =
                                self.call_chosen(&info, name, Some(object_id), args.clone(), false)
                            {
                                return Ok(Resolved::Value(value));
                            }
                        }
                    }
                }
            }
        }
        if let Some(receiver_expr) = &call.receiver {
            // The receiver may be a type path.
            let receiver = self.eval(receiver_expr)?;
            match receiver {
                Resolved::Type(type_ref) => {
                    let (value, _) = self.invoke_method(type_ref.clone(), true, name, args)?;
                    return Ok(Resolved::Value(value));
                }
                Resolved::Value(value) => {
                    let object_id = match value {
                        JValue::Null => {
                            return Err(format!(
                                "java.lang.NullPointerException: Cannot invoke '{name}()' because the receiver is null"
                            ));
                        }
                        JValue::Obj { id, .. } => id,
                        other => {
                            return Err(format!(
                                "cannot call '{name}' on the primitive value {}",
                                format_value(self.session, &other, None).0
                            ));
                        }
                    };
                    let (_, type_id) = self
                        .session
                        .object_type(object_id)
                        .ok_or_else(|| "the receiver type is unknown".to_owned())?;
                    let signature = self.session.class_signature(type_id).unwrap_or_default();
                    let type_ref = TypeRef {
                        name: class_name_of_signature(&signature),
                        descriptor: signature,
                        id: Some(type_id),
                        tag: self.session.class_tag(type_id),
                    };
                    // Instance call: a receiver value, even when calling a static method
                    // through an instance (`instance.staticMethod()`).
                    let (value, _) =
                        self.invoke_method_on_value(Some(object_id), type_ref, false, name, args)?;
                    return Ok(Resolved::Value(value));
                }
            }
        }
        // Unqualified call: this class or a static import.
        if let Some((field_class, method)) = {
            let candidates = self
                .session
                .find_method_in_hierarchy(self.frame.class_id, name);
            candidates
                .into_iter()
                .next()
                .map(|(class_id, method)| (class_id, method))
        } {
            if method.is_static() {
                let signature = self
                    .session
                    .class_signature(field_class)
                    .unwrap_or_default();
                let type_ref = TypeRef {
                    name: class_name_of_signature(&signature),
                    descriptor: signature,
                    id: Some(field_class),
                    tag: self.session.class_tag(field_class),
                };
                let (value, _) = self.invoke_method(type_ref, true, name, args)?;
                return Ok(Resolved::Value(value));
            }
            if let Some(this) = self.frame_this() {
                if let Some(object_id) = this.object_id() {
                    let signature = self
                        .session
                        .class_signature(self.frame.class_id)
                        .unwrap_or_default();
                    let type_ref = TypeRef {
                        name: class_name_of_signature(&signature),
                        descriptor: signature,
                        id: Some(self.frame.class_id),
                        tag: self.session.class_tag(self.frame.class_id),
                    };
                    let (value, _) =
                        self.invoke_method_on_value(Some(object_id), type_ref, false, name, args)?;
                    return Ok(Resolved::Value(value));
                }
            }
        }
        // Static imports.
        let mut imported_classes: Vec<String> = Vec::new();
        for (class_name, member) in &self.ctx.static_single {
            if member == name {
                imported_classes.push(class_name.clone());
            }
        }
        for class_name in &self.ctx.static_wildcards {
            imported_classes.push(class_name.clone());
        }
        for class_name in imported_classes {
            if let Some(type_ref) = self.try_type(&class_name)? {
                let candidate = self
                    .session
                    .find_method_in_hierarchy(type_ref.id.unwrap_or(0), name);
                if candidate.iter().any(|(_, method)| method.is_static()) {
                    let (value, _) = self.invoke_method(type_ref, true, name, args)?;
                    return Ok(Resolved::Value(value));
                }
            }
        }
        Err(format!("cannot resolve method '{name}'"))
    }

    fn invoke_method(
        &mut self,
        type_ref: TypeRef,
        static_call: bool,
        name: &str,
        args: Vec<JValue>,
    ) -> Result<(JValue, String), String> {
        self.invoke_method_on_value(None, type_ref, static_call, name, args)
    }

    fn invoke_method_on_value(
        &mut self,
        receiver: Option<u64>,
        type_ref: TypeRef,
        static_call: bool,
        name: &str,
        args: Vec<JValue>,
    ) -> Result<(JValue, String), String> {
        let class_id = type_ref
            .id
            .ok_or_else(|| format!("cannot resolve type '{}'", type_ref.name))?;
        let candidates = self.session.find_method_in_hierarchy(class_id, name);
        if candidates.is_empty() {
            return Err(format!(
                "cannot find method '{name}' in '{}'",
                type_ref.name
            ));
        }
        let mut best: Option<(u64, JdwpMethod, u64, bool)> = None;
        let mut varargs_best: Option<(u64, JdwpMethod, u64, bool)> = None;
        for (owner, method) in candidates {
            let is_varargs = method.mods & 0x0080 != 0;
            if method.params.len() == args.len() {
                if let Some(score) = self.score_call(&method, &args)? {
                    let total = score
                        + if method.is_static() == static_call {
                            10
                        } else {
                            0
                        };
                    if best
                        .as_ref()
                        .is_none_or(|(_, _, best_score, _)| total > *best_score)
                    {
                        best = Some((owner, method.clone(), total, false));
                    }
                }
            } else if is_varargs
                && !method.params.is_empty()
                && args.len() + 1 >= method.params.len()
            {
                let fixed = method.params.len() - 1;
                if let Some(score) = self.score_varargs(&method, &args, fixed)? {
                    let total = score
                        + if method.is_static() == static_call {
                            10
                        } else {
                            0
                        };
                    if varargs_best
                        .as_ref()
                        .is_none_or(|(_, _, best_score, _)| total > *best_score)
                    {
                        varargs_best = Some((owner, method.clone(), total, true));
                    }
                }
            }
        }
        let (_, method, _, varargs) = match (best, varargs_best) {
            (Some(found), Some(v)) if v.2 > found.2 => v,
            (Some(found), _) => found,
            (None, Some(v)) => v,
            (None, None) => {
                return Err(format!(
                    "no suitable method '{name}' for the argument types of {}::{}",
                    type_ref.name, name
                ));
            }
        };
        let (call_args, descriptors) = self.prepare_arguments(&method, &args, varargs)?;
        let is_static = method.is_static() || static_call;
        let mut pairs: Vec<(&str, JValue)> = Vec::new();
        for (descriptor, value) in descriptors.iter().zip(call_args.iter()) {
            pairs.push((descriptor.as_str(), value.clone()));
        }
        let target = if is_static {
            super::session::InvokeTarget::Class {
                class_id,
                tag: type_ref.tag,
            }
        } else {
            let Some(object_id) = receiver else {
                return Err(format!("method '{name}' needs a receiver"));
            };
            super::session::InvokeTarget::Object {
                object_id,
                class_id,
            }
        };
        if let Some(object_id) = receiver {
            self.session
                .object_types
                .entry(object_id)
                .or_insert((type_ref.tag, class_id));
        }
        self.session.eval_depth += 1;
        self.session.suppress_events = true;
        let result = self.session.invoke_raw_with_timeout(
            target,
            self.thread_id,
            method.id,
            pairs,
            EVAL_TIMEOUT,
        );
        self.session.eval_depth -= 1;
        self.session.suppress_events = self.session.eval_depth > 0;
        match result {
            Ok((value, exception)) => {
                if !matches!(exception, JValue::Null | JValue::Void) {
                    let text = self
                        .session
                        .exception_text(exception.object_id().unwrap_or(0));
                    return Err(text);
                }
                Ok((value, method.return_type.clone()))
            }
            Err(error) => Err(error),
        }
    }

    fn score_call(&mut self, method: &JdwpMethod, args: &[JValue]) -> Result<Option<u64>, String> {
        let mut total = 0u64;
        for (value, descriptor) in args.iter().zip(method.params.iter()) {
            match self.conversion_score(value, descriptor)? {
                Some(score) => total += score,
                None => return Ok(None),
            }
        }
        Ok(Some(total + 100))
    }

    fn score_varargs(
        &mut self,
        method: &JdwpMethod,
        args: &[JValue],
        fixed: usize,
    ) -> Result<Option<u64>, String> {
        let mut total = 0u64;
        for (value, descriptor) in args.iter().zip(method.params[..fixed].iter()) {
            match self.conversion_score(value, descriptor)? {
                Some(score) => total += score,
                None => return Ok(None),
            }
        }
        let array_desc = method.params.last().map(|d| d.as_str()).unwrap_or("[]");
        let component = if array_desc.starts_with('[') {
            &array_desc[1..]
        } else {
            array_desc
        };
        for value in &args[fixed..] {
            match self.conversion_score(value, component)? {
                Some(score) => total += score,
                None => return Ok(None),
            }
        }
        Ok(Some(total + 10))
    }

    fn conversion_score(
        &mut self,
        value: &JValue,
        descriptor: &str,
    ) -> Result<Option<u64>, String> {
        if descriptor == "V" {
            return Ok(None);
        }
        let target_primitive = matches!(descriptor, "Z" | "B" | "C" | "S" | "I" | "J" | "F" | "D");
        if target_primitive {
            let Ok((prim, kind)) = self.primitive_value(value) else {
                return Ok(None);
            };
            if kind == descriptor {
                return Ok(Some(100));
            }
            let from = kind.as_bytes()[0];
            let to = descriptor.as_bytes()[0];
            let widen = matches!(
                (from, to),
                (b'B', b'S' | b'I' | b'J' | b'F' | b'D')
                    | (b'S', b'I' | b'J' | b'F' | b'D')
                    | (b'C', b'I' | b'J' | b'F' | b'D')
                    | (b'I', b'J' | b'F' | b'D')
                    | (b'J', b'F' | b'D')
                    | (b'F', b'D')
            );
            if widen {
                let penalty = match (from, to) {
                    (b'B', b'S') | (b'S', b'I') | (b'C', b'I') | (b'I', b'J') | (b'J', b'D') => 85,
                    _ => 70,
                };
                let _ = prim;
                return Ok(Some(penalty));
            }
            return Ok(None);
        }
        // Reference descriptor.
        let target = if descriptor.starts_with('[') {
            descriptor.to_owned()
        } else {
            descriptor.to_owned()
        };
        match value {
            JValue::Null | JValue::Void => Ok(Some(50)),
            JValue::Obj { id, .. } => {
                let signature = self
                    .session
                    .object_signature(*id)
                    .unwrap_or_else(|| "Ljava/lang/Object;".to_owned());
                if signature == target {
                    return Ok(Some(100));
                }
                if self.session.is_assignable_signature(&signature, &target)? {
                    return Ok(Some(85));
                }
                // An unboxing followed by a reference conversion is not applicable here.
                Ok(None)
            }
            _ => {
                // Primitive to reference: boxing, then widening to Object/Number/...
                let Ok((_, kind)) = self.primitive_value(value) else {
                    return Ok(None);
                };
                let wrapper = wrapper_signature(&kind);
                if target == wrapper {
                    return Ok(Some(90));
                }
                if self.session.is_assignable_signature(wrapper, &target)? {
                    return Ok(Some(75));
                }
                Ok(None)
            }
        }
    }

    fn prepare_arguments(
        &mut self,
        method: &JdwpMethod,
        args: &[JValue],
        varargs: bool,
    ) -> Result<(Vec<JValue>, Vec<String>), String> {
        let mut values = Vec::new();
        let mut descriptors = Vec::new();
        if !varargs {
            for (value, descriptor) in args.iter().zip(method.params.iter()) {
                values.push(self.convert_value_invocation(value, descriptor)?);
                descriptors.push(descriptor.clone());
            }
            return Ok((values, descriptors));
        }
        let fixed = method.params.len().saturating_sub(1);
        for (value, descriptor) in args.iter().take(fixed).zip(method.params.iter()) {
            values.push(self.convert_value_invocation(value, descriptor)?);
            descriptors.push(descriptor.clone());
        }
        let array_descriptor = method
            .params
            .last()
            .cloned()
            .unwrap_or_else(|| "[Ljava/lang/Object;".to_owned());
        let component = array_descriptor
            .strip_prefix('[')
            .unwrap_or("Ljava/lang/Object;")
            .to_owned();
        let extra = &args[fixed.min(args.len())..];
        let array = self.create_array_from_values(&component, extra)?;
        values.push(array);
        descriptors.push(array_descriptor);
        Ok((values, descriptors))
    }

    fn create_array_from_values(
        &mut self,
        component: &str,
        values: &[JValue],
    ) -> Result<JValue, String> {
        let descriptor = format!("[{component}");
        let array_type = self
            .session
            .resolve_class(&descriptor)
            .ok_or_else(|| format!("cannot load the array type {descriptor}"))?;
        let array = self
            .session
            .new_array_raw(array_type, values.len() as i32)
            .ok_or_else(|| "cannot allocate an array in the debuggee".to_owned())?;
        let array_id = array
            .object_id()
            .ok_or_else(|| "the array allocation failed".to_owned())?;
        let tag = descriptor_tag(component);
        for (index, raw) in values.iter().enumerate() {
            let converted = self.convert_value_invocation(raw, component)?;
            self.session
                .array_set(array_id, index as i32, &converted, tag)?;
        }
        Ok(array)
    }

    fn convert_value(&mut self, value: &JValue, descriptor: &str) -> Result<JValue, String> {
        self.convert_value_with(value, descriptor, false, true)
    }

    fn convert_value_invocation(
        &mut self,
        value: &JValue,
        descriptor: &str,
    ) -> Result<JValue, String> {
        self.convert_value_with(value, descriptor, false, false)
    }

    fn convert_value_narrowing(
        &mut self,
        value: &JValue,
        descriptor: &str,
    ) -> Result<JValue, String> {
        self.convert_value_with(value, descriptor, true, false)
    }

    /// JLS 5.2 assignment conversion for runtime values. With `allow_narrowing`
    /// it also permits the implicit cast of compound assignments (JLS 15.26.2).
    fn convert_value_with(
        &mut self,
        value: &JValue,
        descriptor: &str,
        allow_narrowing: bool,
        allow_constant_narrowing: bool,
    ) -> Result<JValue, String> {
        let target_primitive = matches!(descriptor, "Z" | "B" | "C" | "S" | "I" | "J" | "F" | "D");
        if target_primitive {
            let (prim, kind) = self.primitive_value(value)?;
            let target = &descriptor[..1];
            if kind == target {
                return Ok(prim);
            }
            if kind == "Z" || target == "Z" {
                return Err(format!("cannot convert {kind} to {target}"));
            }
            if primitive_widens_rt(&kind, target) {
                return self.convert_primitive(&prim, &kind, target);
            }
            if allow_narrowing
                || (allow_constant_narrowing
                    && runtime_integral_constant(&kind, &prim)
                        .is_some_and(|value| runtime_constant_narrow_fits(value, target)))
            {
                return self.convert_primitive(&prim, &kind, target);
            }
            return Err(format!("cannot convert {kind} to {target}"));
        }
        if descriptor == "V" {
            return Ok(JValue::Void);
        }
        match value {
            JValue::Null | JValue::Void => Ok(JValue::Null),
            JValue::Obj { id, .. } => {
                let expected_tag = if descriptor.starts_with('[') {
                    b'['
                } else {
                    b'L'
                };
                Ok(JValue::Obj {
                    tag: expected_tag,
                    id: *id,
                })
            }
            _ => {
                let (prim, kind) = self.primitive_value(value)?;
                if let Some(target_prim) = wrapper_primitive_kind(descriptor) {
                    if allow_constant_narrowing
                        && matches!(target_prim, "B" | "S" | "C")
                        && runtime_integral_constant(&kind, &prim)
                            .is_some_and(|value| runtime_constant_narrow_fits(value, target_prim))
                    {
                        let narrowed = self.convert_primitive(&prim, &kind, target_prim)?;
                        return self.box_primitive(&narrowed, target_prim, Some(descriptor));
                    }
                    if target_prim != kind {
                        return Err(format!(
                            "{} cannot be converted to {}",
                            class_name_of_signature(wrapper_signature(&kind)),
                            jvm_type_to_name(descriptor)
                        ));
                    }
                    return self.box_primitive(&prim, &kind, Some(descriptor));
                }
                self.box_primitive(&prim, &kind, Some(descriptor))
            }
        }
    }

    fn descriptor_from_type_name(&mut self, name: &str) -> Option<String> {
        let mut rest = name.trim();
        if rest.is_empty() || rest == "void" || rest == "unknown" {
            return None;
        }
        let mut dims = 0usize;
        while let Some(stripped) = rest.strip_suffix("[]") {
            dims += 1;
            rest = stripped.trim_end();
        }
        let base = if let Some(primitive) = primitive_descriptor(rest) {
            primitive.to_owned()
        } else {
            let owner = self.session.resolve_type_owner(rest)?;
            let signature = self.session.class_signature(owner)?;
            if dims == 0 && signature.starts_with('[') {
                return Some(signature);
            }
            signature
        };
        let mut out = String::new();
        for _ in 0..dims {
            out.push('[');
        }
        out.push_str(&base);
        Some(out)
    }

    fn primitive_value(&mut self, value: &JValue) -> Result<(JValue, String), String> {
        match value {
            JValue::Obj { id, .. } => {
                let signature = self
                    .session
                    .object_signature(*id)
                    .unwrap_or_else(|| "Ljava/lang/Object;".to_owned());
                match signature.as_str() {
                    "Ljava/lang/Boolean;" => {
                        let value = self.read_boxed_field(*id, &signature, "Z")?;
                        Ok((value, "Z".to_owned()))
                    }
                    "Ljava/lang/Byte;" => {
                        Ok((self.read_boxed_field(*id, &signature, "B")?, "B".to_owned()))
                    }
                    "Ljava/lang/Character;" => {
                        Ok((self.read_boxed_field(*id, &signature, "C")?, "C".to_owned()))
                    }
                    "Ljava/lang/Short;" => {
                        Ok((self.read_boxed_field(*id, &signature, "S")?, "S".to_owned()))
                    }
                    "Ljava/lang/Integer;" => {
                        Ok((self.read_boxed_field(*id, &signature, "I")?, "I".to_owned()))
                    }
                    "Ljava/lang/Long;" => {
                        Ok((self.read_boxed_field(*id, &signature, "J")?, "J".to_owned()))
                    }
                    "Ljava/lang/Float;" => {
                        Ok((self.read_boxed_field(*id, &signature, "F")?, "F".to_owned()))
                    }
                    "Ljava/lang/Double;" => {
                        Ok((self.read_boxed_field(*id, &signature, "D")?, "D".to_owned()))
                    }
                    other => Err(format!(
                        "{} cannot be converted to a primitive value",
                        class_name_of_signature(other)
                    )),
                }
            }
            JValue::Bool(_) => Ok((value.clone(), "Z".to_owned())),
            JValue::Byte(_) => Ok((value.clone(), "B".to_owned())),
            JValue::Char(_) => Ok((value.clone(), "C".to_owned())),
            JValue::Short(_) => Ok((value.clone(), "S".to_owned())),
            JValue::Int(_) => Ok((value.clone(), "I".to_owned())),
            JValue::Long(_) => Ok((value.clone(), "J".to_owned())),
            JValue::Float(_) => Ok((value.clone(), "F".to_owned())),
            JValue::Double(_) => Ok((value.clone(), "D".to_owned())),
            JValue::Null => Err("null cannot be converted to a primitive value".to_owned()),
            JValue::Void => Err("void is not a value".to_owned()),
        }
    }

    fn read_boxed_field(
        &mut self,
        object_id: u64,
        signature: &str,
        kind: &str,
    ) -> Result<JValue, String> {
        let (_, type_id) = self
            .session
            .object_type(object_id)
            .ok_or_else(|| "the boxed value has no type".to_owned())?;
        let (field_id, _) = self
            .session
            .find_field_in_hierarchy(type_id, "value")
            .ok_or_else(|| format!("{} has no value field", class_name_of_signature(signature)))?;
        let mut values = self
            .session
            .get_object_fields(object_id, &[field_id])
            .map_err(|error| format!("cannot read the boxed value: {error}"))?;
        let value = values.pop().unwrap_or(JValue::Null);
        let (value, current_kind) = match value {
            JValue::Obj { .. } => self.primitive_value(&value)?,
            other => {
                let kind = match other {
                    JValue::Bool(_) => "Z",
                    JValue::Byte(_) => "B",
                    JValue::Char(_) => "C",
                    JValue::Short(_) => "S",
                    JValue::Int(_) => "I",
                    JValue::Long(_) => "J",
                    JValue::Float(_) => "F",
                    JValue::Double(_) => "D",
                    _ => "I",
                };
                (other, kind.to_owned())
            }
        };
        if current_kind != kind {
            return Ok(self.convert_primitive(&value, &current_kind, kind)?);
        }
        Ok(value)
    }

    fn box_primitive(
        &mut self,
        value: &JValue,
        kind: &str,
        target: Option<&str>,
    ) -> Result<JValue, String> {
        let wrapper = wrapper_signature(kind);
        let wrapper_name = class_name_of_signature(wrapper);
        let descriptor = match kind {
            "Z" => "Z",
            "B" => "B",
            "C" => "C",
            "S" => "S",
            "I" => "I",
            "J" => "J",
            "F" => "F",
            "D" => "D",
            _ => "I",
        };
        let class_id = self
            .session
            .resolve_class(&wrapper_name)
            .ok_or_else(|| format!("cannot resolve {wrapper_name}"))?;
        let method = self
            .session
            .find_method_in_hierarchy(class_id, "valueOf")
            .into_iter()
            .find(|(_, method)| {
                method.is_static() && method.params.len() == 1 && method.params[0] == descriptor
            })
            .map(|(_, method)| method)
            .ok_or_else(|| format!("cannot find {wrapper_name}.valueOf"))?;
        if let Some(target) = target {
            if target != "Ljava/lang/Object;" && target != descriptor && !target.starts_with('[') {
                if !self.session.is_assignable_signature(wrapper, target)? {
                    return Err(format!(
                        "{} cannot be converted to {}",
                        wrapper_name,
                        jvm_type_to_name(target)
                    ));
                }
            }
        }
        let (converted, _) = self.primitive_value(value)?;
        let argument = self.convert_primitive(&converted, kind, descriptor)?;
        self.session.eval_depth += 1;
        self.session.suppress_events = true;
        let result = self.session.invoke_raw_with_timeout(
            super::session::InvokeTarget::Class {
                class_id,
                tag: self.session.class_tag(class_id),
            },
            self.thread_id,
            method.id,
            vec![(descriptor, argument)],
            EVAL_TIMEOUT,
        );
        self.session.eval_depth -= 1;
        self.session.suppress_events = self.session.eval_depth > 0;
        match result {
            Ok((value, exception)) => {
                if !matches!(exception, JValue::Null | JValue::Void) {
                    let text = self
                        .session
                        .exception_text(exception.object_id().unwrap_or(0));
                    return Err(text);
                }
                Ok(value)
            }
            Err(error) => Err(error),
        }
    }

    fn convert_primitive(&self, value: &JValue, from: &str, to: &str) -> Result<JValue, String> {
        if from == to {
            return Ok(value.clone());
        }
        if to == "Z" || from == "Z" {
            return Err(format!("cannot convert {from} to {to}"));
        }
        let number = match value {
            JValue::Byte(v) => *v as f64,
            JValue::Short(v) => *v as f64,
            JValue::Char(v) => *v as f64,
            JValue::Int(v) => *v as f64,
            JValue::Long(v) => *v as f64,
            JValue::Float(v) => f64::from(*v),
            JValue::Double(v) => *v,
            _ => return Err("not a number".to_owned()),
        };
        let integral = match value {
            JValue::Byte(v) => *v as i128,
            JValue::Short(v) => *v as i128,
            JValue::Char(v) => *v as i128,
            JValue::Int(v) => *v as i128,
            JValue::Long(v) => *v as i128,
            _ => 0,
        };
        let integral_source = matches!(from, "B" | "S" | "C" | "I" | "J");
        Ok(match to {
            "B" => JValue::Byte(if integral_source {
                integral as i8
            } else {
                number as i8
            }),
            "S" => JValue::Short(if integral_source {
                integral as i16
            } else {
                number as i16
            }),
            "C" => JValue::Char(if integral_source {
                integral as u16
            } else {
                number as u16
            }),
            "I" => JValue::Int(if integral_source {
                integral as i32
            } else {
                number as i32
            }),
            "J" => JValue::Long(if integral_source {
                integral as i64
            } else {
                number as i64
            }),
            "F" => JValue::Float(number as f32),
            "D" => JValue::Double(number),
            _ => return Err(format!("cannot convert to {to}")),
        })
    }

    fn cast_value(&mut self, value: &JValue, ty: &Type, target: &str) -> Result<JValue, String> {
        if target == "V" {
            return Err("cannot cast to void".to_owned());
        }
        if matches!(ty, Type::Primitive(_)) {
            let (prim, kind) = self.primitive_value(value)?;
            return self.convert_primitive(&prim, &kind, target);
        }
        match value {
            JValue::Null => Ok(JValue::Null),
            JValue::Obj { id, .. } => {
                if self.is_instance_of(*id, target)? {
                    let tag = if target.starts_with('[') { b'[' } else { b'L' };
                    Ok(JValue::Obj { tag, id: *id })
                } else {
                    let runtime = self
                        .session
                        .object_signature(*id)
                        .unwrap_or_else(|| "java.lang.Object".to_owned());
                    Err(format!(
                        "java.lang.ClassCastException: {} cannot be cast to {}",
                        class_name_of_signature(&runtime),
                        jvm_type_to_name(target)
                    ))
                }
            }
            _ => {
                // Boxing conversion followed by the reference cast.
                let (prim, kind) = self.primitive_value(value)?;
                let wrapper = wrapper_signature(&kind);
                if target == "Ljava/lang/Object;"
                    || self.session.is_assignable_signature(wrapper, target)?
                {
                    self.box_primitive(&prim, &kind, Some(target))
                } else {
                    Err(format!(
                        "incompatible types: {} cannot be cast to {}",
                        jvm_type_to_name(wrapper),
                        jvm_type_to_name(target)
                    ))
                }
            }
        }
    }

    fn is_instance_of(&mut self, object_id: u64, target: &str) -> Result<bool, String> {
        let signature = self
            .session
            .object_signature(object_id)
            .unwrap_or_else(|| "Ljava/lang/Object;".to_owned());
        self.session.is_assignable_signature(&signature, target)
    }

    fn eval_binary(&mut self, binary: &java_lang::ast::BinaryExpr) -> Result<Resolved, String> {
        if matches!(binary.op.op, BinOp::LAnd) {
            let left = self.eval_value(&binary.left)?;
            if !self.session.truthy(&left)? {
                return Ok(Resolved::Value(JValue::Bool(false)));
            }
            let right = self.eval_value(&binary.right)?;
            let value = self.session.truthy(&right)?;
            return Ok(Resolved::Value(JValue::Bool(value)));
        }
        if matches!(binary.op.op, BinOp::LOr) {
            let left = self.eval_value(&binary.left)?;
            if self.session.truthy(&left)? {
                return Ok(Resolved::Value(JValue::Bool(true)));
            }
            let right = self.eval_value(&binary.right)?;
            let value = self.session.truthy(&right)?;
            return Ok(Resolved::Value(JValue::Bool(value)));
        }
        let left = self.eval_value(&binary.left)?;
        let right = self.eval_value(&binary.right)?;
        let op = &binary.op.op;
        if matches!(op, BinOp::Add) {
            if self.is_string_value(&left)? || self.is_string_value(&right)? {
                let mut text = self.to_java_string(&left)?;
                text.push_str(&self.to_java_string(&right)?);
                let id = self
                    .session
                    .create_string(&text)
                    .map_err(|error| format!("cannot create the concatenated string: {error}"))?;
                return Ok(Resolved::Value(JValue::Obj { tag: b's', id }));
            }
        }
        let value = self.apply_binary(op, &left, &right)?;
        Ok(Resolved::Value(value))
    }

    fn is_string_value(&mut self, value: &JValue) -> Result<bool, String> {
        match value {
            JValue::Obj { id, .. } => Ok(self
                .session
                .object_signature(*id)
                .is_some_and(|signature| signature == "Ljava/lang/String;")),
            _ => Ok(false),
        }
    }

    fn to_java_string(&mut self, value: &JValue) -> Result<String, String> {
        match value {
            JValue::Null | JValue::Void => Ok("null".to_owned()),
            JValue::Obj { id, .. } => {
                let signature = self.session.object_signature(*id).unwrap_or_default();
                if signature == "Ljava/lang/String;" {
                    return self.session.read_string(*id);
                }
                let thread_id = self.thread_id;
                let called = self.session.invoke_object_named_raw(
                    thread_id,
                    *id,
                    "toString",
                    Vec::new(),
                    Duration::from_secs(3),
                );
                match called {
                    Ok(JValue::Obj { id: string_id, .. }) => {
                        if let Ok(text) = self.session.read_string(string_id) {
                            return Ok(text);
                        }
                    }
                    _ => {}
                }
                Ok(format_value(self.session, value, None).0)
            }
            _ => Ok(format_value(self.session, value, None).0),
        }
    }

    fn apply_binary(
        &mut self,
        op: &BinOp,
        left: &JValue,
        right: &JValue,
    ) -> Result<JValue, String> {
        match op {
            BinOp::Eq | BinOp::Ne => {
                let equal = match (left, right) {
                    (JValue::Null, JValue::Null) => true,
                    (JValue::Null, JValue::Obj { .. }) | (JValue::Obj { .. }, JValue::Null) => {
                        false
                    }
                    (JValue::Obj { id: a, .. }, JValue::Obj { id: b, .. }) => {
                        if self.is_boxed_object(*a)? || self.is_boxed_object(*b)? {
                            // One or both boxed: unbox when the other is primitive, else identity.
                            *a == *b
                        } else {
                            *a == *b
                        }
                    }
                    _ => {
                        let (a, ak) = self.primitive_value(left)?;
                        let (b, bk) = self.primitive_value(right)?;
                        if ak == "Z" || bk == "Z" {
                            let av = matches!(a, JValue::Bool(true));
                            let bv = matches!(b, JValue::Bool(true));
                            av == bv
                        } else {
                            let promoted = self.promote_pair(&a, &ak, &b, &bk)?;
                            let (a, b) = promoted;
                            compare_numeric(&a, &b, |x, y| x == y)
                        }
                    }
                };
                Ok(JValue::Bool(if matches!(op, BinOp::Eq) {
                    equal
                } else {
                    !equal
                }))
            }
            BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge => {
                let (a, ak) = self.primitive_value(left)?;
                let (b, bk) = self.primitive_value(right)?;
                let (a, b) = self.promote_pair(&a, &ak, &b, &bk)?;
                let result = match op {
                    BinOp::Lt => compare_numeric(&a, &b, |x, y| x < y),
                    BinOp::Gt => compare_numeric(&a, &b, |x, y| x > y),
                    BinOp::Le => compare_numeric(&a, &b, |x, y| x <= y),
                    _ => compare_numeric(&a, &b, |x, y| x >= y),
                };
                Ok(JValue::Bool(result))
            }
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => {
                let (a, ak) = self.primitive_value(left)?;
                let (b, bk) = self.primitive_value(right)?;
                let (a, b) = self.promote_pair(&a, &ak, &b, &bk)?;
                match &a {
                    JValue::Double(x) => {
                        let y = b.as_f64().unwrap_or(0.0);
                        let value = match op {
                            BinOp::Add => x + y,
                            BinOp::Sub => x - y,
                            BinOp::Mul => x * y,
                            BinOp::Div => x / y,
                            _ => x % y,
                        };
                        Ok(JValue::Double(value))
                    }
                    JValue::Float(x) => {
                        let y = b.as_f64().unwrap_or(0.0) as f32;
                        let value = match op {
                            BinOp::Add => x + y,
                            BinOp::Sub => x - y,
                            BinOp::Mul => x * y,
                            BinOp::Div => x / y,
                            _ => x % y,
                        };
                        Ok(JValue::Float(value))
                    }
                    JValue::Long(x) => {
                        let y = b.as_i64().unwrap_or(0);
                        let value = match op {
                            BinOp::Add => x.wrapping_add(y),
                            BinOp::Sub => x.wrapping_sub(y),
                            BinOp::Mul => x.wrapping_mul(y),
                            BinOp::Div => {
                                if y == 0 {
                                    return Err(
                                        "java.lang.ArithmeticException: / by zero".to_owned()
                                    );
                                }
                                x.wrapping_div(y)
                            }
                            _ => {
                                if y == 0 {
                                    return Err(
                                        "java.lang.ArithmeticException: / by zero".to_owned()
                                    );
                                }
                                x.wrapping_rem(y)
                            }
                        };
                        Ok(JValue::Long(value))
                    }
                    _ => {
                        let x = a.as_i64().unwrap_or(0) as i32;
                        let y = b.as_i64().unwrap_or(0) as i32;
                        let value = match op {
                            BinOp::Add => x.wrapping_add(y),
                            BinOp::Sub => x.wrapping_sub(y),
                            BinOp::Mul => x.wrapping_mul(y),
                            BinOp::Div => {
                                if y == 0 {
                                    return Err(
                                        "java.lang.ArithmeticException: / by zero".to_owned()
                                    );
                                }
                                x.wrapping_div(y)
                            }
                            _ => {
                                if y == 0 {
                                    return Err(
                                        "java.lang.ArithmeticException: / by zero".to_owned()
                                    );
                                }
                                x.wrapping_rem(y)
                            }
                        };
                        Ok(JValue::Int(value))
                    }
                }
            }
            BinOp::And | BinOp::Or | BinOp::Xor => {
                let (a, ak) = self.primitive_value(left)?;
                let (b, bk) = self.primitive_value(right)?;
                if ak == "Z" && bk == "Z" {
                    let x = matches!(a, JValue::Bool(true));
                    let y = matches!(b, JValue::Bool(true));
                    return Ok(JValue::Bool(match op {
                        BinOp::And => x && y,
                        BinOp::Or => x || y,
                        _ => x ^ y,
                    }));
                }
                let (a, b) = self.promote_pair(&a, &ak, &b, &bk)?;
                match a {
                    JValue::Long(x) => {
                        let y = b.as_i64().unwrap_or(0);
                        Ok(JValue::Long(match op {
                            BinOp::And => x & y,
                            BinOp::Or => x | y,
                            _ => x ^ y,
                        }))
                    }
                    _ => {
                        let x = a.as_i64().unwrap_or(0) as i32;
                        let y = b.as_i64().unwrap_or(0) as i32;
                        Ok(JValue::Int(match op {
                            BinOp::And => x & y,
                            BinOp::Or => x | y,
                            _ => x ^ y,
                        }))
                    }
                }
            }
            BinOp::LShift | BinOp::RShift | BinOp::URShift => {
                let (a, ak) = self.primitive_value(left)?;
                let (b, _) = self.primitive_value(right)?;
                let shift = b.as_i64().unwrap_or(0);
                if ak == "J" {
                    let x = a.as_i64().unwrap_or(0);
                    let s = (shift & 0x3F) as u32;
                    Ok(JValue::Long(match op {
                        BinOp::LShift => x.wrapping_shl(s),
                        BinOp::RShift => x >> s,
                        _ => ((x as u64).wrapping_shr(s)) as i64,
                    }))
                } else {
                    let x = a.as_i64().unwrap_or(0) as i32;
                    let s = (shift & 0x1F) as u32;
                    Ok(JValue::Int(match op {
                        BinOp::LShift => x.wrapping_shl(s),
                        BinOp::RShift => x >> s,
                        _ => ((x as u32).wrapping_shr(s)) as i32,
                    }))
                }
            }
            _ => Err("unsupported operator".to_owned()),
        }
    }

    fn is_boxed_object(&mut self, object_id: u64) -> Result<bool, String> {
        Ok(self
            .session
            .object_signature(object_id)
            .is_some_and(|signature| is_boxed_signature(&signature)))
    }

    fn promote_pair(
        &self,
        a: &JValue,
        ak: &str,
        b: &JValue,
        bk: &str,
    ) -> Result<(JValue, JValue), String> {
        let rank = |kind: &str| match kind {
            "D" => 4,
            "F" => 3,
            "J" => 2,
            _ => 1,
        };
        let target = if rank(ak) >= rank(bk) { ak } else { bk };
        let convert = |value: &JValue, kind: &str| -> Result<JValue, String> {
            self.convert_primitive(value, kind, target)
        };
        Ok((convert(a, ak)?, convert(b, bk)?))
    }

    fn eval_unary(&mut self, unary: &java_lang::ast::UnaryExpr) -> Result<Resolved, String> {
        match unary.op {
            UnaryOp::Not => {
                let value = self.eval_value(&unary.expr)?;
                let truth = self.session.truthy(&value)?;
                Ok(Resolved::Value(JValue::Bool(!truth)))
            }
            UnaryOp::Neg | UnaryOp::BitNot => {
                let value = self.eval_value(&unary.expr)?;
                let (prim, kind) = self.primitive_value(&value)?;
                let result = match (&unary.op, &prim) {
                    (UnaryOp::Neg, JValue::Double(v)) => JValue::Double(-v),
                    (UnaryOp::Neg, JValue::Float(v)) => JValue::Float(-v),
                    (UnaryOp::Neg, JValue::Long(v)) => JValue::Long(v.wrapping_neg()),
                    (UnaryOp::Neg, other) => {
                        JValue::Int((other.as_i64().unwrap_or(0) as i32).wrapping_neg())
                    }
                    (UnaryOp::BitNot, JValue::Long(v)) => JValue::Long(!v),
                    (UnaryOp::BitNot, other) => JValue::Int(!(other.as_i64().unwrap_or(0) as i32)),
                    _ => JValue::Int(0),
                };
                let _ = kind;
                Ok(Resolved::Value(result))
            }
            UnaryOp::PreInc | UnaryOp::PreDec | UnaryOp::PostInc | UnaryOp::PostDec => {
                let increment = matches!(unary.op, UnaryOp::PreInc | UnaryOp::PostInc);
                let prefix = matches!(unary.op, UnaryOp::PreInc | UnaryOp::PreDec);
                let (old, lvalue, descriptor) = self.eval_lvalue(&unary.expr)?;
                let (prim, kind) = self.primitive_value(&old)?;
                let new_value = match &prim {
                    JValue::Double(v) => JValue::Double(if increment { v + 1.0 } else { v - 1.0 }),
                    JValue::Float(v) => JValue::Float(if increment { v + 1.0 } else { v - 1.0 }),
                    JValue::Long(v) => JValue::Long(if increment {
                        v.wrapping_add(1)
                    } else {
                        v.wrapping_sub(1)
                    }),
                    other => {
                        let x = other.as_i64().unwrap_or(0) as i32;
                        let next = if increment {
                            x.wrapping_add(1)
                        } else {
                            x.wrapping_sub(1)
                        };
                        let _ = &descriptor;
                        match kind.as_str() {
                            "B" => JValue::Byte(next as i8),
                            "S" => JValue::Short(next as i16),
                            "C" => JValue::Char(next as u16),
                            _ => JValue::Int(next),
                        }
                    }
                };
                self.assign_lvalue(
                    &lvalue,
                    &descriptor_for_lvalue(&lvalue, &descriptor),
                    &new_value,
                )?;
                Ok(Resolved::Value(if prefix { new_value } else { old }))
            }
        }
    }

    fn eval_lvalue(&mut self, expr: &Expr) -> Result<(JValue, LValue, String), String> {
        match expr {
            Expr::Ident(ident) => {
                let name = &ident.name;
                if let Some((slot, descriptor)) = self.locals.get(name).cloned() {
                    let old = self.read_slot(slot, &descriptor)?;
                    return Ok((
                        old,
                        LValue::Slot {
                            slot,
                            descriptor: descriptor.clone(),
                        },
                        descriptor,
                    ));
                }
                if let Some((value, descriptor)) = self.virtuals.get(name).cloned() {
                    return Ok((
                        value.clone(),
                        LValue::Pattern { name: name.clone() },
                        descriptor.clone(),
                    ));
                }
                if self.pattern_vars.contains_key(name) {
                    let value = self.pattern_vars.get(name).cloned().unwrap_or(JValue::Null);
                    return Ok((
                        value,
                        LValue::Pattern { name: name.clone() },
                        "Ljava/lang/Object;".to_owned(),
                    ));
                }
                if let Some((field_id, field_class)) = self
                    .session
                    .find_field_in_hierarchy(self.frame.class_id, name)
                {
                    let field = self
                        .session
                        .fields_of(field_class)
                        .and_then(|fields| fields.into_iter().find(|field| field.id == field_id))
                        .ok_or_else(|| format!("cannot resolve field '{name}'"))?;
                    let old = if field.is_static() {
                        self.session
                            .get_static_fields(field_class, &[field.id])
                            .ok()
                            .and_then(|mut values| values.pop())
                            .unwrap_or(JValue::Null)
                    } else {
                        let this = self
                            .frame_this()
                            .and_then(|value| value.object_id())
                            .ok_or_else(|| "there is no 'this' for the field".to_owned())?;
                        self.session
                            .get_object_fields(this, &[field.id])
                            .ok()
                            .and_then(|mut values| values.pop())
                            .unwrap_or(JValue::Null)
                    };
                    let object = if field.is_static() {
                        None
                    } else {
                        self.frame_this().and_then(|value| value.object_id())
                    };
                    let descriptor = field.signature.clone();
                    return Ok((
                        old,
                        LValue::Field {
                            object,
                            class_id: field_class,
                            field_id: field.id,
                            descriptor: descriptor.clone(),
                        },
                        descriptor,
                    ));
                }
                Err(format!("cannot assign to unresolved name '{name}'"))
            }
            Expr::FieldAccess(access) => {
                let target = self.eval(&access.target)?;
                let field_name = &access.field.name;
                match target {
                    Resolved::Type(type_ref) => {
                        let class_id = type_ref
                            .id
                            .ok_or_else(|| format!("cannot resolve type '{}'", type_ref.name))?;
                        let (field_id, declaring) = self
                            .session
                            .find_field_in_hierarchy(class_id, field_name)
                            .ok_or_else(|| format!("cannot find field '{field_name}'"))?;
                        let field = self
                            .session
                            .fields_of(declaring)
                            .and_then(|fields| {
                                fields.into_iter().find(|field| field.id == field_id)
                            })
                            .ok_or_else(|| format!("cannot find field '{field_name}'"))?;
                        let old = self
                            .session
                            .get_static_fields(declaring, &[field_id])
                            .ok()
                            .and_then(|mut values| values.pop())
                            .unwrap_or(JValue::Null);
                        let descriptor = field.signature.clone();
                        Ok((
                            old,
                            LValue::Field {
                                object: None,
                                class_id: declaring,
                                field_id,
                                descriptor: descriptor.clone(),
                            },
                            descriptor,
                        ))
                    }
                    Resolved::Value(JValue::Obj { id, .. }) => {
                        let (_, type_id) = self
                            .session
                            .object_type(id)
                            .ok_or_else(|| "the object type is unknown".to_owned())?;
                        let (field_id, declaring) = self
                            .session
                            .find_field_in_hierarchy(type_id, field_name)
                            .ok_or_else(|| format!("cannot find field '{field_name}'"))?;
                        let field = self
                            .session
                            .fields_of(declaring)
                            .and_then(|fields| {
                                fields.into_iter().find(|field| field.id == field_id)
                            })
                            .ok_or_else(|| format!("cannot find field '{field_name}'"))?;
                        let old = self
                            .session
                            .get_object_fields(id, &[field_id])
                            .ok()
                            .and_then(|mut values| values.pop())
                            .unwrap_or(JValue::Null);
                        let descriptor = field.signature.clone();
                        Ok((
                            old,
                            LValue::Field {
                                object: Some(id),
                                class_id: declaring,
                                field_id,
                                descriptor: descriptor.clone(),
                            },
                            descriptor,
                        ))
                    }
                    Resolved::Value(_) => {
                        Err(format!("cannot assign field '{field_name}' on this value"))
                    }
                }
            }
            Expr::ArrayAccess(access) => {
                let array = self.eval_value(&access.array)?;
                let index = self.eval_int(&access.index)?;
                let array_id = array.object_id().ok_or_else(|| {
                    "java.lang.NullPointerException: the array is null".to_owned()
                })?;
                let signature = self
                    .session
                    .object_signature(array_id)
                    .unwrap_or_else(|| "[Ljava/lang/Object;".to_owned());
                let element = signature
                    .strip_prefix('[')
                    .unwrap_or("Ljava/lang/Object;")
                    .to_owned();
                let len = self.session.array_length(array_id).unwrap_or(0);
                if index < 0 || index >= len {
                    return Err(format!(
                        "java.lang.ArrayIndexOutOfBoundsException: Index {index} out of bounds for length {len}"
                    ));
                }
                let old = self
                    .session
                    .array_get(array_id, index, 1)
                    .ok()
                    .and_then(|mut values| values.pop())
                    .unwrap_or(JValue::Null);
                Ok((
                    old,
                    LValue::Array {
                        array_id,
                        index,
                        element_descriptor: element.clone(),
                    },
                    element,
                ))
            }
            _ => Err("the expression cannot be assigned to".to_owned()),
        }
    }

    fn assign_lvalue(
        &mut self,
        lvalue: &LValue,
        descriptor: &str,
        value: &JValue,
    ) -> Result<(), String> {
        match lvalue {
            LValue::Slot { slot, descriptor } => {
                let converted = self.convert_value(value, descriptor)?;
                let tag = descriptor_tag(descriptor);
                let tagged = tag_for(tag, &converted);
                self.session.ensure_frame_current(&mut self.frame);
                let mut builder = self.session.builder();
                builder
                    .object_id(self.frame.thread_id)
                    .frame_id(self.frame.frame_id)
                    .u32(1)
                    .i32(*slot)
                    .value(&tagged);
                let result = self
                    .session
                    .call_string(16, 2, builder.into_vec())
                    .map(|_| ());
                self.local_values = None;
                result
            }
            LValue::Field {
                object,
                class_id,
                field_id,
                descriptor,
            } => {
                let converted = self.convert_value(value, descriptor)?;
                let tag = descriptor_tag(descriptor);
                if let Some(object_id) = object {
                    self.session
                        .set_object_field(*object_id, *field_id, &converted, tag)
                } else {
                    self.session
                        .set_static_field(*class_id, *field_id, &converted, tag)
                }
            }
            LValue::Array {
                array_id,
                index,
                element_descriptor,
            } => {
                let converted = self.convert_value(value, element_descriptor)?;
                let tag = descriptor_tag(element_descriptor);
                self.session.array_set(*array_id, *index, &converted, tag)
            }
            LValue::Pattern { name } => {
                let converted = self.convert_value(value, descriptor)?;
                if self.virtuals.contains_key(name) {
                    let existing = self.virtuals.get(name).cloned();
                    let descriptor = existing
                        .map(|(_, descriptor)| descriptor)
                        .unwrap_or_default();
                    self.virtuals.insert(name.clone(), (converted, descriptor));
                } else {
                    self.pattern_vars.insert(name.clone(), converted);
                }
                Ok(())
            }
        }
    }

    fn eval_assign(&mut self, assign: &java_lang::ast::AssignExpr) -> Result<Resolved, String> {
        let (old, lvalue, descriptor) = match &assign.target {
            AssignTarget::Ident(ident) => {
                let expr = Expr::Ident(ident.clone());
                self.eval_lvalue(&expr)?
            }
            AssignTarget::FieldAccess(access) => {
                let expr = Expr::FieldAccess(access.clone());
                self.eval_lvalue(&expr)?
            }
            AssignTarget::ArrayAccess(access) => {
                let expr = Expr::ArrayAccess(access.clone());
                self.eval_lvalue(&expr)?
            }
        };
        let rhs = self.eval_value(&assign.value)?;
        let result = match &assign.op.op {
            AssignOp::Assign => {
                let converted = self.convert_value(&rhs, &descriptor)?;
                self.assign_lvalue(&lvalue, &descriptor, &converted)?;
                converted
            }
            op => {
                let binary_op = match op {
                    AssignOp::AddAssign => BinOp::Add,
                    AssignOp::SubAssign => BinOp::Sub,
                    AssignOp::MulAssign => BinOp::Mul,
                    AssignOp::DivAssign => BinOp::Div,
                    AssignOp::RemAssign => BinOp::Rem,
                    AssignOp::AndAssign => BinOp::And,
                    AssignOp::OrAssign => BinOp::Or,
                    AssignOp::XorAssign => BinOp::Xor,
                    AssignOp::LShiftAssign => BinOp::LShift,
                    AssignOp::RShiftAssign => BinOp::RShift,
                    AssignOp::URShiftAssign => BinOp::URShift,
                    AssignOp::Assign => unreachable!(),
                };
                let result = if matches!(binary_op, BinOp::Add)
                    && (self.is_string_value(&old)? || self.is_string_value(&rhs)?)
                {
                    let mut text = self.to_java_string(&old)?;
                    text.push_str(&self.to_java_string(&rhs)?);
                    let id = self.session.create_string(&text)?;
                    JValue::Obj { tag: b's', id }
                } else {
                    self.apply_binary(&binary_op, &old, &rhs)?
                };
                let converted = self.convert_value_narrowing(&result, &descriptor)?;
                self.assign_lvalue(&lvalue, &descriptor, &converted)?;
                converted
            }
        };
        let _ = descriptor_for_lvalue(&lvalue, &descriptor);
        Ok(Resolved::Value(result))
    }

    fn eval_int(&mut self, expr: &Expr) -> Result<i32, String> {
        let value = self.eval_value(expr)?;
        let (prim, _) = self.primitive_value(&value)?;
        let number = prim
            .as_i64()
            .ok_or_else(|| "an index must be an integer".to_owned())?;
        Ok(number as i32)
    }

    fn eval_new(&mut self, new_class: &java_lang::ast::NewClassExpr) -> Result<Resolved, String> {
        if new_class.body.is_some() {
            return Err("anonymous classes are not supported in debugger expressions".to_owned());
        }
        let class_name = path_text(&new_class.class_type);
        let args: Vec<JValue> = {
            let mut values = Vec::with_capacity(new_class.args.len());
            for arg in &new_class.args {
                values.push(self.eval_value(arg)?);
            }
            values
        };
        if let Some(info) = self.oracle_call(new_class.class_type.last_ident().span()) {
            if let Some(owner_id) = self.session.resolve_type_owner(&info.owner_key) {
                if let Some(constructor) = self
                    .session
                    .find_constructor_exact(owner_id, &info.erased_params)
                {
                    let varargs = constructor.mods & 0x0080 != 0;
                    let (call_args, descriptors) =
                        self.prepare_arguments(&constructor, &args, varargs)?;
                    let mut pairs: Vec<(&str, JValue)> = Vec::new();
                    for (descriptor, value) in descriptors.iter().zip(call_args.iter()) {
                        pairs.push((descriptor.as_str(), value.clone()));
                    }
                    self.session.eval_depth += 1;
                    self.session.suppress_events = true;
                    let result = self.session.new_instance_raw_with_timeout(
                        owner_id,
                        self.thread_id,
                        constructor.id,
                        pairs,
                        EVAL_TIMEOUT,
                    );
                    self.session.eval_depth -= 1;
                    self.session.suppress_events = self.session.eval_depth > 0;
                    let (new_object, exception) = result?;
                    if !matches!(exception, JValue::Null | JValue::Void) {
                        return Err(self
                            .session
                            .exception_text(exception.object_id().unwrap_or(0)));
                    }
                    return Ok(Resolved::Value(new_object));
                }
            }
        }
        let type_ref = self
            .resolve_type_name(&class_name)?
            .ok_or_else(|| format!("cannot resolve class '{class_name}'"))?;
        let class_id = type_ref
            .id
            .ok_or_else(|| format!("cannot resolve class '{class_name}'"))?;
        let candidates = self.session.methods_of(class_id).unwrap_or_default();
        let mut best: Option<(JdwpMethod, u64, bool)> = None;
        let mut varargs_best: Option<(JdwpMethod, u64, bool)> = None;
        for method in candidates
            .into_iter()
            .filter(|method| method.name == "<init>")
        {
            let is_varargs = method.mods & 0x0080 != 0;
            if method.params.len() == args.len() {
                if let Some(score) = self.score_call(&method, &args)? {
                    if best
                        .as_ref()
                        .is_none_or(|(_, best_score, _)| score > *best_score)
                    {
                        best = Some((method, score, false));
                    }
                }
            } else if is_varargs
                && !method.params.is_empty()
                && args.len() + 1 >= method.params.len()
            {
                let fixed = method.params.len() - 1;
                if let Some(score) = self.score_varargs(&method, &args, fixed)? {
                    if varargs_best
                        .as_ref()
                        .is_none_or(|(_, best_score, _)| score > *best_score)
                    {
                        varargs_best = Some((method, score, true));
                    }
                }
            }
        }
        let Some((constructor, _, varargs)) = best.or(varargs_best) else {
            return Err(format!(
                "no suitable constructor for '{}' with the given arguments",
                type_ref.name
            ));
        };
        let (call_args, descriptors) = self.prepare_arguments(&constructor, &args, varargs)?;
        let mut pairs: Vec<(&str, JValue)> = Vec::new();
        for (descriptor, value) in descriptors.iter().zip(call_args.iter()) {
            pairs.push((descriptor.as_str(), value.clone()));
        }
        self.session.eval_depth += 1;
        self.session.suppress_events = true;
        let result = self.session.new_instance_raw_with_timeout(
            class_id,
            self.thread_id,
            constructor.id,
            pairs,
            EVAL_TIMEOUT,
        );
        self.session.eval_depth -= 1;
        self.session.suppress_events = self.session.eval_depth > 0;
        let (new_object, exception) = result?;
        if !matches!(exception, JValue::Null | JValue::Void) {
            return Err(self
                .session
                .exception_text(exception.object_id().unwrap_or(0)));
        }
        Ok(Resolved::Value(new_object))
    }

    fn eval_array_new(
        &mut self,
        array_new: &java_lang::ast::ArrayNewExpr,
    ) -> Result<Resolved, String> {
        let base = self.type_descriptor(&array_new.elem_type)?;
        let mut dimensions: Vec<i32> = Vec::new();
        for dim in &array_new.dim_exprs {
            dimensions.push(self.eval_int(&dim.expr)?);
        }
        let total_dims = dimensions.len()
            + array_new.dims.len()
            + usize::from(
                array_new.initializer.is_some()
                    && dimensions.is_empty()
                    && array_new.dims.is_empty(),
            );
        let total_dims = total_dims.max(1);
        let mut component = base.clone();
        for _ in 0..total_dims.saturating_sub(1) {
            component = format!("[{component}");
        }
        let descriptor = format!("[{component}");
        if let Some(init) = &array_new.initializer {
            let value = self.eval_array_init_expr(init, &descriptor)?;
            return Ok(Resolved::Value(value));
        }
        let array = self.create_multidim_array(&descriptor, &dimensions, 0)?;
        Ok(Resolved::Value(array))
    }

    fn create_multidim_array(
        &mut self,
        descriptor: &str,
        dimensions: &[i32],
        depth: usize,
    ) -> Result<JValue, String> {
        let length = dimensions.get(depth).copied().unwrap_or(0);
        let array_type = self
            .session
            .resolve_class(descriptor)
            .ok_or_else(|| format!("cannot load the array type {descriptor}"))?;
        let array = self
            .session
            .new_array_raw(array_type, length)
            .ok_or_else(|| "cannot allocate an array in the debuggee".to_owned())?;
        let array_id = array
            .object_id()
            .ok_or_else(|| "the array allocation failed".to_owned())?;
        if dimensions.len() > depth + 1 {
            let child_descriptor = descriptor
                .strip_prefix('[')
                .unwrap_or(descriptor)
                .to_owned();
            let child_tag = descriptor_tag(&child_descriptor);
            for index in 0..length {
                let child = self.create_multidim_array(&child_descriptor, dimensions, depth + 1)?;
                self.session.array_set(array_id, index, &child, child_tag)?;
            }
        }
        Ok(array)
    }

    fn eval_switch_expr(
        &mut self,
        switch_expr: &java_lang::ast::SwitchExpr,
    ) -> Result<Resolved, String> {
        let result_desc = self
            .oracle_type_for_expr(switch_expr.span())
            .and_then(|name| self.descriptor_from_type_name(&name));
        let selector = self.eval_value(&switch_expr.selector)?;
        for arm in &switch_expr.cases {
            match arm {
                java_lang::ast::SwitchArm::Expr(case, _, expr) => {
                    if self.case_matches(case, &selector)? {
                        let resolved = self.eval(expr)?;
                        return self.convert_switch_result(resolved, result_desc.as_deref());
                    }
                }
                java_lang::ast::SwitchArm::Block(case, _, block) => {
                    if self.case_matches(case, &selector)? {
                        let value = self.eval_block(block)?;
                        return self
                            .convert_switch_result(Resolved::Value(value), result_desc.as_deref());
                    }
                }
                java_lang::ast::SwitchArm::Throw(case, _, expr) => {
                    if self.case_matches(case, &selector)? {
                        let _ = self.eval(expr)?;
                        return Err("java.lang.Throwable was thrown".to_owned());
                    }
                }
                java_lang::ast::SwitchArm::Colon(_, _) => {
                    return Err(
                        "colon switch expressions are not supported in evaluation".to_owned()
                    );
                }
            }
        }
        Err("no switch case matched".to_owned())
    }

    fn convert_switch_result(
        &mut self,
        resolved: Resolved,
        descriptor: Option<&str>,
    ) -> Result<Resolved, String> {
        match (resolved, descriptor) {
            (Resolved::Value(value), Some(descriptor)) if !matches!(value, JValue::Void) => {
                let converted = self.convert_value(&value, descriptor)?;
                Ok(Resolved::Value(converted))
            }
            (resolved, _) => Ok(resolved),
        }
    }

    fn case_matches(
        &mut self,
        case: &java_lang::ast::SwitchCase,
        selector: &JValue,
    ) -> Result<bool, String> {
        match case {
            java_lang::ast::SwitchCase::Default { .. } => Ok(true),
            java_lang::ast::SwitchCase::CaseNull { .. } => Ok(matches!(selector, JValue::Null)),
            java_lang::ast::SwitchCase::CaseValues { values, .. } => {
                let selector_string = match selector {
                    JValue::Obj { id, .. } => {
                        let signature = self.session.object_signature(*id).unwrap_or_default();
                        if signature == "Ljava/lang/String;" {
                            self.session.read_string(*id).ok()
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                for value in values {
                    let case_value = self.eval_value(value)?;
                    if let Some(left) = &selector_string
                        && let JValue::Obj { id, .. } = &case_value
                    {
                        let signature = self.session.object_signature(*id).unwrap_or_default();
                        if signature == "Ljava/lang/String;"
                            && self.session.read_string(*id).ok().as_deref() == Some(left.as_str())
                        {
                            return Ok(true);
                        }
                        continue;
                    }
                    if matches!(
                        self.apply_binary(&BinOp::Eq, selector, &case_value)?,
                        JValue::Bool(true)
                    ) {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            _ => Err("pattern switch cases are not supported in evaluation".to_owned()),
        }
    }
}

fn primitive_widens_rt(from: &str, to: &str) -> bool {
    matches!(
        (from, to),
        ("B", "S" | "I" | "J" | "F" | "D")
            | ("S", "I" | "J" | "F" | "D")
            | ("C", "I" | "J" | "F" | "D")
            | ("I", "J" | "F" | "D")
            | ("J", "F" | "D")
            | ("F", "D")
    )
}

fn wrapper_primitive_kind(descriptor: &str) -> Option<&'static str> {
    Some(match descriptor {
        "Ljava/lang/Boolean;" => "Z",
        "Ljava/lang/Byte;" => "B",
        "Ljava/lang/Character;" => "C",
        "Ljava/lang/Short;" => "S",
        "Ljava/lang/Integer;" => "I",
        "Ljava/lang/Long;" => "J",
        "Ljava/lang/Float;" => "F",
        "Ljava/lang/Double;" => "D",
        _ => return None,
    })
}

fn runtime_integral_constant(kind: &str, value: &JValue) -> Option<i64> {
    if !matches!(kind, "B" | "S" | "C" | "I") {
        return None;
    }
    match value {
        JValue::Byte(value) => Some(i64::from(*value)),
        JValue::Short(value) => Some(i64::from(*value)),
        JValue::Char(value) => Some(i64::from(*value)),
        JValue::Int(value) => Some(i64::from(*value)),
        _ => None,
    }
}

fn runtime_constant_narrow_fits(value: i64, target: &str) -> bool {
    match target {
        "B" => (i64::from(i8::MIN)..=i64::from(i8::MAX)).contains(&value),
        "S" => (i64::from(i16::MIN)..=i64::from(i16::MAX)).contains(&value),
        "C" => (0..=i64::from(u16::MAX)).contains(&value),
        _ => false,
    }
}

fn primitive_descriptor(name: &str) -> Option<&'static str> {
    Some(match name {
        "boolean" => "Z",
        "byte" => "B",
        "short" => "S",
        "char" => "C",
        "int" => "I",
        "long" => "J",
        "float" => "F",
        "double" => "D",
        _ => return None,
    })
}

fn descriptor_for_lvalue(lvalue: &LValue, fallback: &str) -> String {
    match lvalue {
        LValue::Slot { descriptor, .. }
        | LValue::Field { descriptor, .. }
        | LValue::Array {
            element_descriptor: descriptor,
            ..
        } => descriptor.clone(),
        LValue::Pattern { .. } => fallback.to_owned(),
    }
}

fn tag_for(tag: u8, value: &JValue) -> JValue {
    match value {
        JValue::Obj { id, .. } => JValue::Obj { tag, id: *id },
        JValue::Null => JValue::Null,
        other => other.clone(),
    }
}

fn is_boxed_signature(signature: &str) -> bool {
    matches!(
        signature,
        "Ljava/lang/Boolean;"
            | "Ljava/lang/Byte;"
            | "Ljava/lang/Character;"
            | "Ljava/lang/Short;"
            | "Ljava/lang/Integer;"
            | "Ljava/lang/Long;"
            | "Ljava/lang/Float;"
            | "Ljava/lang/Double;"
    )
}

fn wrapper_signature(kind: &str) -> &'static str {
    match kind {
        "Z" => "Ljava/lang/Boolean;",
        "B" => "Ljava/lang/Byte;",
        "C" => "Ljava/lang/Character;",
        "S" => "Ljava/lang/Short;",
        "I" => "Ljava/lang/Integer;",
        "J" => "Ljava/lang/Long;",
        "F" => "Ljava/lang/Float;",
        "D" => "Ljava/lang/Double;",
        _ => "Ljava/lang/Object;",
    }
}

fn compare_numeric(a: &JValue, b: &JValue, test: impl Fn(f64, f64) -> bool) -> bool {
    match (a, b) {
        (JValue::Double(x), JValue::Double(y)) => test(*x, *y),
        (JValue::Float(x), JValue::Float(y)) => test(f64::from(*x), f64::from(*y)),
        (JValue::Long(x), JValue::Long(y)) => test(*x as f64, *y as f64),
        _ => test(
            a.as_i64().unwrap_or(0) as f64,
            b.as_i64().unwrap_or(0) as f64,
        ),
    }
}

fn parse_int_literal(text: &str) -> Result<JValue, String> {
    let cleaned = text.replace('_', "");
    let lower = cleaned.to_ascii_lowercase();
    let is_long = lower.ends_with('l');
    let body = if is_long {
        &lower[..lower.len() - 1]
    } else {
        &lower[..]
    };
    let (radix, digits) = if let Some(rest) = body.strip_prefix("0x") {
        (16, rest)
    } else if let Some(rest) = body.strip_prefix("0b") {
        (2, rest)
    } else if body.len() > 1 && body.starts_with('0') {
        (8, &body[1..])
    } else {
        (10, body)
    };
    let value = u64::from_str_radix(digits, radix)
        .map_err(|_| format!("invalid integer literal '{text}'"))?;
    if is_long {
        Ok(JValue::Long(value as i64))
    } else if value <= i32::MAX as u64 {
        Ok(JValue::Int(value as i32))
    } else if value <= u32::MAX as u64 {
        Ok(JValue::Int(value as u32 as i32))
    } else {
        Ok(JValue::Long(value as i64))
    }
}

fn parse_float_literal(text: &str) -> Result<JValue, String> {
    let cleaned = text.replace('_', "");
    let lower = cleaned.to_ascii_lowercase();
    if lower.ends_with('f') {
        let body = &cleaned[..cleaned.len() - 1];
        let value = body
            .parse::<f32>()
            .map_err(|_| format!("invalid float literal '{text}'"))?;
        Ok(JValue::Float(value))
    } else {
        let body = if lower.ends_with('d') {
            &cleaned[..cleaned.len() - 1]
        } else {
            &cleaned[..]
        };
        let value = body
            .parse::<f64>()
            .map_err(|_| format!("invalid float literal '{text}'"))?;
        Ok(JValue::Double(value))
    }
}

fn dotted_path(access: &java_lang::ast::FieldAccessExpr) -> Option<String> {
    let mut parts = vec![access.field.name.clone()];
    let mut current = access.target.as_ref();
    loop {
        match current {
            Expr::Ident(ident) => {
                parts.push(ident.name.clone());
                parts.reverse();
                return Some(parts.join("."));
            }
            Expr::FieldAccess(inner) => {
                parts.push(inner.field.name.clone());
                current = inner.target.as_ref();
            }
            _ => return None,
        }
    }
}

fn parse_eval_input_cached(
    session: &mut Session,
    text: &str,
) -> Result<(Option<Expr>, Option<Vec<Stmt>>), String> {
    if let Some((expr, statements)) = session.eval_parse_cache.get(text) {
        return Ok((expr.clone(), statements.clone()));
    }
    let parsed = parse_eval_input(text)?;
    if session.eval_parse_cache.len() >= 256 {
        session.eval_parse_cache.clear();
    }
    session
        .eval_parse_cache
        .insert(text.to_owned(), (parsed.0.clone(), parsed.1.clone()));
    Ok(parsed)
}

/// Expression wrapper: parses either one expression or a short block of statements.
fn parse_eval_input(text: &str) -> Result<(Option<Expr>, Option<Vec<Stmt>>), String> {
    let expression_source = format!("{EXPR_PREFIX}{text}{EXPR_SUFFIX}");
    if let Some(expr) = parse_expression_wrapper(&expression_source) {
        return Ok((Some(expr), None));
    }
    let statement_source = format!("{STMT_PREFIX}{text}{STMT_SUFFIX}");
    if let Some(statements) = parse_statements_wrapper(&statement_source) {
        return Ok((None, Some(statements)));
    }
    Err(format!("cannot parse expression: {text}"))
}

fn parse_expression_wrapper(source: &str) -> Option<Expr> {
    let (parsed, issue) = crate::resilient::parse_repaired_checked(source);
    let parsed = parsed?;
    if issue.is_some() {
        return None;
    }
    let method = first_method(&parsed.unit)?;
    let block = method.body.as_ref()?;
    for stmt in &block.stmts {
        if let Stmt::LocalVarDecl(decl) = stmt {
            if let Some(declarator) = decl.declarators.first() {
                return declarator.initializer.clone();
            }
        }
    }
    None
}

fn parse_statements_wrapper(source: &str) -> Option<Vec<Stmt>> {
    let (parsed, issue) = crate::resilient::parse_repaired_checked(source);
    let parsed = parsed?;
    if issue.is_some() {
        return None;
    }
    let method = first_method(&parsed.unit)?;
    method.body.as_ref().map(|block| block.stmts.clone())
}

fn first_method(unit: &CompilationUnit) -> Option<java_lang::ast::MethodDecl> {
    let decls = match &unit.kind {
        java_lang::ast::CompilationUnitKind::Ordinary { type_decls, .. } => type_decls,
        _ => return None,
    };
    for decl in decls {
        if let java_lang::ast::TypeDecl::Class(class) = decl {
            for member in &class.body.declarations {
                if let java_lang::ast::ClassBodyDecl::Method(method) = member {
                    return Some(method.clone());
                }
            }
        }
    }
    None
}

/// Formats a value for DAP: text plus its Java type name.
pub(super) fn format_value(
    session: &mut Session,
    value: &JValue,
    type_hint: Option<&str>,
) -> (String, String) {
    format_value_depth(session, value, type_hint, 0)
}

fn format_value_depth(
    session: &mut Session,
    value: &JValue,
    type_hint: Option<&str>,
    depth: usize,
) -> (String, String) {
    if depth > 4 {
        return ("...".to_owned(), type_hint.unwrap_or("Object").to_owned());
    }
    match value {
        JValue::Void => ("void".to_owned(), "void".to_owned()),
        JValue::Bool(value) => (
            if *value { "true" } else { "false" }.to_owned(),
            "boolean".to_owned(),
        ),
        JValue::Byte(value) => (value.to_string(), "byte".to_owned()),
        JValue::Short(value) => (value.to_string(), "short".to_owned()),
        JValue::Int(value) => (value.to_string(), "int".to_owned()),
        JValue::Long(value) => (
            format!("{value}L").trim_end_matches('L').to_owned(),
            "long".to_owned(),
        ),
        JValue::Float(value) => (
            if session.hex_values {
                super::format::format_java_float_hex(*value)
            } else {
                super::format::format_java_float(*value)
            },
            "float".to_owned(),
        ),
        JValue::Double(value) => (
            if session.hex_values {
                super::format::format_java_double_hex(*value)
            } else {
                super::format::format_java_double(*value)
            },
            "double".to_owned(),
        ),
        JValue::Char(value) => (
            char::from_u32(u32::from(*value))
                .unwrap_or('\u{FFFD}')
                .to_string(),
            "char".to_owned(),
        ),
        JValue::Null => (
            "null".to_owned(),
            type_hint
                .map(jvm_type_to_name)
                .unwrap_or_else(|| "null".to_owned()),
        ),
        JValue::Obj { id, .. } => {
            let signature = session
                .object_signature(*id)
                .unwrap_or_else(|| "Ljava/lang/Object;".to_owned());
            let type_name = jvm_type_to_name(&signature);
            if signature == "Ljava/lang/String;" {
                let text = session.read_string(*id).unwrap_or_default();
                return (format!("\"{text}\""), type_name);
            }
            if is_boxed_signature(&signature) {
                // Read the boxed value directly from its field so displaying variables
                // does not invoke methods in the debuggee.
                if let Some((_, type_id)) = session.object_type(*id)
                    && let Some((field_id, _)) = session.find_field_in_hierarchy(type_id, "value")
                    && let Ok(mut values) = session.get_object_fields(*id, &[field_id])
                    && let Some(inner) = values.pop()
                {
                    let (text, _) = format_value_depth(session, &inner, None, depth + 1);
                    return (
                        format!("{type_name}@{:x} \"{text}\"", short_id(*id)),
                        type_name,
                    );
                }
            }
            if let Some((_, type_id)) = session.object_type(*id) {
                if let Some(superclass) = session.superclass_of(type_id) {
                    let super_sig = session.class_signature(superclass).unwrap_or_default();
                    if super_sig == "Ljava/lang/Enum;" {
                        if let Some((field_id, _)) =
                            session.find_field_in_hierarchy(type_id, "name")
                            && let Ok(mut values) = session.get_object_fields(*id, &[field_id])
                        {
                            if let Some(JValue::Obj { id: name_id, .. }) = values.pop() {
                                if let Ok(name) = session.read_string(name_id) {
                                    return (
                                        format!("{type_name}@{:x} \"{name}\"", short_id(*id)),
                                        type_name,
                                    );
                                }
                            }
                        }
                    }
                }
            }
            if signature.starts_with('[') {
                let len = session.array_length(*id).unwrap_or(0);
                return (
                    format!("{type_name}@{:x} ({len})", short_id(*id)),
                    type_name,
                );
            }
            (format!("{type_name}@{:x}", short_id(*id)), type_name)
        }
    }
}

fn short_id(id: u64) -> u64 {
    id & 0xffff_ffff
}

fn unescape_java(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch != '\\' || i + 1 >= chars.len() {
            out.push(ch);
            i += 1;
            continue;
        }
        i += 1;
        let next = chars[i];
        i += 1;
        match next {
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'b' => out.push('\u{0008}'),
            'r' => out.push('\r'),
            'f' => out.push('\u{000c}'),
            's' => out.push(' '),
            '"' => out.push('"'),
            '\'' => out.push('\''),
            '\\' => out.push('\\'),
            'u' => {
                while i < chars.len() && chars[i] == 'u' {
                    i += 1;
                }
                let mut value = 0u32;
                let mut digits = 0;
                while i < chars.len() && digits < 4 {
                    if let Some(digit) = chars[i].to_digit(16) {
                        value = value * 16 + digit;
                        i += 1;
                        digits += 1;
                    } else {
                        break;
                    }
                }
                if let Some(decoded) = char::from_u32(value) {
                    out.push(decoded);
                }
            }
            d @ '0'..='7' => {
                let mut value = d.to_digit(8).unwrap_or(0);
                let mut digits = 1;
                while digits < 3 && i < chars.len() {
                    if let Some(digit) = chars[i].to_digit(8) {
                        value = value * 8 + digit;
                        i += 1;
                        digits += 1;
                    } else {
                        break;
                    }
                }
                if let Some(decoded) = char::from_u32(value) {
                    out.push(decoded);
                }
            }
            other => {
                out.push('\\');
                out.push(other);
            }
        }
    }
    out
}
