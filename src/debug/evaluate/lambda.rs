//! Compilation of lambdas and method references in debugger expressions into
//! classes that are defined in the debuggee.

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
    clippy::identity_op,
    clippy::io_other_error
)]

use std::collections::HashMap;

use java_lang::ast::{
    ArrayNewExpr, AssignOp, AssignTarget, BinOp, Block, CatchClause, Expr, ForInit, LambdaBody,
    LambdaExpr, LambdaParamName, LambdaParams, Lit, MethodCallExpr, MethodRefExpr, MethodRefTarget,
    NewClassExpr, Pattern, PrimitiveTypeKind, ReferenceType, Stmt, SwitchArm, SwitchCase,
    SwitchExpr, SwitchStmt, TryStmt, Type, UnaryOp, VariableDeclarator, YieldStmt,
};

use super::super::classwriter::*;
use super::super::oracle::{MethodRefInfo, MethodRefKind, Oracle};
use super::super::protocol::Value as JValue;
use super::super::session::{FrameRef, JdwpField, JdwpMethod, Session};
use super::{EVAL_TIMEOUT, EXPR_PREFIX, Env, EvalContext, path_text};

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub struct LambdaKey {
    pub expression: String,
    pub class_id: u64,
    pub method_id: u64,
    pub span_start: usize,
    pub span_end: usize,
}

#[derive(Clone, Debug)]
pub enum TopCapture {
    This,
    Local { slot: i32, signature: String },
    ValueExpr(Box<Expr>),
}

#[derive(Clone, Debug)]
pub struct CachedLambda {
    pub class_name: String,
    pub class_id: u64,
    pub constructor_id: u64,
    pub constructor_desc: String,
    pub captures: Vec<TopCapture>,
}

#[derive(Default)]
pub struct LambdaCache {
    pub entries: HashMap<LambdaKey, CachedLambda>,
    pub java_version: Option<u32>,
}

#[derive(Clone, Debug)]
struct GeneratedClass {
    name: String,
    bytes: Vec<u8>,
    constructor_desc: String,
    captures: Vec<TopCapture>,
    child_sources: Vec<ChildSource>,
}

struct Design {
    classes: Vec<GeneratedClass>,
    top: GeneratedClass,
}

impl Env<'_> {
    pub(super) fn eval_lambda_expr(&mut self, lambda: &LambdaExpr) -> Result<JValue, String> {
        let oracle = self.oracle.clone().ok_or_else(|| {
            "cannot determine the functional interface of a lambda here".to_owned()
        })?;
        let key = self.lambda_key(lambda.span);
        if let Some(cached) = self.session.lambda_cache.entries.get(&key) {
            let name = cached.class_name.clone();
            return self.instantiate_cached_lambda(&key, &name);
        }
        let target_name = span_type_in_oracle(&oracle, lambda.span);
        let frame = self.frame.clone();
        let package = package_of(&frame);
        let top_name = format!("{package}__ArroLambda${:016x}", hash_key(&key));
        let mut compiler = Compiler::new(
            self.session,
            &oracle,
            &frame,
            &self.ctx,
            &self.locals,
            &self.expr_text,
            top_name,
        );
        let design = compiler.compile_lambda_top(lambda, &target_name)?;
        drop(compiler);
        self.install_design(key, design)
    }

    pub(super) fn eval_method_ref_expr(
        &mut self,
        method_ref: &MethodRefExpr,
    ) -> Result<JValue, String> {
        let oracle = self.oracle.clone().ok_or_else(|| {
            "cannot determine the functional interface of a method reference here".to_owned()
        })?;
        let key = self.lambda_key(method_ref.span());
        if let Some(cached) = self.session.lambda_cache.entries.get(&key) {
            let name = cached.class_name.clone();
            return self.instantiate_cached_lambda(&key, &name);
        }
        let target_name = span_type_in_oracle(&oracle, method_ref.span());
        let frame = self.frame.clone();
        let package = package_of(&frame);
        let top_name = format!("{package}__ArroLambda${:016x}", hash_key(&key));
        let mut compiler = Compiler::new(
            self.session,
            &oracle,
            &frame,
            &self.ctx,
            &self.locals,
            &self.expr_text,
            top_name,
        );
        let design = compiler.compile_method_ref_top(method_ref, &target_name)?;
        drop(compiler);
        self.install_design(key, design)
    }

    fn lambda_key(&self, span: java_lang::Span) -> LambdaKey {
        LambdaKey {
            expression: self.expr_text.clone(),
            class_id: self.frame.class_id,
            method_id: self.frame.method_id,
            span_start: span.start(),
            span_end: span.end(),
        }
    }

    fn install_design(&mut self, key: LambdaKey, design: Design) -> Result<JValue, String> {
        self.define_generated_classes(&design.classes)?;
        let class_id = self.resolve_generated_class(&design.top.name)?;
        let constructor_id = self.generated_constructor(class_id, &design.top.constructor_desc)?;
        let cached = CachedLambda {
            class_name: design.top.name.clone(),
            class_id,
            constructor_id,
            constructor_desc: design.top.constructor_desc.clone(),
            captures: design.top.captures.clone(),
        };
        self.session
            .lambda_cache
            .entries
            .insert(key.clone(), cached);
        self.instantiate_cached_lambda(&key, &design.top.name)
    }

    fn instantiate_cached_lambda(
        &mut self,
        key: &LambdaKey,
        class_name: &str,
    ) -> Result<JValue, String> {
        let key = key.clone();
        let cached = self
            .session
            .lambda_cache
            .entries
            .get(&key)
            .cloned()
            .ok_or_else(|| "the generated lambda class is not cached".to_owned())?;
        if cached.class_name != class_name {
            return Err("the generated lambda class changed unexpectedly".to_owned());
        }
        let field_descs = parse_method_desc(&cached.constructor_desc).0;
        let mut args: Vec<JValue> = Vec::with_capacity(cached.captures.len());
        for (capture, desc) in cached.captures.iter().zip(field_descs.iter()) {
            let value = match capture {
                TopCapture::This => self.frame_this().ok_or_else(|| {
                    "there is no 'this' to capture in a static context".to_owned()
                })?,
                TopCapture::Local {
                    slot, signature, ..
                } => self.read_slot(*slot, signature)?,
                TopCapture::ValueExpr(expr) => {
                    self.oracle = self.session.oracle_cache.analyze_cached(
                        self.frame.source.as_deref(),
                        self.frame.line as i64,
                        &self.expr_text,
                    );
                    self.eval_value(expr)?
                }
            };
            let converted = convert_capture_value(self, &value, desc)?;
            args.push(converted);
        }
        let mut pairs: Vec<(&str, JValue)> = Vec::new();
        for (desc, value) in field_descs.iter().zip(args.into_iter()) {
            pairs.push((desc.as_str(), value));
        }
        self.session.eval_depth += 1;
        self.session.suppress_events = true;
        let result = self.session.new_instance_raw_with_timeout(
            cached.class_id,
            self.frame.thread_id,
            cached.constructor_id,
            pairs,
            EVAL_TIMEOUT,
        );
        self.session.eval_depth -= 1;
        self.session.suppress_events = self.session.eval_depth > 0;
        let (value, exception) = result?;
        if !matches!(exception, JValue::Null | JValue::Void) {
            return Err(self
                .session
                .exception_text(exception.object_id().unwrap_or(0)));
        }
        if let JValue::Obj { id, .. } = &value {
            let tag = self.session.class_tag(cached.class_id);
            self.session
                .object_types
                .insert(*id, (tag, cached.class_id));
        }
        Ok(value)
    }

    fn resolve_generated_class(&mut self, internal_name: &str) -> Result<u64, String> {
        let signature = format!("L{internal_name};");
        let ids = self.session.classes_by_signature(&signature)?;
        if let Some(id) = ids.first() {
            return Ok(*id);
        }
        if let Some(id) = self.session.resolve_class(internal_name) {
            return Ok(id);
        }
        Err(format!(
            "the debuggee did not load the generated lambda class {}",
            internal_name.replace('/', ".")
        ))
    }

    fn generated_constructor(&mut self, class_id: u64, desc: &str) -> Result<u64, String> {
        let methods = self
            .session
            .methods_of(class_id)
            .ok_or_else(|| "cannot read the generated lambda class methods".to_owned())?;
        methods
            .into_iter()
            .find(|method| method.name == "<init>" && method.signature == desc)
            .map(|method| method.id)
            .ok_or_else(|| "the generated lambda constructor was not found".to_owned())
    }

    fn define_generated_classes(&mut self, classes: &[GeneratedClass]) -> Result<(), String> {
        let version = self.java_feature_version()?;
        for class in classes {
            let signature = format!("L{};", class.name);
            if let Ok(ids) = self.session.classes_by_signature(&signature)
                && !ids.is_empty()
            {
                continue;
            }
            let bytes = self.create_byte_array(&class.bytes)?;
            let binary = class.name.replace('/', ".");
            if version >= 9 {
                self.define_with_lookup(&bytes)?;
            } else {
                self.define_with_classloader(&bytes, &binary)?;
            }
            let ids = self.session.classes_by_signature(&signature)?;
            if ids.is_empty() {
                return Err(format!(
                    "the debuggee refused to load the generated lambda class {binary}"
                ));
            }
        }
        Ok(())
    }

    fn java_feature_version(&mut self) -> Result<u32, String> {
        if let Some(version) = self.session.lambda_cache.java_version {
            return Ok(version);
        }
        let name = self
            .session
            .create_string("java.specification.version")
            .map_err(|error| format!("cannot read the Java version: {error}"))?;
        let value = self.invoke_static_named(
            "java.lang.System",
            "getProperty",
            vec![JValue::Obj {
                tag: b's',
                id: name,
            }],
        )?;
        let text = match &value {
            JValue::Obj { id, .. } => self.session.read_string(*id).unwrap_or_default(),
            _ => String::new(),
        };
        let major = text
            .split('.')
            .find_map(|part| part.parse::<u32>().ok())
            .map(|first| if first == 1 { 8 } else { first })
            .unwrap_or(8);
        self.session.lambda_cache.java_version = Some(major);
        Ok(major)
    }

    fn create_byte_array(&mut self, bytes: &[u8]) -> Result<JValue, String> {
        let array_type = self
            .session
            .resolve_class("[B")
            .ok_or_else(|| "the byte array class is not available".to_owned())?;
        let array = self
            .session
            .new_array_raw(array_type, bytes.len() as i32)
            .ok_or_else(|| "cannot allocate a byte array in the debuggee".to_owned())?;
        let array_id = array
            .object_id()
            .ok_or_else(|| "the byte array allocation failed".to_owned())?;
        self.session.array_set_bytes(array_id, bytes)?;
        Ok(array)
    }

    fn define_with_lookup(&mut self, bytes: &JValue) -> Result<JValue, String> {
        let frame_class = self.class_object_for(self.frame.class_id)?;
        let caller_lookup =
            self.invoke_static_named("java.lang.invoke.MethodHandles", "lookup", Vec::new())?;
        let lookup = self.invoke_static_named(
            "java.lang.invoke.MethodHandles",
            "privateLookupIn",
            vec![frame_class, caller_lookup],
        )?;
        let lookup_id = lookup
            .object_id()
            .ok_or_else(|| "MethodHandles.privateLookupIn returned no lookup".to_owned())?;
        let lookup_ty = self.static_type_ref("java.lang.invoke.MethodHandles$Lookup")?;
        let (value, _) = self.invoke_method_on_value(
            Some(lookup_id),
            lookup_ty,
            false,
            "defineClass",
            vec![bytes.clone()],
        )?;
        Ok(value)
    }

    fn define_with_classloader(
        &mut self,
        bytes: &JValue,
        binary_name: &str,
    ) -> Result<JValue, String> {
        let frame_class = self.class_object_for(self.frame.class_id)?;
        let class_ty = self.static_type_ref("java.lang.Class")?;
        let frame_class_id = frame_class
            .object_id()
            .ok_or_else(|| "cannot obtain the frame class object".to_owned())?;
        let (loader, _) = self.invoke_method_on_value(
            Some(frame_class_id),
            class_ty.clone(),
            false,
            "getClassLoader",
            Vec::new(),
        )?;
        if loader.object_id().is_none() {
            return Err("the frame class loader is null".to_owned());
        }
        let loader_class_id = self
            .session
            .resolve_class("java.lang.ClassLoader")
            .ok_or_else(|| "java.lang.ClassLoader is not available".to_owned())?;
        let loader_class = self.class_object_for(loader_class_id)?;
        let loader_class_obj_id = loader_class
            .object_id()
            .ok_or_else(|| "cannot obtain the class loader class object".to_owned())?;
        let string_class = self.class_object_for_descriptor("Ljava/lang/String;")?;
        let bytes_class = self.class_object_for_descriptor("[B")?;
        let int_class = self.class_object_for_descriptor("I")?;
        let param_types = self.create_array_from_values(
            "Ljava/lang/Class;",
            &[string_class, bytes_class, int_class.clone(), int_class],
        )?;
        let method_name = self
            .session
            .create_string("defineClass")
            .map_err(|error| format!("cannot create the method name: {error}"))?;
        let method_name = JValue::Obj {
            tag: b's',
            id: method_name,
        };
        let (method, _) = self.invoke_method_on_value(
            Some(loader_class_obj_id),
            class_ty.clone(),
            false,
            "getDeclaredMethod",
            vec![method_name, param_types],
        )?;
        let method_id = method
            .object_id()
            .ok_or_else(|| "ClassLoader.getDeclaredMethod returned null".to_owned())?;
        let method_ty = self.static_type_ref("java.lang.reflect.Method")?;
        let _ = self.invoke_method_on_value(
            Some(method_id),
            method_ty.clone(),
            false,
            "setAccessible",
            vec![JValue::Bool(true)],
        )?;
        let name_obj = self
            .session
            .create_string(binary_name)
            .map_err(|error| format!("cannot create the class name: {error}"))?;
        let name_obj = JValue::Obj {
            tag: b's',
            id: name_obj,
        };
        let zero = self.box_int(0)?;
        let len_value = bytes_len(self, bytes)?;
        let len = self.box_int(len_value)?;
        let invoke_args = self.create_array_from_values(
            "Ljava/lang/Object;",
            &[name_obj, bytes.clone(), zero, len],
        )?;
        let (result, _) = self.invoke_method_on_value(
            Some(method_id),
            method_ty,
            false,
            "invoke",
            vec![loader.clone(), invoke_args],
        )?;
        let init_name = self
            .session
            .create_string(binary_name)
            .map_err(|error| format!("cannot create the class name: {error}"))?;
        let _ = self.invoke_static_named(
            "java.lang.Class",
            "forName",
            vec![
                JValue::Obj {
                    tag: b's',
                    id: init_name,
                },
                JValue::Bool(true),
                loader,
            ],
        )?;
        Ok(result)
    }

    fn box_int(&mut self, value: i32) -> Result<JValue, String> {
        self.invoke_static_named("java.lang.Integer", "valueOf", vec![JValue::Int(value)])
    }
}

fn bytes_len(env: &mut Env<'_>, value: &JValue) -> Result<i32, String> {
    match value {
        JValue::Obj { id, .. } => env.session.array_length(*id),
        _ => Err("a byte array value was expected".to_owned()),
    }
}

fn convert_capture_value(env: &mut Env<'_>, value: &JValue, desc: &str) -> Result<JValue, String> {
    match value {
        JValue::Obj { tag, id } => Ok(JValue::Obj {
            tag: if desc.starts_with('[') {
                b'['
            } else if desc == "Ljava/lang/String;" {
                b's'
            } else {
                *tag
            },
            id: *id,
        }),
        JValue::Null | JValue::Void => Ok(JValue::Null),
        _ => env.convert_value(value, desc),
    }
}

fn package_of(frame: &FrameRef) -> String {
    let class_name = frame.class_name.replace('.', "/");
    match class_name.rsplit_once('/') {
        Some((package, _)) => format!("{package}/"),
        None => String::new(),
    }
}

fn hash_key(key: &LambdaKey) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    let mut mix = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
    };
    mix(key.expression.as_bytes());
    mix(&key.class_id.to_le_bytes());
    mix(&key.method_id.to_le_bytes());
    mix(&key.span_start.to_le_bytes());
    mix(&key.span_end.to_le_bytes());
    hash
}

#[derive(Clone, Debug)]
struct LocalVar {
    slot: u16,
    desc: String,
}

#[derive(Clone, Debug)]
struct LambdaField {
    name: String,
    desc: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
enum CaptureKey {
    This,
    Name(String),
}

#[derive(Clone, Debug)]
enum FieldOrigin {
    Top(TopCapture),
    Child(ChildSource),
}

#[derive(Clone, Debug)]
enum ChildSource {
    Local { slot: u16, desc: String },
    Field { index: u16, desc: String },
}

#[derive(Clone, Debug, Default)]
struct HelperSet {
    class: bool,
    get: bool,
    set: bool,
    call: bool,
    new: bool,
    is_instance: bool,
    check_cast: bool,
}

impl HelperSet {
    fn any(&self) -> bool {
        self.class
            || self.get
            || self.set
            || self.call
            || self.new
            || self.is_instance
            || self.check_cast
    }
}

#[derive(Clone, Debug)]
struct LoopContext {
    label: Option<String>,
    break_label: u32,
    continue_label: u32,
    break_used: bool,
    continue_used: bool,
    break_index: usize,
}

#[derive(Clone, Debug)]
struct BreakContext {
    label: Option<String>,
    break_label: u32,
    break_used: bool,
}

#[derive(Clone, Debug)]
struct FinallyContext {
    try_id: u64,
    body: Block,
    entered_depth: usize,
}

#[derive(Clone, Debug)]
struct ActiveRegionTarget {
    handler: u32,
    catch_type: Option<String>,
    order: u32,
}

#[derive(Clone, Debug)]
struct ActiveRegion {
    id: u64,
    try_id: u64,
    targets: Vec<ActiveRegionTarget>,
    start: Option<u32>,
}

#[derive(Clone, Debug)]
struct PendingExceptionEntry {
    try_id: u64,
    order: u32,
    entry: ExceptionEntry,
}

struct CatchPlan {
    handler: u32,
    clause: CatchClause,
    name: Option<String>,
    desc: String,
}

#[derive(Clone, Debug)]
struct YieldContext {
    label: u32,
    desc: String,
    used: bool,
}

struct LambdaScope {
    class_name: String,
    interface_desc: String,
    sam_name: String,
    sam_desc: String,
    sam_ret: String,
    fields: Vec<LambdaField>,
    field_origins: Vec<FieldOrigin>,
    capture_fields: HashMap<CaptureKey, u16>,
    local_scopes: Vec<HashMap<String, LocalVar>>,
    next_slot: u16,
    max_locals: u16,
    code: CodeBuilder,
    reachable: bool,
    helpers: HelperSet,
    loops: Vec<LoopContext>,
    breakables: Vec<BreakContext>,
    exceptions: Vec<PendingExceptionEntry>,
    finally_stack: Vec<FinallyContext>,
    active_regions: Vec<ActiveRegion>,
    yield_targets: Vec<YieldContext>,
    next_try_id: u64,
    next_region_id: u64,
    paused_region_from: u64,
    parent: Option<usize>,
}

impl LambdaScope {
    fn lookup_local(&self, name: &str) -> Option<LocalVar> {
        for scope in self.local_scopes.iter().rev() {
            if let Some(local) = scope.get(name) {
                return Some(local.clone());
            }
        }
        None
    }

    fn alloc_slot(&mut self, desc: &str) -> u16 {
        let size = desc_slot_size(desc);
        let slot = self.next_slot;
        self.next_slot += size;
        self.max_locals = self.max_locals.max(self.next_slot);
        slot
    }
}

struct Compiler<'a> {
    session: &'a mut Session,
    oracle: &'a Oracle,
    frame: &'a FrameRef,
    ctx: &'a EvalContext,
    frame_locals: &'a HashMap<String, (i32, String)>,
    source_text: &'a str,
    package_prefix: String,
    frame_desc: String,
    base_name: String,
    next_class_index: u32,
    scopes: Vec<LambdaScope>,
    classes: Vec<GeneratedClass>,
    depth: u32,
    pending_statement_label: Option<String>,
}

impl<'a> Compiler<'a> {
    fn new(
        session: &'a mut Session,
        oracle: &'a Oracle,
        frame: &'a FrameRef,
        ctx: &'a EvalContext,
        frame_locals: &'a HashMap<String, (i32, String)>,
        source_text: &'a str,
        base_name: String,
    ) -> Self {
        let frame_internal = frame.class_name.replace('.', "/");
        let frame_desc = format!("L{frame_internal};");
        let package_prefix = match frame_internal.rsplit_once('/') {
            Some((package, _)) => format!("{package}/"),
            None => String::new(),
        };
        Self {
            session,
            oracle,
            frame,
            ctx,
            frame_locals,
            source_text,
            package_prefix,
            frame_desc,
            base_name,
            next_class_index: 0,
            scopes: Vec::new(),
            classes: Vec::new(),
            depth: 0,
            pending_statement_label: None,
        }
    }

    fn next_class_name(&mut self) -> String {
        let index = self.next_class_index;
        self.next_class_index += 1;
        if index == 0 {
            self.base_name.clone()
        } else {
            format!("{}${index}", self.base_name)
        }
    }

    fn rel(&self, span: java_lang::Span) -> Option<(usize, usize)> {
        let start = span.start().checked_sub(EXPR_PREFIX.len())?;
        let end = span.end().checked_sub(EXPR_PREFIX.len())?;
        Some((start, end))
    }

    fn snippet(&self, span: java_lang::Span) -> String {
        let Some((start, end)) = self.rel(span) else {
            return "expression".to_owned();
        };
        self.source_text
            .get(start..end)
            .unwrap_or("expression")
            .to_owned()
    }

    fn oracle_field(&self, span: java_lang::Span) -> Option<super::super::oracle::FieldInfo> {
        let (start, _) = self.rel(span)?;
        self.oracle.fields.get(&start).cloned()
    }

    fn oracle_call(&self, span: java_lang::Span) -> Option<super::super::oracle::CallInfo> {
        let (start, _) = self.rel(span)?;
        self.oracle.calls.get(&start).cloned()
    }

    fn oracle_local(&self, span: java_lang::Span) -> Option<String> {
        let (start, end) = self.rel(span)?;
        self.oracle
            .locals
            .get(&(start, end))
            .filter(|name| name.as_str() != "unknown")
            .cloned()
    }

    fn oracle_type_of(&self, span: java_lang::Span) -> Option<String> {
        let (start, end) = self.rel(span)?;
        self.oracle
            .expr_types
            .get(&(start, end))
            .filter(|name| name.as_str() != "unknown")
            .cloned()
    }

    fn oracle_is_type(&self, span: java_lang::Span) -> bool {
        let Some((start, end)) = self.rel(span) else {
            return false;
        };
        self.oracle.type_exprs.contains(&(start, end))
    }

    fn oracle_method_ref(&self, span: java_lang::Span) -> Option<MethodRefInfo> {
        let (start, end) = self.rel(span)?;
        self.oracle.method_refs.get(&(start, end)).cloned()
    }

    fn desc_from_name(&mut self, name: &str) -> Option<String> {
        let mut rest = name.trim();
        if rest.is_empty() || rest == "unknown" {
            return None;
        }
        if rest == "void" {
            return Some("V".to_owned());
        }
        let mut dims = 0usize;
        while let Some(stripped) = rest.strip_suffix("[]") {
            dims += 1;
            rest = stripped;
        }
        let base = match rest {
            "boolean" => "Z".to_owned(),
            "byte" => "B".to_owned(),
            "char" => "C".to_owned(),
            "short" => "S".to_owned(),
            "int" => "I".to_owned(),
            "long" => "J".to_owned(),
            "float" => "F".to_owned(),
            "double" => "D".to_owned(),
            other => {
                let id = self.session.resolve_type_owner(other)?;
                let signature = self.session.class_signature(id)?;
                if signature.starts_with('[') {
                    format!("[{signature}")
                } else {
                    signature
                }
            }
        };
        let mut out = String::new();
        for _ in 0..dims {
            out.push('[');
        }
        out.push_str(&base);
        Some(out)
    }

    fn desc_from_type(&mut self, ty: &Type) -> Result<String, String> {
        match ty {
            Type::Primitive(primitive) => Ok(match primitive.kind {
                PrimitiveTypeKind::Boolean => "Z",
                PrimitiveTypeKind::Byte => "B",
                PrimitiveTypeKind::Char => "C",
                PrimitiveTypeKind::Short => "S",
                PrimitiveTypeKind::Int => "I",
                PrimitiveTypeKind::Long => "J",
                PrimitiveTypeKind::Float => "F",
                PrimitiveTypeKind::Double => "D",
            }
            .to_owned()),
            Type::Void(_) => Ok("V".to_owned()),
            Type::Reference(reference) => match reference {
                ReferenceType::Array(array) => {
                    let mut desc = String::new();
                    let element = self.desc_from_type(&array.elem_type)?;
                    for _ in 0..array.dims.len().max(1) {
                        desc.push('[');
                    }
                    desc.push_str(&element);
                    Ok(desc)
                }
                ReferenceType::ClassOrInterfaceType(class_ty) => {
                    let name = path_text(&class_ty.path);
                    if name == "var" {
                        return Err("'var' cannot be used as a type here".to_owned());
                    }
                    self.resolve_type_name(&name)
                }
                ReferenceType::TypeVar(ident) => {
                    Err(format!("cannot resolve the type variable '{}'", ident.name))
                }
            },
        }
    }

    fn resolve_type_name(&mut self, name: &str) -> Result<String, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("empty type name".to_owned());
        }
        if let Some(signature) = crate::debug::names::resolve_type_name_text(
            self.session,
            self.ctx,
            self.frame.class_id,
            &self.frame.class_name,
            name,
        ) {
            return Ok(signature);
        }
        Err(format!("cannot resolve the type '{name}' in the debuggee"))
    }

    fn expr_desc(&mut self, expr: &Expr) -> Result<String, String> {
        if let Some(name) = self.oracle_type_of(expr.span())
            && let Some(desc) = self.desc_from_name(&name)
        {
            return Ok(desc);
        }
        match expr {
            Expr::Literal(lit) => self.literal_desc(lit),
            Expr::Ident(ident) => {
                if let Some(local) = self.lookup_current_local(&ident.name) {
                    return Ok(local.desc);
                }
                if let Some(local) = self.lookup_local_any(&ident.name) {
                    return Ok(local.desc);
                }
                if let Some(name) = self.oracle_local(ident.span())
                    && let Some(desc) = self.desc_from_name(&name)
                {
                    return Ok(desc);
                }
                if let Some(field) = self.oracle_field(ident.span()) {
                    return self.field_desc_by_owner(&field.owner_key, &ident.name);
                }
                if let Some((_, signature)) = self.frame_locals.get(&ident.name) {
                    return Ok(signature.clone());
                }
                Err(format!(
                    "cannot determine the type of '{}' in a lambda body",
                    ident.name
                ))
            }
            Expr::This(_) | Expr::Super(_) => Ok(self.frame_desc.clone()),
            Expr::Paren { expr, .. } => self.expr_desc(expr),
            Expr::ClassLit { .. } => Ok("Ljava/lang/Class;".to_owned()),
            Expr::Cast(cast) => self.desc_from_type(&cast.target_type),
            Expr::NewClass(new_class) => {
                let name = path_text(&new_class.class_type);
                self.resolve_type_name(&name)
            }
            Expr::ArrayNew(array) => {
                let element = self.desc_from_type(&array.elem_type)?;
                let dims = array.dims.len().max(array.dim_exprs.len()).max(1);
                let mut desc = String::new();
                for _ in 0..dims {
                    desc.push('[');
                }
                desc.push_str(&element);
                Ok(desc)
            }
            Expr::ArrayInit(init) => {
                if let Some((first, rest)) = init.elements.split_first() {
                    let element = self.expr_desc(first)?;
                    let mut common = element.clone();
                    for expr in rest {
                        let next = self.expr_desc(expr)?;
                        common = lub_desc(&common, &next);
                    }
                    Ok(format!("[{common}"))
                } else {
                    Err("cannot determine the type of an empty array initializer".to_owned())
                }
            }
            Expr::ArrayAccess(access) => {
                let array = self.expr_desc(&access.array)?;
                if array.starts_with('[') {
                    Ok(array[1..].to_owned())
                } else {
                    Err(format!(
                        "cannot determine the element type of '{}'",
                        self.snippet(expr.span())
                    ))
                }
            }
            Expr::MethodCall(call) => {
                if let Some(info) = self.oracle_call(call.method.span()) {
                    let owner = self.resolve_owner(&info.owner_key)?;
                    if let Ok((_, method)) =
                        self.resolve_method(owner, &info.name, &info.erased_params)
                    {
                        return Ok(method.return_type.clone());
                    }
                }
                Err(format!(
                    "cannot resolve the method in '{}'",
                    self.snippet(expr.span())
                ))
            }
            Expr::FieldAccess(access) => {
                if let Some(field) = self.oracle_field(access.field.span()) {
                    return self.field_desc_by_owner(&field.owner_key, &access.field.name);
                }
                if access.field.name == "length" {
                    let target = self.expr_desc(&access.target)?;
                    if target.starts_with('[') {
                        return Ok("I".to_owned());
                    }
                }
                Err(format!(
                    "cannot resolve the field in '{}'",
                    self.snippet(expr.span())
                ))
            }
            Expr::Binary(binary) => match binary.op.op {
                BinOp::Eq
                | BinOp::Ne
                | BinOp::Lt
                | BinOp::Gt
                | BinOp::Le
                | BinOp::Ge
                | BinOp::LAnd
                | BinOp::LOr => Ok("Z".to_owned()),
                BinOp::Add => {
                    let left = self.expr_desc(&binary.left)?;
                    let right = self.expr_desc(&binary.right)?;
                    if left == "Ljava/lang/String;" || right == "Ljava/lang/String;" {
                        Ok("Ljava/lang/String;".to_owned())
                    } else {
                        Ok(promote_desc(&left, &right))
                    }
                }
                _ => {
                    let left = self.expr_desc(&binary.left)?;
                    let right = self.expr_desc(&binary.right)?;
                    Ok(promote_desc(&left, &right))
                }
            },
            Expr::Unary(unary) => match unary.op {
                UnaryOp::Not => Ok("Z".to_owned()),
                UnaryOp::Neg | UnaryOp::BitNot => {
                    let inner = self.expr_desc(&unary.expr)?;
                    Ok(promote_desc(&inner, &inner))
                }
                UnaryOp::PreInc | UnaryOp::PreDec | UnaryOp::PostInc | UnaryOp::PostDec => {
                    let inner = self.expr_desc(&unary.expr)?;
                    Ok(inner)
                }
            },
            Expr::Conditional(conditional) => {
                let cond = self.oracle_type_of(conditional.span());
                if let Some(name) = cond
                    && let Some(desc) = self.desc_from_name(&name)
                {
                    return Ok(desc);
                }
                let a = self.expr_desc(&conditional.then_expr)?;
                let b = self.expr_desc(&conditional.else_expr)?;
                Ok(lub_desc(&a, &b))
            }
            Expr::Assign(assign) => match &assign.target {
                AssignTarget::Ident(ident) => {
                    if let Some(local) = self.lookup_current_local(&ident.name) {
                        Ok(local.desc)
                    } else if let Some(field) = self.oracle_field(ident.span()) {
                        self.field_desc_by_owner(&field.owner_key, &ident.name)
                    } else if let Some(local) = self.lookup_local_any(&ident.name) {
                        Ok(local.desc)
                    } else if let Some((_, signature)) = self.frame_locals.get(&ident.name) {
                        Ok(signature.clone())
                    } else {
                        Err(format!("cannot determine the type of '{}'", ident.name))
                    }
                }
                AssignTarget::FieldAccess(access) => {
                    if let Some(field) = self.oracle_field(access.field.span()) {
                        self.field_desc_by_owner(&field.owner_key, &access.field.name)
                    } else {
                        Err(format!(
                            "cannot resolve the field in '{}'",
                            self.snippet(assign.span())
                        ))
                    }
                }
                AssignTarget::ArrayAccess(access) => {
                    let array = self.expr_desc(&access.array)?;
                    if array.starts_with('[') {
                        Ok(array[1..].to_owned())
                    } else {
                        Err("cannot determine the array element type".to_owned())
                    }
                }
            },
            Expr::Instanceof(_) => Ok("Z".to_owned()),
            Expr::Lambda(_) => Err(format!(
                "cannot determine the functional interface of the lambda '{}'",
                self.snippet(expr.span())
            )),
            Expr::MethodRef(_) => Err(format!(
                "cannot determine the functional interface of '{}'",
                self.snippet(expr.span())
            )),
            Expr::Switch(_) => {
                Err("switch expressions are not supported in lambda bodies".to_owned())
            }
        }
    }

    fn literal_desc(&self, lit: &Lit) -> Result<String, String> {
        Ok(match lit {
            Lit::Bool(_) => "Z".to_owned(),
            Lit::Char(_) => "C".to_owned(),
            Lit::Str(_) => "Ljava/lang/String;".to_owned(),
            Lit::Int(value) => {
                let text = value.value.replace('_', "");
                if text.to_ascii_lowercase().ends_with('l') {
                    "J".to_owned()
                } else {
                    "I".to_owned()
                }
            }
            Lit::Float(value) => {
                let text = value.value.to_ascii_lowercase();
                if text.ends_with('d') || !text.ends_with('f') {
                    "D".to_owned()
                } else {
                    "F".to_owned()
                }
            }
            Lit::Null(_) => "Ljava/lang/Object;".to_owned(),
        })
    }

    fn lookup_local_any(&self, name: &str) -> Option<LocalVar> {
        for scope in self.scopes.iter().rev() {
            if let Some(local) = scope.lookup_local(name) {
                return Some(local);
            }
        }
        None
    }

    fn lookup_current_local(&self, name: &str) -> Option<LocalVar> {
        self.scopes
            .last()
            .and_then(|scope| scope.lookup_local(name))
    }

    fn field_desc_by_owner(&mut self, owner_key: &str, name: &str) -> Result<String, String> {
        let owner = self.resolve_owner(owner_key)?;
        let (_, field) = self.resolve_field(owner, name)?;
        Ok(field.signature)
    }

    fn resolve_owner(&mut self, key: &str) -> Result<u64, String> {
        self.session
            .resolve_type_owner(key)
            .ok_or_else(|| format!("cannot resolve the type '{}' in the debuggee", key))
    }

    fn class_internal(&mut self, class_id: u64) -> Result<String, String> {
        let signature = self
            .session
            .class_signature(class_id)
            .ok_or_else(|| "a type has no class signature".to_owned())?;
        Ok(signature
            .strip_prefix('L')
            .and_then(|s| s.strip_suffix(';'))
            .unwrap_or(&signature)
            .to_owned())
    }

    fn class_desc(&mut self, class_id: u64) -> Result<String, String> {
        self.session
            .class_signature(class_id)
            .ok_or_else(|| "a type has no class signature".to_owned())
    }

    fn resolve_method(
        &mut self,
        owner_id: u64,
        name: &str,
        erased_params: &[String],
    ) -> Result<(u64, JdwpMethod), String> {
        let mut found: Vec<(u64, JdwpMethod)> = Vec::new();
        for id in self.session.type_hierarchy(owner_id) {
            let Some(methods) = self.session.methods_of(id) else {
                continue;
            };
            for method in methods {
                if method.name != name || method.params.len() != erased_params.len() {
                    continue;
                }
                let matches =
                    method
                        .params
                        .iter()
                        .zip(erased_params.iter())
                        .all(|(desc, expected)| {
                            crate::debug::oracle::descriptor_erased_name(desc) == *expected
                        });
                if matches {
                    found.push((id, method));
                }
            }
        }
        found.sort_by_key(|(_, method)| (method.mods & 0x0040 != 0, method.mods & 0x1000 != 0));
        found
            .into_iter()
            .next()
            .ok_or_else(|| format!("cannot find the method '{name}' in the debuggee"))
    }

    fn resolve_constructor(
        &mut self,
        owner_id: u64,
        erased_params: &[String],
    ) -> Result<(u64, JdwpMethod), String> {
        let Some(methods) = self.session.methods_of(owner_id) else {
            return Err("cannot read the constructors of a class".to_owned());
        };
        let mut found: Vec<(u64, JdwpMethod)> = Vec::new();
        for method in methods {
            if method.name != "<init>" || method.params.len() != erased_params.len() {
                continue;
            }
            let matches = method
                .params
                .iter()
                .zip(erased_params.iter())
                .all(|(desc, expected)| {
                    crate::debug::oracle::descriptor_erased_name(desc) == *expected
                });
            if matches {
                found.push((owner_id, method));
            }
        }
        found.sort_by_key(|(_, method)| (method.mods & 0x0040 != 0, method.mods & 0x1000 != 0));
        found
            .into_iter()
            .next()
            .ok_or_else(|| "cannot find the matching constructor in the debuggee".to_owned())
    }

    fn resolve_field(&mut self, owner_id: u64, name: &str) -> Result<(u64, JdwpField), String> {
        if let Some(fields) = self.session.fields_of(owner_id) {
            if let Some(field) = fields.into_iter().find(|field| field.name == name) {
                return Ok((owner_id, field));
            }
        }
        let Some((field_id, declaring)) = self.session.find_field_in_hierarchy(owner_id, name)
        else {
            return Err(format!("cannot find the field '{name}' in the debuggee"));
        };
        let field = self
            .session
            .fields_of(declaring)
            .and_then(|fields| fields.into_iter().find(|field| field.id == field_id))
            .ok_or_else(|| format!("cannot read the field '{name}'"))?;
        Ok((declaring, field))
    }

    fn type_accessible_internal(&mut self, internal: &str) -> bool {
        if internal.starts_with('[') {
            return true;
        }
        let signature = format!("L{internal};");
        let Some(class_id) = self.session.resolve_loaded_class_by_signature(&signature) else {
            return true;
        };
        let Some(mods) = self.session.class_modifiers(class_id) else {
            return true;
        };
        if mods & 0x0002 != 0 {
            return false;
        }
        if mods & 0x0001 != 0 {
            return true;
        }
        let package = match internal.rsplit_once('/') {
            Some((package, _)) => format!("{package}/"),
            None => String::new(),
        };
        package == self.package_prefix
    }

    fn desc_accessible(&mut self, desc: &str) -> bool {
        if let Some(internal) = desc.strip_prefix('L').and_then(|s| s.strip_suffix(';')) {
            self.type_accessible_internal(internal)
        } else {
            true
        }
    }

    fn needs_reflection(&mut self, mods: u32, declaring_id: u64) -> Result<bool, String> {
        let internal = self.class_internal(declaring_id)?;
        if !self.type_accessible_internal(&internal) {
            return Ok(true);
        }
        if mods & 0x0002 != 0 {
            return Ok(true);
        }
        if mods & 0x0001 != 0 {
            return Ok(false);
        }
        let package = match internal.rsplit_once('/') {
            Some((package, _)) => format!("{package}/"),
            None => String::new(),
        };
        Ok(package != self.package_prefix)
    }

    fn type_accessible_id(&mut self, class_id: u64) -> bool {
        let Some(signature) = self.session.class_signature(class_id) else {
            return true;
        };
        let internal = signature
            .strip_prefix('L')
            .and_then(|value| value.strip_suffix(';'))
            .unwrap_or(&signature)
            .to_owned();
        self.type_accessible_internal(&internal)
    }

    fn frame_hierarchy_contains(&mut self, declaring_id: u64) -> bool {
        self.frame.class_id != 0
            && self
                .session
                .type_hierarchy(self.frame.class_id)
                .contains(&declaring_id)
    }

    /// Chooses the qualifying class of a method or field reference (JLS 13.1)
    /// and decides whether direct bytecode linking is possible.
    fn link_member(
        &mut self,
        declaring_id: u64,
        mods: u32,
        preferred_desc: Option<&str>,
    ) -> Result<MemberLink, String> {
        let member_is_public = mods & 0x0001 != 0;
        let member_needs_reflection = if member_is_public {
            false
        } else {
            self.needs_reflection(mods, declaring_id)?
        };
        let mut chosen: Option<(u64, String, bool)> = None;
        if !member_needs_reflection
            && let Some(preferred) = preferred_desc
            && is_ref_desc(preferred)
        {
            if preferred.starts_with('[') {
                if let Some(id) = self.type_from_desc(preferred) {
                    let is_interface = self.is_interface_id(id);
                    chosen = Some((id, preferred.to_owned(), is_interface));
                }
            } else if let Some(preferred_id) = self.type_from_desc(preferred) {
                let hierarchy = self.session.type_hierarchy(preferred_id);
                // Prefer the receiver's static type when it is accessible and
                // inherits the declaration; otherwise use the nearest accessible
                // type in its hierarchy that does.
                if self.type_accessible_id(preferred_id)
                    && (preferred_id == declaring_id
                        || self
                            .session
                            .type_hierarchy(preferred_id)
                            .contains(&declaring_id))
                {
                    let desc = self.class_desc(preferred_id)?;
                    chosen = Some((preferred_id, desc, self.is_interface_id(preferred_id)));
                } else {
                    for id in &hierarchy {
                        if !self.type_accessible_id(*id) {
                            continue;
                        }
                        if *id == declaring_id
                            || self.session.type_hierarchy(*id).contains(&declaring_id)
                        {
                            let desc = self.class_desc(*id)?;
                            let is_interface = self.is_interface_id(*id);
                            chosen = Some((*id, desc, is_interface));
                            break;
                        }
                    }
                }
            }
        }
        if chosen.is_none() && !member_needs_reflection {
            let declaring_internal = self.class_internal(declaring_id)?;
            if self.type_accessible_internal(&declaring_internal) {
                let desc = self.class_desc(declaring_id)?;
                let is_interface = self.is_interface_id(declaring_id);
                chosen = Some((declaring_id, desc, is_interface));
            }
        }
        if let Some((owner_id, owner_desc, is_interface)) = chosen {
            let owner_internal = self.class_internal(owner_id)?;
            let owner_binary = owner_internal.replace('/', ".");
            return Ok(MemberLink {
                owner_internal,
                owner_desc,
                owner_binary,
                is_interface,
                reflection: false,
            });
        }
        let declaring_internal = self.class_internal(declaring_id)?;
        let declaring_binary = self.owner_binary(declaring_id)?;
        Ok(MemberLink {
            owner_internal: declaring_internal,
            owner_desc: self.class_desc(declaring_id)?,
            owner_binary: declaring_binary,
            is_interface: self.is_interface_id(declaring_id),
            reflection: true,
        })
    }

    fn owner_binary(&mut self, class_id: u64) -> Result<String, String> {
        Ok(self.class_internal(class_id)?.replace('/', "."))
    }

    fn functional_interface_sam(&mut self, target_desc: &str) -> Result<SamInfo, String> {
        let Some(class_id) = self.type_from_desc(target_desc) else {
            return Err(format!(
                "the functional interface {target_desc} is not loaded in the debuggee"
            ));
        };
        let mut abstracts: Vec<JdwpMethod> = Vec::new();
        for id in self.session.type_hierarchy(class_id) {
            if self.session.class_tag(id) != 2 {
                continue;
            }
            let Some(methods) = self.session.methods_of(id) else {
                continue;
            };
            for method in methods {
                if method.name == "<init>"
                    || method.name == "equals" && method.signature == "(Ljava/lang/Object;)Z"
                {
                    continue;
                }
                if method.mods & 0x0008 != 0
                    || method.mods & 0x0002 != 0
                    || method.mods & 0x0400 == 0
                    || method.mods & 0x0040 != 0
                {
                    continue;
                }
                if !abstracts.iter().any(|existing| {
                    existing.name == method.name && existing.signature == method.signature
                }) {
                    abstracts.push(method);
                }
            }
        }
        let Some(method) = abstracts.into_iter().next() else {
            return Err("the target type is not a functional interface".to_owned());
        };
        let (params, return_type) = parse_method_desc(&method.signature);
        Ok(SamInfo {
            name: method.name,
            descriptor: method.signature,
            params,
            return_type,
        })
    }

    fn type_from_desc(&mut self, desc: &str) -> Option<u64> {
        if desc.starts_with('[') {
            self.session.resolve_class(desc)
        } else if desc.starts_with('L') && desc.ends_with(';') {
            let internal = &desc[1..desc.len() - 1];
            self.session.resolve_class(internal)
        } else {
            None
        }
    }

    fn compile_lambda_top(
        &mut self,
        lambda: &LambdaExpr,
        target_name: &str,
    ) -> Result<Design, String> {
        let top = self.compile_lambda_class(lambda, target_name)?;
        Ok(Design {
            classes: self.classes.clone(),
            top,
        })
    }

    fn compile_lambda_class(
        &mut self,
        lambda: &LambdaExpr,
        target_name: &str,
    ) -> Result<GeneratedClass, String> {
        if self.depth > 16 {
            return Err("lambdas are nested too deeply".to_owned());
        }
        let target_desc = self.desc_from_name(target_name).ok_or_else(|| {
            format!(
                "cannot determine the functional interface of the lambda '{}'",
                self.snippet(lambda.span)
            )
        })?;
        let sam = self.functional_interface_sam(&target_desc)?;
        let class_name = self.next_class_name();
        let parent = if self.scopes.is_empty() {
            None
        } else {
            Some(self.scopes.len() - 1)
        };
        let names = lambda_param_names(lambda)?;
        if names.len() != sam.params.len() {
            return Err(format!(
                "the lambda has {} parameters but the functional interface expects {}",
                names.len(),
                sam.params.len()
            ));
        }
        let mut next_slot = 1u16;
        let mut params: Vec<(Option<java_lang::Ident>, u16, String, String)> = Vec::new();
        for (index, name) in names.into_iter().enumerate() {
            let sam_param = sam.params[index].clone();
            let static_desc = if let Some(ident) = &name {
                if let Some(declared) = lambda_param_declared_type(lambda, index) {
                    let ty = self.desc_from_type(&declared)?;
                    if is_ref_desc(&ty) || !is_ref_desc(&sam_param) {
                        ty
                    } else {
                        sam_param.clone()
                    }
                } else if let Some(local_name) = self.oracle_local(ident.span())
                    && let Some(desc) = self.desc_from_name(&local_name)
                {
                    desc
                } else {
                    sam_param.clone()
                }
            } else {
                sam_param.clone()
            };
            let slot = next_slot;
            next_slot += desc_slot_size(&sam_param);
            params.push((name, slot, sam_param, static_desc));
        }
        let mut code = CodeBuilder::new();
        let mut base_scope = HashMap::new();
        for (ident, slot, sam_desc, static_desc) in &params {
            if static_desc != sam_desc {
                emit_load(&mut code, *slot, sam_desc);
                emit_conversion(&mut code, sam_desc, static_desc, ConversionMode::Cast, None)?;
                emit_store(&mut code, *slot, static_desc);
            }
            if let Some(ident) = ident {
                base_scope.insert(
                    ident.name.clone(),
                    LocalVar {
                        slot: *slot,
                        desc: static_desc.clone(),
                    },
                );
            }
        }
        let scope = LambdaScope {
            class_name: class_name.clone(),
            interface_desc: target_desc,
            sam_name: sam.name.clone(),
            sam_desc: sam.descriptor.clone(),
            sam_ret: sam.return_type.clone(),
            fields: Vec::new(),
            field_origins: Vec::new(),
            capture_fields: HashMap::new(),
            local_scopes: vec![base_scope],
            next_slot,
            max_locals: next_slot,
            code,
            reachable: true,
            helpers: HelperSet::default(),
            loops: Vec::new(),
            breakables: Vec::new(),
            exceptions: Vec::new(),
            finally_stack: Vec::new(),
            active_regions: Vec::new(),
            yield_targets: Vec::new(),
            next_try_id: 0,
            next_region_id: 0,
            paused_region_from: u64::MAX,
            parent,
        };
        self.scopes.push(scope);
        self.depth += 1;
        let result = match &lambda.body {
            LambdaBody::Expr(expr) => {
                let desc = self.compile_expr(expr, None);
                match desc {
                    Ok(desc) => {
                        let sam_ret = self.scopes.last().unwrap().sam_ret.clone();
                        if sam_ret == "V" {
                            if desc != "V" {
                                emit_pop(self.current_code(), &desc);
                            }
                            self.current_code().op(RETURN);
                            self.current_scope_mut().reachable = false;
                        } else if desc == "V" {
                            return Err("the lambda body does not produce a value".to_owned());
                        } else {
                            self.convert_expr_top(expr, &desc, &sam_ret)?;
                            let op = return_opcode(&sam_ret);
                            self.current_code().op(op);
                            self.current_scope_mut().reachable = false;
                        }
                        Ok(())
                    }
                    Err(error) => Err(error),
                }
            }
            LambdaBody::Block(block) => self.compile_block(block),
        };
        self.depth -= 1;
        if let Err(error) = result {
            self.scopes.pop();
            return Err(error);
        }
        let mut scope = self.scopes.pop().unwrap();
        if scope.reachable {
            if scope.sam_ret == "V" {
                scope.code.op(RETURN);
            } else {
                return Err("the lambda body may complete without returning a value".to_owned());
            }
        }
        let generated = self.finish_scope(scope)?;
        self.classes.push(generated.clone());
        Ok(generated)
    }

    fn finish_scope(&mut self, scope: LambdaScope) -> Result<GeneratedClass, String> {
        let mut exceptions = scope.exceptions.clone();
        exceptions.sort_by(|a, b| b.try_id.cmp(&a.try_id).then_with(|| a.order.cmp(&b.order)));
        let method_exceptions: Vec<ExceptionEntry> =
            exceptions.into_iter().map(|entry| entry.entry).collect();
        let interface_internal = desc_internal(&scope.interface_desc);
        let mut class = ClassDef::new(
            &scope.class_name,
            "java/lang/Object",
            &[interface_internal.as_str()],
            ACC_PUBLIC | ACC_FINAL | ACC_SUPER | ACC_SYNTHETIC,
        );
        for field in &scope.fields {
            class.add_field(ACC_PRIVATE | ACC_FINAL, &field.name, &field.desc);
        }
        let mut ctor = CodeBuilder::new();
        ctor.op(ALOAD_0);
        ctor.member(INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        let mut ctor_slot = 1u16;
        for field in &scope.fields {
            ctor.op(ALOAD_0);
            emit_load(&mut ctor, ctor_slot, &field.desc);
            ctor.member(PUTFIELD, &scope.class_name, &field.name, &field.desc, false);
            ctor_slot += desc_slot_size(&field.desc);
        }
        ctor.op(RETURN);
        let mut ctor_desc = String::from("(");
        for field in &scope.fields {
            ctor_desc.push_str(&field.desc);
        }
        ctor_desc.push_str(")V");
        class.add_method(MethodDef {
            access: ACC_PUBLIC,
            name: "<init>".to_owned(),
            desc: ctor_desc.clone(),
            max_locals: ctor_slot,
            code: ctor,
            exceptions: Vec::new(),
        });
        class.add_method(MethodDef {
            access: ACC_PUBLIC | ACC_FINAL,
            name: scope.sam_name.clone(),
            desc: scope.sam_desc.clone(),
            max_locals: scope.max_locals.max(1),
            code: scope.code,
            exceptions: method_exceptions,
        });
        if scope.helpers.any() {
            self.add_helpers(&mut class, &scope.helpers, &scope.class_name)?;
        }
        let bytes = class.to_bytes()?;
        let mut captures = Vec::new();
        let mut child_sources = Vec::new();
        for origin in &scope.field_origins {
            match origin {
                FieldOrigin::Top(capture) => captures.push(capture.clone()),
                FieldOrigin::Child(source) => child_sources.push(source.clone()),
            }
        }
        Ok(GeneratedClass {
            name: scope.class_name,
            bytes,
            constructor_desc: ctor_desc,
            captures,
            child_sources,
        })
    }

    fn add_helpers(
        &mut self,
        class: &mut ClassDef,
        helpers: &HelperSet,
        class_name: &str,
    ) -> Result<(), String> {
        let need_class = helpers.class
            || helpers.get
            || helpers.set
            || helpers.call
            || helpers.new
            || helpers.is_instance
            || helpers.check_cast;
        let mut methods: Vec<MethodDef> = Vec::new();
        if need_class {
            let mut code = CodeBuilder::new();
            code.ldc(Const::Class(class_name.to_owned()));
            code.member(
                INVOKEVIRTUAL,
                "java/lang/Class",
                "getClassLoader",
                "()Ljava/lang/ClassLoader;",
                false,
            );
            code.op_u8(ASTORE, 1);
            code.op_u8(ALOAD, 0);
            code.op(ICONST_0);
            code.op_u8(ALOAD, 1);
            code.member(
                INVOKESTATIC,
                "java/lang/Class",
                "forName",
                "(Ljava/lang/String;ZLjava/lang/ClassLoader;)Ljava/lang/Class;",
                false,
            );
            code.op(ARETURN);
            methods.push(MethodDef {
                access: ACC_PRIVATE | ACC_STATIC,
                name: "$class".to_owned(),
                desc: "(Ljava/lang/String;)Ljava/lang/Class;".to_owned(),
                max_locals: 2,
                code,
                exceptions: Vec::new(),
            });
        }
        if helpers.get {
            let mut code = CodeBuilder::new();
            code.op_u8(ALOAD, 1);
            code.member(
                INVOKESTATIC,
                class_name,
                "$class",
                "(Ljava/lang/String;)Ljava/lang/Class;",
                false,
            );
            code.op_u8(ASTORE, 4);
            code.op_u8(ALOAD, 4);
            code.op_u8(ALOAD, 2);
            code.member(
                INVOKEVIRTUAL,
                "java/lang/Class",
                "getDeclaredField",
                "(Ljava/lang/String;)Ljava/lang/reflect/Field;",
                false,
            );
            code.op_u8(ASTORE, 5);
            code.op_u8(ALOAD, 5);
            code.op(ICONST_1);
            code.member(
                INVOKEVIRTUAL,
                "java/lang/reflect/Field",
                "setAccessible",
                "(Z)V",
                false,
            );
            code.op_u8(ILOAD, 3);
            let instance = code.new_label();
            let done = code.new_label();
            code.branch(IFEQ, instance);
            code.op_u8(ALOAD, 5);
            code.op(ACONST_NULL);
            code.branch(GOTO, done);
            code.mark(instance);
            code.op_u8(ALOAD, 5);
            code.op_u8(ALOAD, 0);
            code.mark(done);
            code.member(
                INVOKEVIRTUAL,
                "java/lang/reflect/Field",
                "get",
                "(Ljava/lang/Object;)Ljava/lang/Object;",
                false,
            );
            code.op(ARETURN);
            methods.push(MethodDef {
                access: ACC_PRIVATE | ACC_STATIC,
                name: "$get".to_owned(),
                desc: "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;Z)Ljava/lang/Object;"
                    .to_owned(),
                max_locals: 6,
                code,
                exceptions: Vec::new(),
            });
        }
        if helpers.set {
            let mut code = CodeBuilder::new();
            code.op_u8(ALOAD, 1);
            code.member(
                INVOKESTATIC,
                class_name,
                "$class",
                "(Ljava/lang/String;)Ljava/lang/Class;",
                false,
            );
            code.op_u8(ASTORE, 5);
            code.op_u8(ALOAD, 5);
            code.op_u8(ALOAD, 2);
            code.member(
                INVOKEVIRTUAL,
                "java/lang/Class",
                "getDeclaredField",
                "(Ljava/lang/String;)Ljava/lang/reflect/Field;",
                false,
            );
            code.op_u8(ASTORE, 6);
            code.op_u8(ALOAD, 6);
            code.op(ICONST_1);
            code.member(
                INVOKEVIRTUAL,
                "java/lang/reflect/Field",
                "setAccessible",
                "(Z)V",
                false,
            );
            code.op_u8(ALOAD, 6);
            code.op_u8(ILOAD, 3);
            let instance = code.new_label();
            let done = code.new_label();
            code.branch(IFEQ, instance);
            code.op(ACONST_NULL);
            code.branch(GOTO, done);
            code.mark(instance);
            code.op_u8(ALOAD, 0);
            code.mark(done);
            code.op_u8(ALOAD, 4);
            code.member(
                INVOKEVIRTUAL,
                "java/lang/reflect/Field",
                "set",
                "(Ljava/lang/Object;Ljava/lang/Object;)V",
                false,
            );
            code.op(RETURN);
            methods.push(MethodDef {
                access: ACC_PRIVATE | ACC_STATIC,
                name: "$set".to_owned(),
                desc:
                    "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;ZLjava/lang/Object;)V"
                        .to_owned(),
                max_locals: 7,
                code,
                exceptions: Vec::new(),
            });
        }
        if helpers.call {
            let mut code = CodeBuilder::new();
            // target0 owner1 name2 paramTypes3 args4 isStatic5 method6 ex7
            code.op_u8(ALOAD, 1);
            code.member(
                INVOKESTATIC,
                class_name,
                "$class",
                "(Ljava/lang/String;)Ljava/lang/Class;",
                false,
            );
            code.op_u8(ALOAD, 2);
            code.op_u8(ALOAD, 3);
            code.member(
                INVOKEVIRTUAL,
                "java/lang/Class",
                "getDeclaredMethod",
                "(Ljava/lang/String;[Ljava/lang/Class;)Ljava/lang/reflect/Method;",
                false,
            );
            code.op_u8(ASTORE, 6);
            code.op_u8(ALOAD, 6);
            code.op(ICONST_1);
            code.member(
                INVOKEVIRTUAL,
                "java/lang/reflect/Method",
                "setAccessible",
                "(Z)V",
                false,
            );
            let try_start = code.new_label();
            let instance = code.new_label();
            let done = code.new_label();
            let try_end = code.new_label();
            let handler = code.new_label();
            code.mark(try_start);
            code.op_u8(ALOAD, 6);
            code.op_u8(ILOAD, 5);
            code.branch(IFEQ, instance);
            code.op(ACONST_NULL);
            code.branch(GOTO, done);
            code.mark(instance);
            code.op_u8(ALOAD, 0);
            code.mark(done);
            code.op_u8(ALOAD, 4);
            code.member(
                INVOKEVIRTUAL,
                "java/lang/reflect/Method",
                "invoke",
                "(Ljava/lang/Object;[Ljava/lang/Object;)Ljava/lang/Object;",
                false,
            );
            code.mark(try_end);
            code.op(ARETURN);
            code.mark(handler);
            code.op_u8(ASTORE, 7);
            code.op_u8(ALOAD, 7);
            code.member(
                INVOKEVIRTUAL,
                "java/lang/reflect/InvocationTargetException",
                "getCause",
                "()Ljava/lang/Throwable;",
                false,
            );
            code.op(ATHROW);
            methods.push(MethodDef {
                access: ACC_PRIVATE | ACC_STATIC,
                name: "$call".to_owned(),
                desc: "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;[Ljava/lang/Class;[Ljava/lang/Object;Z)Ljava/lang/Object;".to_owned(),
                max_locals: 8,
                code,
                exceptions: vec![ExceptionEntry {
                    start: try_start,
                    end: try_end,
                    handler,
                    catch_type: Some("java/lang/reflect/InvocationTargetException".to_owned()),
                }],
            });
        }
        if helpers.new {
            let mut code = CodeBuilder::new();
            // owner0 paramTypes1 args2 class3 ctor4 ex5
            code.op_u8(ALOAD, 0);
            code.member(
                INVOKESTATIC,
                class_name,
                "$class",
                "(Ljava/lang/String;)Ljava/lang/Class;",
                false,
            );
            code.op_u8(ASTORE, 3);
            code.op_u8(ALOAD, 3);
            code.op_u8(ALOAD, 1);
            code.member(
                INVOKEVIRTUAL,
                "java/lang/Class",
                "getDeclaredConstructor",
                "([Ljava/lang/Class;)Ljava/lang/reflect/Constructor;",
                false,
            );
            code.op_u8(ASTORE, 4);
            code.op_u8(ALOAD, 4);
            code.op(ICONST_1);
            code.member(
                INVOKEVIRTUAL,
                "java/lang/reflect/Constructor",
                "setAccessible",
                "(Z)V",
                false,
            );
            let try_start = code.new_label();
            let try_end = code.new_label();
            let handler = code.new_label();
            code.mark(try_start);
            code.op_u8(ALOAD, 4);
            code.op_u8(ALOAD, 2);
            code.member(
                INVOKEVIRTUAL,
                "java/lang/reflect/Constructor",
                "newInstance",
                "([Ljava/lang/Object;)Ljava/lang/Object;",
                false,
            );
            code.mark(try_end);
            code.op(ARETURN);
            code.mark(handler);
            code.op_u8(ASTORE, 5);
            code.op_u8(ALOAD, 5);
            code.member(
                INVOKEVIRTUAL,
                "java/lang/reflect/InvocationTargetException",
                "getCause",
                "()Ljava/lang/Throwable;",
                false,
            );
            code.op(ATHROW);
            methods.push(MethodDef {
                access: ACC_PRIVATE | ACC_STATIC,
                name: "$new".to_owned(),
                desc: "(Ljava/lang/String;[Ljava/lang/Class;[Ljava/lang/Object;)Ljava/lang/Object;"
                    .to_owned(),
                max_locals: 6,
                code,
                exceptions: vec![ExceptionEntry {
                    start: try_start,
                    end: try_end,
                    handler,
                    catch_type: Some("java/lang/reflect/InvocationTargetException".to_owned()),
                }],
            });
        }
        if helpers.is_instance {
            let mut code = CodeBuilder::new();
            code.op_u8(ALOAD, 1);
            code.member(
                INVOKESTATIC,
                class_name,
                "$class",
                "(Ljava/lang/String;)Ljava/lang/Class;",
                false,
            );
            code.op_u8(ALOAD, 0);
            code.member(
                INVOKEVIRTUAL,
                "java/lang/Class",
                "isInstance",
                "(Ljava/lang/Object;)Z",
                false,
            );
            code.op(IRETURN);
            methods.push(MethodDef {
                access: ACC_PRIVATE | ACC_STATIC,
                name: "$isInstance".to_owned(),
                desc: "(Ljava/lang/Object;Ljava/lang/String;)Z".to_owned(),
                max_locals: 2,
                code,
                exceptions: Vec::new(),
            });
        }
        if helpers.check_cast {
            let mut code = CodeBuilder::new();
            code.op_u8(ALOAD, 1);
            code.member(
                INVOKESTATIC,
                class_name,
                "$class",
                "(Ljava/lang/String;)Ljava/lang/Class;",
                false,
            );
            code.op_u8(ASTORE, 2);
            let ok = code.new_label();
            code.op_u8(ALOAD, 0);
            code.branch(IFNULL, ok);
            code.op_u8(ALOAD, 2);
            code.op_u8(ALOAD, 0);
            code.member(
                INVOKEVIRTUAL,
                "java/lang/Class",
                "isInstance",
                "(Ljava/lang/Object;)Z",
                false,
            );
            code.branch(IFNE, ok);
            code.class_ref(NEW, "java/lang/ClassCastException");
            code.op(DUP);
            code.member(
                INVOKESPECIAL,
                "java/lang/ClassCastException",
                "<init>",
                "()V",
                false,
            );
            code.op(ATHROW);
            code.mark(ok);
            code.op_u8(ALOAD, 0);
            code.op(ARETURN);
            methods.push(MethodDef {
                access: ACC_PRIVATE | ACC_STATIC,
                name: "$checkCast".to_owned(),
                desc: "(Ljava/lang/Object;Ljava/lang/String;)Ljava/lang/Object;".to_owned(),
                max_locals: 3,
                code,
                exceptions: Vec::new(),
            });
        }
        for method in methods {
            class.add_method(method);
        }
        Ok(())
    }

    fn current_code(&mut self) -> &mut CodeBuilder {
        &mut self.scopes.last_mut().unwrap().code
    }

    fn current_scope(&self) -> &LambdaScope {
        self.scopes.last().unwrap()
    }

    fn current_scope_mut(&mut self) -> &mut LambdaScope {
        self.scopes.last_mut().unwrap()
    }

    fn alloc_temp(&mut self, desc: &str) -> u16 {
        self.current_scope_mut().alloc_slot(desc)
    }

    fn adapt_top_with(
        &mut self,
        from: &str,
        to: &str,
        mode: ConversionMode,
        constant: Option<IntConstant>,
    ) -> Result<(), String> {
        if from != to && is_ref_desc(from) && is_ref_desc(to) && !self.desc_accessible(to) {
            return Ok(());
        }
        let code = self.current_code();
        emit_conversion(code, from, to, mode, constant)
    }

    fn adapt_top(&mut self, from: &str, to: &str) -> Result<(), String> {
        self.adapt_top_with(from, to, ConversionMode::Assignment, None)
    }

    fn adapt_top_cast(&mut self, from: &str, to: &str) -> Result<(), String> {
        self.adapt_top_with(from, to, ConversionMode::Cast, None)
    }

    fn convert_expr_top(&mut self, expr: &Expr, from: &str, to: &str) -> Result<(), String> {
        let constant = int_constant_expr(expr);
        self.adapt_top_with(from, to, ConversionMode::Assignment, constant)
    }

    fn convert_arg_top(&mut self, expr: &Expr, from: &str, to: &str) -> Result<(), String> {
        let constant = int_constant_expr(expr);
        self.adapt_top_with(from, to, ConversionMode::Invocation, constant)
    }

    fn emit_load_local(&mut self, slot: u16, desc: &str) {
        emit_load(self.current_code(), slot, desc);
    }

    fn emit_store_local(&mut self, slot: u16, desc: &str) {
        emit_store(self.current_code(), slot, desc);
    }

    fn load_this_value(&mut self) -> Result<String, String> {
        if self.frame.is_static {
            return Err("there is no 'this' in a static method".to_owned());
        }
        let key = CaptureKey::This;
        let frame_desc = self.frame_desc.clone();
        let capture_desc = if self.desc_accessible(&frame_desc) {
            frame_desc
        } else {
            "Ljava/lang/Object;".to_owned()
        };
        let field_index = self.ensure_current_capture(key, &capture_desc)?;
        let scope = self.scopes.last().unwrap();
        let field = scope.fields[field_index as usize].clone();
        let class_name = scope.class_name.clone();
        let code = &mut self.scopes.last_mut().unwrap().code;
        code.op_u8(ALOAD, 0);
        code.member(GETFIELD, &class_name, &field.name, &field.desc, false);
        Ok(field.desc)
    }

    fn ensure_current_capture(&mut self, key: CaptureKey, desc: &str) -> Result<u16, String> {
        let scope_index = self.scopes.len() - 1;
        if let Some(index) = self.scopes[scope_index].capture_fields.get(&key) {
            return Ok(*index);
        }
        let source = if let Some(parent) = self.scopes[scope_index].parent {
            self.ensure_in_parent(parent, &key, desc)?
        } else {
            match &key {
                CaptureKey::This => {
                    if self.frame.is_static {
                        return Err("there is no 'this' in a static method".to_owned());
                    }
                    let field_index = self.add_scope_field(
                        scope_index,
                        key.clone(),
                        desc,
                        FieldOrigin::Top(TopCapture::This),
                    );
                    return Ok(field_index);
                }
                CaptureKey::Name(name) => {
                    let Some((slot, signature)) = self.frame_locals.get(name).cloned() else {
                        return Err(format!(
                            "cannot capture the local variable '{name}' in a lambda expression"
                        ));
                    };
                    let capture = TopCapture::Local { slot, signature };
                    let field_index = self.add_scope_field(
                        scope_index,
                        key.clone(),
                        desc,
                        FieldOrigin::Top(capture),
                    );
                    return Ok(field_index);
                }
            }
        };
        Ok(self.add_scope_field(scope_index, key, desc, FieldOrigin::Child(source)))
    }

    fn add_scope_field(
        &mut self,
        scope_index: usize,
        key: CaptureKey,
        desc: &str,
        origin: FieldOrigin,
    ) -> u16 {
        let scope = &mut self.scopes[scope_index];
        let index = scope.fields.len() as u16;
        let name = format!("$c{index}");
        scope.fields.push(LambdaField {
            name,
            desc: desc.to_owned(),
        });
        scope.field_origins.push(origin);
        scope.capture_fields.insert(key, index);
        index
    }

    fn ensure_in_parent(
        &mut self,
        parent: usize,
        key: &CaptureKey,
        desc: &str,
    ) -> Result<ChildSource, String> {
        if let CaptureKey::Name(name) = key {
            if let Some(local) = self.scopes[parent].lookup_local(name) {
                return Ok(ChildSource::Local {
                    slot: local.slot,
                    desc: local.desc,
                });
            }
        }
        if let Some(index) = self.scopes[parent].capture_fields.get(key) {
            let field = self.scopes[parent].fields[*index as usize].clone();
            return Ok(ChildSource::Field {
                index: *index,
                desc: field.desc,
            });
        }
        let source = if let Some(grand) = self.scopes[parent].parent {
            self.ensure_in_parent(grand, key, desc)?
        } else if matches!(key, CaptureKey::This) {
            if self.frame.is_static {
                return Err("there is no 'this' in a static method".to_owned());
            }
            let index = self.add_scope_field(
                parent,
                key.clone(),
                desc,
                FieldOrigin::Top(TopCapture::This),
            );
            let field = self.scopes[parent].fields[index as usize].clone();
            return Ok(ChildSource::Field {
                index,
                desc: field.desc,
            });
        } else if let CaptureKey::Name(name) = key {
            let Some((slot, signature)) = self.frame_locals.get(name).cloned() else {
                return Err(format!(
                    "cannot capture the local variable '{name}' in a lambda expression"
                ));
            };
            let capture = TopCapture::Local { slot, signature };
            let index = self.add_scope_field(parent, key.clone(), desc, FieldOrigin::Top(capture));
            let field = self.scopes[parent].fields[index as usize].clone();
            return Ok(ChildSource::Field {
                index,
                desc: field.desc,
            });
        } else {
            return Err("cannot capture 'this' in a static context".to_owned());
        };
        let index = self.add_scope_field(parent, key.clone(), desc, FieldOrigin::Child(source));
        let field = self.scopes[parent].fields[index as usize].clone();
        Ok(ChildSource::Field {
            index,
            desc: field.desc,
        })
    }

    fn compile_expr(&mut self, expr: &Expr, expected: Option<&str>) -> Result<String, String> {
        let result = self.compile_expr_inner(expr, expected)?;
        Ok(result)
    }

    fn compile_expr_inner(
        &mut self,
        expr: &Expr,
        expected: Option<&str>,
    ) -> Result<String, String> {
        match expr {
            Expr::Literal(lit) => self.compile_literal(lit),
            Expr::Ident(ident) => self.compile_ident(ident),
            Expr::This(_) => self.load_this_value(),
            Expr::Super(_) => self.load_this_value(),
            Expr::Paren { expr, .. } => self.compile_expr(expr, expected),
            Expr::ClassLit { type_expr, .. } => self.compile_class_literal(type_expr),
            Expr::FieldAccess(access) => self.compile_field_read(access),
            Expr::MethodCall(call) => self.compile_call(call),
            Expr::ArrayAccess(access) => self.compile_array_read(access),
            Expr::Cast(cast) => {
                let target = self.desc_from_type(&cast.target_type)?;
                let source = self.compile_expr(&cast.expr, Some(&target))?;
                if source != target {
                    self.adapt_top_cast(&source, &target)?;
                }
                Ok(target)
            }
            Expr::Binary(binary) => self.compile_binary(binary),
            Expr::Unary(unary) => self.compile_unary(unary),
            Expr::Instanceof(instanceof) => self.compile_instanceof(instanceof),
            Expr::Assign(assign) => self.compile_assign(assign),
            Expr::Conditional(conditional) => {
                let target = self
                    .oracle_type_of(conditional.span())
                    .and_then(|name| self.desc_from_name(&name))
                    .unwrap_or_else(|| {
                        let a = self.expr_desc(&conditional.then_expr).unwrap_or_default();
                        let b = self.expr_desc(&conditional.else_expr).unwrap_or_default();
                        lub_desc(&a, &b)
                    });
                self.compile_conditional(conditional, &target)
            }
            Expr::Lambda(lambda) => self.compile_nested_lambda(lambda),
            Expr::MethodRef(method_ref) => self.compile_nested_method_ref(method_ref),
            Expr::NewClass(new_class) => self.compile_new(new_class),
            Expr::ArrayNew(array_new) => self.compile_array_new(array_new, expected),
            Expr::ArrayInit(init) => {
                let target = expected
                    .map(str::to_owned)
                    .or_else(|| {
                        self.oracle_type_of(init.brace_span.0.join(init.brace_span.1))
                            .and_then(|n| self.desc_from_name(&n))
                    })
                    .ok_or_else(|| {
                        "an array initializer needs an expected array type".to_owned()
                    })?;
                self.compile_array_init(init, &target)
            }
            Expr::Switch(switch_expr) => self.compile_switch_expr(switch_expr, expected),
        }
    }

    fn compile_literal(&mut self, lit: &Lit) -> Result<String, String> {
        match lit {
            Lit::Bool(value) => {
                self.current_code()
                    .op(if value.value { ICONST_1 } else { ICONST_0 });
                Ok("Z".to_owned())
            }
            Lit::Char(value) => {
                let text = super::unescape_java(&value.value);
                let ch = text.chars().next().unwrap_or('\0') as u32 as i32;
                self.current_code().ldc(Const::Int(ch));
                Ok("C".to_owned())
            }
            Lit::Str(value) => {
                let text = super::unescape_java(&value.value);
                self.current_code().ldc(Const::String(text));
                Ok("Ljava/lang/String;".to_owned())
            }
            Lit::Int(value) => match super::parse_int_literal(&value.value)? {
                JValue::Int(v) => {
                    self.current_code().ldc(Const::Int(v));
                    Ok("I".to_owned())
                }
                JValue::Long(v) => {
                    self.current_code().ldc(Const::Long(v));
                    Ok("J".to_owned())
                }
                _ => Err("unsupported integer literal".to_owned()),
            },
            Lit::Float(value) => match super::parse_float_literal(&value.value)? {
                JValue::Float(v) => {
                    self.current_code().ldc(Const::Float(v));
                    Ok("F".to_owned())
                }
                JValue::Double(v) => {
                    self.current_code().ldc(Const::Double(v));
                    Ok("D".to_owned())
                }
                _ => Err("unsupported floating point literal".to_owned()),
            },
            Lit::Null(_) => {
                self.current_code().op(ACONST_NULL);
                Ok("Ljava/lang/Object;".to_owned())
            }
        }
    }

    fn compile_ident(&mut self, ident: &java_lang::Ident) -> Result<String, String> {
        if let Some(local) = self.lookup_current_local(&ident.name) {
            self.emit_load_local(local.slot, &local.desc);
            return Ok(local.desc);
        }
        if let Some(local) = self.lookup_local_any(&ident.name) {
            let desc = self
                .oracle_type_of(ident.span())
                .and_then(|name| self.desc_from_name(&name))
                .unwrap_or(local.desc);
            let index = self.ensure_current_capture(CaptureKey::Name(ident.name.clone()), &desc)?;
            return self.emit_captured_field(index);
        }
        if self.frame_locals.contains_key(&ident.name) {
            let local_signature = self.frame_locals[&ident.name].1.clone();
            let desc = self
                .oracle_type_of(ident.span())
                .and_then(|name| self.desc_from_name(&name))
                .unwrap_or(local_signature);
            let index = self.ensure_current_capture(CaptureKey::Name(ident.name.clone()), &desc)?;
            return self.emit_captured_field(index);
        }
        if let Some(field) = self.oracle_field(ident.span()) {
            return self.compile_field_read_by_info(&field, &ident.name, None, ident.span());
        }
        if ident.name == "this" {
            return self.load_this_value();
        }
        if self.oracle_is_type(ident.span()) || self.resolve_type_name(&ident.name).is_ok() {
            return Err(format!(
                "the type '{}' cannot be used as a value in a lambda body",
                ident.name
            ));
        }
        Err(format!(
            "cannot resolve the name '{}' in a lambda body",
            ident.name
        ))
    }

    fn emit_captured_field(&mut self, index: u16) -> Result<String, String> {
        let scope = self.scopes.last().unwrap();
        let field = scope.fields[index as usize].clone();
        let class_name = scope.class_name.clone();
        let code = &mut self.scopes.last_mut().unwrap().code;
        code.op_u8(ALOAD, 0);
        code.member(GETFIELD, &class_name, &field.name, &field.desc, false);
        Ok(field.desc)
    }

    fn compile_class_literal(&mut self, ty: &Type) -> Result<String, String> {
        match ty {
            Type::Primitive(primitive) => {
                let wrapper = match primitive.kind {
                    PrimitiveTypeKind::Boolean => "java/lang/Boolean",
                    PrimitiveTypeKind::Byte => "java/lang/Byte",
                    PrimitiveTypeKind::Char => "java/lang/Character",
                    PrimitiveTypeKind::Short => "java/lang/Short",
                    PrimitiveTypeKind::Int => "java/lang/Integer",
                    PrimitiveTypeKind::Long => "java/lang/Long",
                    PrimitiveTypeKind::Float => "java/lang/Float",
                    PrimitiveTypeKind::Double => "java/lang/Double",
                };
                self.current_code()
                    .member(GETSTATIC, wrapper, "TYPE", "Ljava/lang/Class;", false);
                Ok("Ljava/lang/Class;".to_owned())
            }
            Type::Reference(_) => {
                let desc = self.desc_from_type(ty)?;
                let cp_name = if desc.starts_with('[') {
                    desc.clone()
                } else {
                    desc_internal(&desc)
                };
                self.current_code().ldc(Const::Class(cp_name));
                Ok("Ljava/lang/Class;".to_owned())
            }
            Type::Void(_) => {
                self.current_code().member(
                    GETSTATIC,
                    "java/lang/Void",
                    "TYPE",
                    "Ljava/lang/Class;",
                    false,
                );
                Ok("Ljava/lang/Class;".to_owned())
            }
        }
    }

    fn compile_field_read(
        &mut self,
        access: &java_lang::ast::FieldAccessExpr,
    ) -> Result<String, String> {
        if access.field.name == "length" {
            let target_desc = self.expr_desc(&access.target)?;
            if target_desc.starts_with('[') {
                let _desc = self.compile_expr(&access.target, None)?;
                self.current_code().op(ARRAYLENGTH);
                return Ok("I".to_owned());
            }
        }
        if receiver_has_anonymous_class(&access.target) {
            return Err("anonymous classes are not supported in lambda bodies".to_owned());
        }
        if let Some(field) = self.oracle_field(access.field.span()) {
            return self.compile_field_read_by_info(
                &field,
                &access.field.name,
                Some(&access.target),
                access.field.span(),
            );
        }
        let target_desc = self.expr_desc(&access.target);
        if let Ok(desc) = target_desc {
            if desc == "Ljava/lang/Class;" && access.field.name == "class" {
                return self.compile_expr(&access.target, None);
            }
        }
        Err(format!(
            "cannot resolve the field '{}' in a lambda body",
            self.snippet(access.span())
        ))
    }

    fn compile_field_read_by_info(
        &mut self,
        info: &super::super::oracle::FieldInfo,
        name: &str,
        explicit_target: Option<&Expr>,
        span: java_lang::Span,
    ) -> Result<String, String> {
        let owner_id = self.resolve_owner(&info.owner_key)?;
        let (_, field) = self.resolve_field(owner_id, name)?;
        let field_desc = field.signature.clone();
        let target_semantic = self
            .oracle_type_of(span)
            .and_then(|n| self.desc_from_name(&n))
            .unwrap_or_else(|| field_desc.clone());
        let prepared = self.prepare_field_lvalue(info, name, explicit_target)?;
        self.load_lvalue(&prepared)?;
        if target_semantic != field_desc {
            self.adapt_top(&field_desc, &target_semantic)?;
        }
        Ok(target_semantic)
    }

    fn is_interface_id(&self, class_id: u64) -> bool {
        self.session.class_tag(class_id) == 2
    }

    fn push_string(&mut self, text: &str) {
        self.current_code().ldc(Const::String(text.to_owned()));
    }

    fn resolve_type_path(&mut self, expr: &Expr) -> Result<String, String> {
        match expr {
            Expr::Ident(ident) => self.resolve_type_name(&ident.name),
            Expr::FieldAccess(_) => {
                let mut parts = Vec::new();
                let mut current = expr;
                loop {
                    match current {
                        Expr::FieldAccess(a) => {
                            parts.push(a.field.name.clone());
                            current = &a.target;
                        }
                        Expr::Ident(i) => {
                            parts.push(i.name.clone());
                            break;
                        }
                        _ => return Err("not a type path".to_owned()),
                    }
                }
                parts.reverse();
                self.resolve_type_name(&parts.join("."))
            }
            _ => Err("not a type path".to_owned()),
        }
    }

    fn compile_array_read(
        &mut self,
        access: &java_lang::ast::ArrayAccessExpr,
    ) -> Result<String, String> {
        let array_desc = self.compile_expr(&access.array, None)?;
        let element = if array_desc.starts_with('[') {
            array_desc[1..].to_owned()
        } else {
            return Err("indexing a value that is not an array".to_owned());
        };
        let index_desc = self.compile_expr(&access.index, Some("I"))?;
        if index_desc != "I" {
            self.adapt_top(&index_desc, "I")?;
        }
        self.current_code().op(array_load_opcode(&element));
        Ok(element)
    }

    fn compile_binary(&mut self, binary: &java_lang::ast::BinaryExpr) -> Result<String, String> {
        let op = binary.op.op.clone();
        match op {
            BinOp::LAnd | BinOp::LOr => {
                return self.compile_logical(&binary.left, &binary.right, op == BinOp::LAnd);
            }
            _ => {}
        }
        if op == BinOp::Add {
            let left_static = self.expr_desc(&binary.left).unwrap_or_default();
            let right_static = self.expr_desc(&binary.right).unwrap_or_default();
            if left_static == "Ljava/lang/String;" || right_static == "Ljava/lang/String;" {
                return self
                    .compile_string_concat(&[(*binary.left).clone(), (*binary.right).clone()]);
            }
        }
        let left_desc = self.compile_expr(&binary.left, None)?;
        let right_desc = self.compile_expr(&binary.right, None)?;
        self.emit_binary_from_stack(&op, &left_desc, &right_desc, binary.span())
    }

    fn compile_logical(
        &mut self,
        left: &Expr,
        right: &Expr,
        is_and: bool,
    ) -> Result<String, String> {
        let left_desc = self.compile_expr(left, Some("Z"))?;
        self.adapt_top(&left_desc, "Z")?;
        let short = self.current_code().new_label();
        let end = self.current_code().new_label();
        if is_and {
            self.current_code().branch(IFEQ, short);
        } else {
            self.current_code().branch(IFNE, short);
        }
        let right_desc = self.compile_expr(right, Some("Z"))?;
        self.adapt_top(&right_desc, "Z")?;
        self.current_code().branch(GOTO, end);
        self.current_code().mark(short);
        self.current_code()
            .op(if is_and { ICONST_0 } else { ICONST_1 });
        self.current_code().mark(end);
        Ok("Z".to_owned())
    }

    fn compile_string_concat(&mut self, parts: &[Expr]) -> Result<String, String> {
        self.current_code()
            .class_ref(NEW, "java/lang/StringBuilder");
        self.current_code().op(DUP);
        self.current_code().member(
            INVOKESPECIAL,
            "java/lang/StringBuilder",
            "<init>",
            "()V",
            false,
        );
        for part in parts {
            let desc = self.compile_expr(part, None)?;
            self.emit_string_append(&desc)?;
        }
        self.current_code().member(
            INVOKEVIRTUAL,
            "java/lang/StringBuilder",
            "toString",
            "()Ljava/lang/String;",
            false,
        );
        Ok("Ljava/lang/String;".to_owned())
    }

    fn emit_string_append(&mut self, desc: &str) -> Result<(), String> {
        let (method_desc, arg_desc) = match desc {
            "Z" => ("(Z)Ljava/lang/StringBuilder;", "Z"),
            "B" | "S" | "I" => ("(I)Ljava/lang/StringBuilder;", "I"),
            "C" => ("(C)Ljava/lang/StringBuilder;", "C"),
            "J" => ("(J)Ljava/lang/StringBuilder;", "J"),
            "F" => ("(F)Ljava/lang/StringBuilder;", "F"),
            "D" => ("(D)Ljava/lang/StringBuilder;", "D"),
            "Ljava/lang/String;" => (
                "(Ljava/lang/String;)Ljava/lang/StringBuilder;",
                "Ljava/lang/String;",
            ),
            _ => (
                "(Ljava/lang/Object;)Ljava/lang/StringBuilder;",
                "Ljava/lang/Object;",
            ),
        };
        if desc != arg_desc {
            if matches!(arg_desc, "Z" | "I" | "C" | "J" | "F" | "D") && is_primitive_desc(desc) {
                self.adapt_top(desc, arg_desc)?;
            } else if !is_ref_desc(desc) {
                self.adapt_top(desc, "Ljava/lang/Object;")?;
            } else if arg_desc == "Ljava/lang/Object;" {
                // A reference is assignable to Object.
            }
        }
        self.current_code().member(
            INVOKEVIRTUAL,
            "java/lang/StringBuilder",
            "append",
            method_desc,
            false,
        );
        Ok(())
    }

    fn emit_binary_from_stack(
        &mut self,
        op: &BinOp,
        left_desc: &str,
        right_desc: &str,
        span: java_lang::Span,
    ) -> Result<String, String> {
        match op {
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => {
                let promoted = promote_desc(left_desc, right_desc);
                self.emit_binary_with_temp_adapt(op, left_desc, right_desc, &promoted, span)
            }
            BinOp::And | BinOp::Or | BinOp::Xor => {
                if is_boolean_desc(left_desc) && is_boolean_desc(right_desc) {
                    let code = self.current_code();
                    if left_desc != "Z" {
                        // boolean wrappers are unboxed below through promote path
                    }
                    let _ = code;
                    return self.emit_binary_with_temp_adapt(op, left_desc, right_desc, "Z", span);
                }
                let promoted = promote_desc(left_desc, right_desc);
                self.emit_binary_with_temp_adapt(op, left_desc, right_desc, &promoted, span)
            }
            BinOp::LShift | BinOp::RShift | BinOp::URShift => {
                let pushed = promote_desc(left_desc, left_desc);
                self.emit_binary_with_temp_adapt(op, left_desc, right_desc, &pushed, span)
            }
            BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge => {
                let promoted = promote_desc(left_desc, right_desc);
                self.emit_binary_with_temp_adapt(op, left_desc, right_desc, &promoted, span)
            }
            BinOp::Eq | BinOp::Ne => {
                self.emit_binary_with_temp_adapt(op, left_desc, right_desc, "", span)
            }
            BinOp::LAnd | BinOp::LOr => Err("internal logical operator error".to_owned()),
        }
    }

    fn emit_binary_with_temp_adapt(
        &mut self,
        op: &BinOp,
        left_desc: &str,
        right_desc: &str,
        promoted: &str,
        span: java_lang::Span,
    ) -> Result<String, String> {
        let _ = span;
        // Values currently on the stack: left, right.
        match op {
            BinOp::Add
            | BinOp::Sub
            | BinOp::Mul
            | BinOp::Div
            | BinOp::Rem
            | BinOp::And
            | BinOp::Or
            | BinOp::Xor
            | BinOp::LShift
            | BinOp::RShift
            | BinOp::URShift => {
                // Store right temp, adapt left, load right, adapt right.
                let right_slot = self.alloc_temp(right_desc);
                self.emit_store_local(right_slot, right_desc);
                if op == &BinOp::And
                    || op == &BinOp::Or
                    || op == &BinOp::Xor
                    || matches!(op, BinOp::LShift | BinOp::RShift | BinOp::URShift)
                {
                    if is_boolean_desc(left_desc) && is_boolean_desc(right_desc) {
                        self.adapt_top(left_desc, "Z")?;
                        self.emit_load_local(right_slot, right_desc);
                        self.adapt_top(right_desc, "Z")?;
                        return self.emit_int_binary(op, "Z");
                    }
                }
                self.adapt_top(left_desc, promoted)?;
                self.emit_load_local(right_slot, right_desc);
                if matches!(op, BinOp::LShift | BinOp::RShift | BinOp::URShift) {
                    // Shift count is an int on the JVM stack.
                    let right_promoted = if promoted == "J" { "J" } else { "I" };
                    if right_promoted == "J"
                        && !is_long_desc(right_desc)
                        && !right_desc.starts_with("Ljava/lang/Long;")
                    {
                        // Right operand must be converted to int.
                    }
                    if promoted == "J" {
                        if right_desc == "J" || right_desc == "Ljava/lang/Long;" {
                            // JVM lshl takes an int count.
                            self.adapt_top(right_desc, "I")?;
                        } else {
                            self.adapt_top(right_desc, "I")?;
                        }
                    } else {
                        self.adapt_top(right_desc, "I")?;
                    }
                } else {
                    self.adapt_top(right_desc, promoted)?;
                }
                let code = match (promoted, op) {
                    ("J", BinOp::Add) => LADD,
                    ("J", BinOp::Sub) => LSUB,
                    ("J", BinOp::Mul) => LMUL,
                    ("J", BinOp::Div) => LDIV,
                    ("J", BinOp::Rem) => LREM,
                    ("J", BinOp::And) => LAND,
                    ("J", BinOp::Or) => LOR,
                    ("J", BinOp::Xor) => LXOR,
                    ("J", BinOp::LShift) => LSHL,
                    ("J", BinOp::RShift) => LSHR,
                    ("J", BinOp::URShift) => LUSHR,
                    ("F", BinOp::Add) => FADD,
                    ("F", BinOp::Sub) => FSUB,
                    ("F", BinOp::Mul) => FMUL,
                    ("F", BinOp::Div) => FDIV,
                    ("F", BinOp::Rem) => FREM,
                    ("D", BinOp::Add) => DADD,
                    ("D", BinOp::Sub) => DSUB,
                    ("D", BinOp::Mul) => DMUL,
                    ("D", BinOp::Div) => DDIV,
                    ("D", BinOp::Rem) => DREM,
                    (_, BinOp::Add) => IADD,
                    (_, BinOp::Sub) => ISUB,
                    (_, BinOp::Mul) => IMUL,
                    (_, BinOp::Div) => IDIV,
                    (_, BinOp::Rem) => IREM,
                    (_, BinOp::And) => IAND,
                    (_, BinOp::Or) => IOR,
                    (_, BinOp::Xor) => IXOR,
                    (_, BinOp::LShift) => ISHL,
                    (_, BinOp::RShift) => ISHR,
                    _ => IUSHR,
                };
                self.current_code().op(code);
                Ok(promoted.to_owned())
            }
            BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge => {
                let right_slot = self.alloc_temp(right_desc);
                self.emit_store_local(right_slot, right_desc);
                self.adapt_top(left_desc, promoted)?;
                self.emit_load_local(right_slot, right_desc);
                self.adapt_top(right_desc, promoted)?;
                self.emit_compare(op, promoted)
            }
            BinOp::Eq | BinOp::Ne => {
                let eq = op == &BinOp::Eq;
                if is_primitive_desc(left_desc) || is_primitive_desc(right_desc) {
                    let lp = numeric_primitive_desc(left_desc).unwrap_or_else(|| "I".to_owned());
                    let rp = numeric_primitive_desc(right_desc).unwrap_or_else(|| "I".to_owned());
                    let promoted = promote_prim(&lp, &rp);
                    let right_slot = self.alloc_temp(right_desc);
                    self.emit_store_local(right_slot, right_desc);
                    self.adapt_top(left_desc, &promoted)?;
                    self.emit_load_local(right_slot, right_desc);
                    self.adapt_top(right_desc, &promoted)?;
                    match promoted.as_str() {
                        "J" => {
                            self.current_code().op(LCMP);
                            let true_label = self.current_code().new_label();
                            let end = self.current_code().new_label();
                            self.current_code()
                                .branch(if eq { IFEQ } else { IFNE }, true_label);
                            self.current_code().op(ICONST_0);
                            self.current_code().branch(GOTO, end);
                            self.current_code().mark(true_label);
                            self.current_code().op(ICONST_1);
                            self.current_code().mark(end);
                        }
                        "F" | "D" => {
                            self.current_code()
                                .op(if promoted == "F" { FCMPL } else { DCMPL });
                            let true_label = self.current_code().new_label();
                            let end = self.current_code().new_label();
                            self.current_code()
                                .branch(if eq { IFEQ } else { IFNE }, true_label);
                            self.current_code().op(ICONST_0);
                            self.current_code().branch(GOTO, end);
                            self.current_code().mark(true_label);
                            self.current_code().op(ICONST_1);
                            self.current_code().mark(end);
                        }
                        _ => {
                            let true_label = self.current_code().new_label();
                            let end = self.current_code().new_label();
                            self.current_code()
                                .branch(if eq { IF_ICMPEQ } else { IF_ICMPNE }, true_label);
                            self.current_code().op(ICONST_0);
                            self.current_code().branch(GOTO, end);
                            self.current_code().mark(true_label);
                            self.current_code().op(ICONST_1);
                            self.current_code().mark(end);
                        }
                    }
                    return Ok("Z".to_owned());
                }
                let true_label = self.current_code().new_label();
                let end = self.current_code().new_label();
                self.current_code()
                    .branch(if eq { IF_ACMPEQ } else { IF_ACMPNE }, true_label);
                self.current_code().op(ICONST_0);
                self.current_code().branch(GOTO, end);
                self.current_code().mark(true_label);
                self.current_code().op(ICONST_1);
                self.current_code().mark(end);
                Ok("Z".to_owned())
            }
            _ => Err("unsupported binary operator".to_owned()),
        }
    }

    fn emit_int_binary(&mut self, op: &BinOp, result: &str) -> Result<String, String> {
        self.current_code().op(match op {
            BinOp::And => IAND,
            BinOp::Or => IOR,
            BinOp::Xor => IXOR,
            _ => return Err("unexpected logical operator".to_owned()),
        });
        Ok(result.to_owned())
    }

    fn emit_compare(&mut self, op: &BinOp, promoted: &str) -> Result<String, String> {
        let true_label = self.current_code().new_label();
        let end = self.current_code().new_label();
        match promoted {
            "J" => {
                self.current_code().op(LCMP);
                let branch_op = match op {
                    BinOp::Lt => IFLT,
                    BinOp::Gt => IFGT,
                    BinOp::Le => IFLE,
                    _ => IFGE,
                };
                self.current_code().branch(branch_op, true_label);
            }
            "F" | "D" => {
                let is_less = matches!(op, BinOp::Lt | BinOp::Le);
                if promoted == "F" {
                    self.current_code().op(if is_less { FCMPG } else { FCMPL });
                } else {
                    self.current_code().op(if is_less { DCMPG } else { DCMPL });
                }
                let branch_op = match op {
                    BinOp::Lt => IFLT,
                    BinOp::Gt => IFGT,
                    BinOp::Le => IFLE,
                    _ => IFGE,
                };
                self.current_code().branch(branch_op, true_label);
            }
            _ => {
                self.current_code()
                    .branch(branch_int_compare(op), true_label);
            }
        }
        self.current_code().op(ICONST_0);
        self.current_code().branch(GOTO, end);
        self.current_code().mark(true_label);
        self.current_code().op(ICONST_1);
        self.current_code().mark(end);
        Ok("Z".to_owned())
    }

    fn compile_unary(&mut self, unary: &java_lang::ast::UnaryExpr) -> Result<String, String> {
        match unary.op {
            UnaryOp::Not => {
                let desc = self.compile_expr(&unary.expr, Some("Z"))?;
                self.adapt_top(&desc, "Z")?;
                self.current_code().op(ICONST_1);
                self.current_code().op(IXOR);
                Ok("Z".to_owned())
            }
            UnaryOp::Neg | UnaryOp::BitNot => {
                let inner = self.compile_expr(&unary.expr, None)?;
                let promoted = promote_desc(&inner, &inner);
                self.adapt_top(&inner, &promoted)?;
                let opcode = match (unary.op.clone(), promoted.as_str()) {
                    (UnaryOp::Neg, "D") => DNEG,
                    (UnaryOp::Neg, "F") => FNEG,
                    (UnaryOp::Neg, "J") => LNEG,
                    (UnaryOp::Neg, _) => INEG,
                    (_, "J") => {
                        self.current_code().ldc(Const::Long(-1));
                        LXOR
                    }
                    (_, _) => {
                        self.current_code().op(ICONST_M1);
                        IXOR
                    }
                };
                self.current_code().op(opcode);
                Ok(promoted)
            }
            UnaryOp::PreInc | UnaryOp::PreDec | UnaryOp::PostInc | UnaryOp::PostDec => {
                let prepared = self.prepare_lvalue(&expr_to_assign_target(&unary.expr)?)?;
                self.emit_inc_dec("I", &prepared, &unary.op)
            }
        }
    }

    fn compile_instanceof(
        &mut self,
        instanceof: &java_lang::ast::InstanceofExpr,
    ) -> Result<String, String> {
        let (target_ty, pattern_name) = match &instanceof.pattern {
            java_lang::ast::InstanceofPattern::Type(ty) => (ty.clone(), None),
            java_lang::ast::InstanceofPattern::Pattern(Pattern::TypePattern(tp)) => (
                tp.ty.clone(),
                tp.name.as_ref().map(|ident| ident.name.clone()),
            ),
            java_lang::ast::InstanceofPattern::Pattern(Pattern::RecordPattern(_)) => {
                return Err("record patterns are not supported in lambda bodies".to_owned());
            }
            java_lang::ast::InstanceofPattern::Pattern(Pattern::Unnamed(_)) => {
                return Err("unnamed patterns are not supported in lambda bodies".to_owned());
            }
        };
        let source_desc = self.compile_expr(&instanceof.expr, None)?;
        if !is_ref_desc(&source_desc) {
            return Err("instanceof needs a reference value".to_owned());
        }
        let target = self.desc_from_type(&target_ty)?;
        if !is_ref_desc(&target) {
            return Err("an instanceof pattern needs a reference type".to_owned());
        }
        let source_slot = self.alloc_temp(&source_desc);
        self.emit_store_local(source_slot, &source_desc);
        let pattern_binding = if let Some(name) = pattern_name {
            let slot = self.alloc_temp(&target);
            self.current_code().op(ACONST_NULL);
            self.emit_store_local(slot, &target);
            Some((name, slot))
        } else {
            None
        };
        self.emit_load_local(source_slot, &source_desc);
        if let Some(target_internal) = target.strip_prefix('L').and_then(|s| s.strip_suffix(';')) {
            if !self.type_accessible_internal(target_internal) {
                let scope_name = self.current_scope().class_name.clone();
                self.current_scope_mut().helpers.is_instance = true;
                self.current_scope_mut().helpers.class = true;
                let binary = target_internal.replace('/', ".");
                self.push_string(&binary);
                self.current_code().member(
                    INVOKESTATIC,
                    &scope_name,
                    "$isInstance",
                    "(Ljava/lang/Object;Ljava/lang/String;)Z",
                    false,
                );
            } else {
                self.current_code().class_ref(INSTANCEOF, target_internal);
            }
        } else if target.starts_with('[') {
            self.current_code().class_ref(INSTANCEOF, &target);
        } else {
            return Err(format!("cannot use instanceof with {target}"));
        }
        if let Some((name, slot)) = pattern_binding {
            let false_label = self.current_code().new_label();
            self.current_code().op(DUP);
            self.current_code().branch(IFEQ, false_label);
            self.emit_load_local(source_slot, &source_desc);
            self.adapt_top(&source_desc, &target)?;
            self.emit_store_local(slot, &target);
            self.current_code().mark(false_label);
            self.current_scope_mut()
                .local_scopes
                .last_mut()
                .unwrap()
                .insert(name, LocalVar { slot, desc: target });
        }
        Ok("Z".to_owned())
    }

    fn compile_conditional(
        &mut self,
        conditional: &java_lang::ast::ConditionalExpr,
        target: &str,
    ) -> Result<String, String> {
        let cond = self.compile_expr(&conditional.cond, Some("Z"))?;
        self.adapt_top(&cond, "Z")?;
        let else_label = self.current_code().new_label();
        let end_label = self.current_code().new_label();
        self.current_code().branch(IFEQ, else_label);
        let then_desc = self.compile_expr(&conditional.then_expr, Some(target))?;
        self.convert_expr_top(&conditional.then_expr, &then_desc, target)?;
        self.current_code().branch(GOTO, end_label);
        self.current_code().mark(else_label);
        let else_desc = self.compile_expr(&conditional.else_expr, Some(target))?;
        self.convert_expr_top(&conditional.else_expr, &else_desc, target)?;
        self.current_code().mark(end_label);
        Ok(target.to_owned())
    }

    fn compile_nested_lambda(&mut self, lambda: &LambdaExpr) -> Result<String, String> {
        let target_name = self.oracle_type_of(lambda.span).ok_or_else(|| {
            format!(
                "cannot determine the functional interface of the lambda '{}'",
                self.snippet(lambda.span)
            )
        })?;
        let child = self.compile_lambda_class(lambda, &target_name)?;
        self.current_code().class_ref(NEW, &child.name);
        self.current_code().op(DUP);
        let child_params = parse_method_desc(&child.constructor_desc).0;
        for (index, source) in child.child_sources.iter().enumerate() {
            let target_desc = child_params
                .get(index)
                .cloned()
                .unwrap_or_else(|| "Ljava/lang/Object;".to_owned());
            match source {
                ChildSource::Local { slot, desc } => {
                    self.emit_load_local(*slot, desc);
                    self.adapt_top(desc, &target_desc)?;
                }
                ChildSource::Field { index, desc } => {
                    let scope = self.scopes.last().unwrap();
                    let field = scope.fields[*index as usize].clone();
                    let class_name = scope.class_name.clone();
                    self.current_code().op_u8(ALOAD, 0);
                    self.current_code().member(
                        GETFIELD,
                        &class_name,
                        &field.name,
                        &field.desc,
                        false,
                    );
                    let actual = desc.clone();
                    if actual != target_desc {
                        self.adapt_top(&actual, &target_desc)?;
                    }
                }
            }
        }
        self.current_code().member(
            INVOKESPECIAL,
            &child.name,
            "<init>",
            &child.constructor_desc,
            false,
        );
        Ok(format!("L{};", child.name))
    }

    fn compile_nested_method_ref(&mut self, method_ref: &MethodRefExpr) -> Result<String, String> {
        self.compile_nested_method_ref_real(method_ref)
    }

    fn compile_new(&mut self, new_class: &NewClassExpr) -> Result<String, String> {
        if new_class.body.is_some() {
            return Err("anonymous classes are not supported in lambda bodies".to_owned());
        }
        let class_name = path_text(&new_class.class_type);
        let info = self
            .oracle_call(new_class.class_type.last_ident().span())
            .ok_or_else(|| format!("cannot resolve the constructor of '{class_name}'"))?;
        let owner_id = self.resolve_owner(&info.owner_key)?;
        let (declaring_id, ctor) = self.resolve_constructor(owner_id, &info.erased_params)?;
        let owner_internal = self.class_internal(declaring_id)?;
        let owner_desc = self.class_desc(declaring_id)?;
        let owner_binary = self.owner_binary(declaring_id)?;
        let semantic = self
            .oracle_type_of(new_class.span())
            .and_then(|n| self.desc_from_name(&n))
            .unwrap_or_else(|| owner_desc.clone());
        let reflection = self.needs_reflection(ctor.mods, declaring_id)?;
        let param_descs = ctor.params.clone();
        let is_varargs = info.is_varargs || (ctor.mods & 0x0080 != 0);
        let arg_slots =
            self.compile_invocation_arguments(&new_class.args, &param_descs, is_varargs)?;
        if reflection {
            let scope_name = self.current_scope().class_name.clone();
            self.current_scope_mut().helpers.new = true;
            self.current_scope_mut().helpers.class = true;
            self.push_string(&owner_binary);
            self.emit_class_array(&param_descs)?;
            self.emit_boxed_args_array(&arg_slots, &param_descs)?;
            self.current_code().member(
                INVOKESTATIC,
                &scope_name,
                "$new",
                "(Ljava/lang/String;[Ljava/lang/Class;[Ljava/lang/Object;)Ljava/lang/Object;",
                false,
            );
            self.adapt_top("Ljava/lang/Object;", &semantic)?;
            return Ok(semantic);
        }
        self.current_code().class_ref(NEW, &owner_internal);
        self.current_code().op(DUP);
        for (slot, desc) in &arg_slots {
            self.emit_load_local(*slot, desc);
        }
        self.current_code().member(
            INVOKESPECIAL,
            &owner_internal,
            "<init>",
            &ctor.signature,
            false,
        );
        if semantic != owner_desc {
            self.adapt_top(&owner_desc, &semantic)?;
        }
        Ok(semantic)
    }

    fn compile_array_new(
        &mut self,
        array_new: &ArrayNewExpr,
        expected: Option<&str>,
    ) -> Result<String, String> {
        let full_desc = match expected {
            Some(desc) if desc.starts_with('[') => desc.to_owned(),
            _ => {
                let element = self.desc_from_type(&array_new.elem_type)?;
                let dims = array_new.dims.len().max(array_new.dim_exprs.len()).max(1);
                let mut desc = String::new();
                for _ in 0..dims {
                    desc.push('[');
                }
                desc.push_str(&element);
                desc
            }
        };
        if let Some(init) = &array_new.initializer {
            return self.compile_array_init(init, &full_desc);
        }
        if array_new.dim_exprs.is_empty() {
            return Err(
                "array creation without dimensions or initializer is not supported".to_owned(),
            );
        }
        if array_new.dim_exprs.len() > 1 {
            for dim in &array_new.dim_exprs {
                let desc = self.compile_expr(&dim.expr, Some("I"))?;
                if desc != "I" {
                    self.adapt_top(&desc, "I")?;
                }
            }
            let all = array_new.dim_exprs.len() as u8;
            self.current_code().multianewarray(&full_desc, all);
            return Ok(full_desc);
        }
        let count_desc = self.compile_expr(&array_new.dim_exprs[0].expr, Some("I"))?;
        if count_desc != "I" {
            self.adapt_top(&count_desc, "I")?;
        }
        self.emit_new_array_prefix(&full_desc)?;
        // `emit_new_array_prefix` expects the count still on the stack; it is.
        Ok(full_desc)
    }

    fn emit_new_array_prefix(&mut self, array_desc: &str) -> Result<(), String> {
        let component = array_desc
            .strip_prefix('[')
            .ok_or_else(|| "not an array type".to_owned())?;
        if let Some(atype) = primitive_array_type(component) {
            self.current_code().newarray(atype);
        } else if component.starts_with('[') {
            self.current_code().class_ref(ANEWARRAY, component);
        } else {
            let internal = desc_internal(component);
            self.current_code().class_ref(ANEWARRAY, &internal);
        }
        Ok(())
    }

    fn compile_array_init(
        &mut self,
        init: &java_lang::ast::ArrayInitExpr,
        target: &str,
    ) -> Result<String, String> {
        let component = target
            .strip_prefix('[')
            .ok_or_else(|| "an array initializer needs an array type".to_owned())?
            .to_owned();
        let len = init.elements.len() as i32;
        self.current_code().ldc(Const::Int(len));
        self.emit_new_array_prefix(target)?;
        for (index, element) in init.elements.iter().enumerate() {
            self.current_code().op(DUP);
            self.current_code().ldc(Const::Int(index as i32));
            let desc = self.compile_expr(element, Some(&component))?;
            self.convert_expr_top(element, &desc, &component)?;
            self.current_code().op(array_store_opcode(&component));
        }
        Ok(target.to_owned())
    }

    fn compile_call(&mut self, call: &MethodCallExpr) -> Result<String, String> {
        if let Some(receiver) = &call.receiver
            && receiver_has_anonymous_class(receiver)
        {
            return Err("anonymous classes are not supported in lambda bodies".to_owned());
        }
        let info = self.oracle_call(call.method.span()).ok_or_else(|| {
            format!(
                "cannot resolve the method call '{}' in a lambda body",
                self.snippet(call.span())
            )
        })?;
        let owner_id = self.resolve_owner(&info.owner_key)?;
        let (declaring_id, method) =
            self.resolve_method(owner_id, &info.name, &info.erased_params)?;
        let is_static = method.is_static() || info.is_static;
        let semantic = self
            .oracle_type_of(call.span())
            .and_then(|n| self.desc_from_name(&n))
            .unwrap_or_else(|| method.return_type.clone());
        let mut receiver_slot: Option<(u16, String)> = None;
        let mut preferred_desc: Option<String> = None;
        if !is_static {
            let receiver_desc = match &call.receiver {
                Some(receiver) => {
                    if matches!(**receiver, Expr::Super(_)) {
                        return Err(
                            "calls to super methods are not supported inside lambda bodies"
                                .to_owned(),
                        );
                    }
                    self.compile_expr(receiver, None)?
                }
                None => self.load_this_value()?,
            };
            if !is_ref_desc(&receiver_desc) {
                return Err("cannot call an instance method on a primitive value".to_owned());
            }
            let slot = self.alloc_temp(&receiver_desc);
            self.emit_store_local(slot, &receiver_desc);
            preferred_desc = Some(receiver_desc.clone());
            receiver_slot = Some((slot, receiver_desc));
        } else if let Some(receiver) = &call.receiver {
            if !matches!(**receiver, Expr::Super(_)) {
                let type_desc = self.resolve_type_path(receiver).ok();
                if let Some(desc) = type_desc {
                    preferred_desc = Some(desc);
                } else {
                    let desc = self.compile_expr(receiver, None)?;
                    if desc != "V" {
                        emit_pop(self.current_code(), &desc);
                    }
                    if is_ref_desc(&desc) {
                        preferred_desc = Some(desc);
                    }
                }
            }
        } else if self.frame_hierarchy_contains(declaring_id) {
            preferred_desc = Some(self.frame_desc.clone());
        }
        let link = self.link_member(declaring_id, method.mods, preferred_desc.as_deref())?;
        if let Some((slot, desc)) = receiver_slot.clone()
            && !link.reflection
            && desc != link.owner_desc
        {
            let new_slot = self.alloc_temp(&link.owner_desc);
            self.emit_load_local(slot, &desc);
            self.emit_cast(&desc, &link.owner_desc)?;
            self.emit_store_local(new_slot, &link.owner_desc);
            receiver_slot = Some((new_slot, link.owner_desc.clone()));
        }
        let param_descs = method.params.clone();
        let is_varargs = info.is_varargs || (method.mods & 0x0080 != 0);
        let arg_slots = self.compile_invocation_arguments(&call.args, &param_descs, is_varargs)?;
        if link.reflection {
            let scope_name = self.current_scope().class_name.clone();
            self.current_scope_mut().helpers.call = true;
            self.current_scope_mut().helpers.class = true;
            if let Some((slot, desc)) = &receiver_slot {
                self.emit_load_local(*slot, desc);
            } else {
                self.current_code().op(ACONST_NULL);
            }
            self.push_string(&link.owner_binary);
            self.push_string(&method.name);
            self.emit_class_array(&param_descs)?;
            self.emit_boxed_args_array(&arg_slots, &param_descs)?;
            self.current_code()
                .op(if is_static { ICONST_1 } else { ICONST_0 });
            self.current_code().member(
                INVOKESTATIC,
                &scope_name,
                "$call",
                "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;[Ljava/lang/Class;[Ljava/lang/Object;Z)Ljava/lang/Object;",
                false,
            );
            if method.return_type == "V" {
                self.current_code().op(POP);
                return Ok("V".to_owned());
            }
            self.adapt_top_cast("Ljava/lang/Object;", &method.return_type)?;
            if semantic != method.return_type {
                self.adapt_top(&method.return_type, &semantic)?;
            }
            return Ok(semantic);
        }
        if let Some((slot, desc)) = &receiver_slot {
            self.emit_load_local(*slot, desc);
        }
        for (slot, desc) in &arg_slots {
            self.emit_load_local(*slot, desc);
        }
        if is_static {
            self.current_code().member(
                INVOKESTATIC,
                &link.owner_internal,
                &method.name,
                &method.signature,
                link.is_interface,
            );
        } else if link.is_interface {
            let count: u8 = (1 + param_descs.iter().map(|d| desc_slot_size(d)).sum::<u16>()) as u8;
            self.current_code().invokeinterface(
                &link.owner_internal,
                &method.name,
                &method.signature,
                count,
            );
        } else {
            self.current_code().member(
                INVOKEVIRTUAL,
                &link.owner_internal,
                &method.name,
                &method.signature,
                false,
            );
        }
        if method.return_type == "V" {
            return Ok("V".to_owned());
        }
        if semantic != method.return_type {
            self.adapt_top(&method.return_type, &semantic)?;
        }
        Ok(semantic)
    }

    fn compile_invocation_arguments(
        &mut self,
        args: &[Expr],
        params: &[String],
        is_varargs: bool,
    ) -> Result<Vec<(u16, String)>, String> {
        if !is_varargs {
            if args.len() != params.len() {
                return Err(format!(
                    "arity mismatch calling a method with {} parameter(s) and {} argument(s)",
                    params.len(),
                    args.len()
                ));
            }
            let mut slots = Vec::new();
            for (arg, param) in args.iter().zip(params.iter()) {
                let desc = self.compile_expr(arg, Some(param))?;
                self.convert_arg_top(arg, &desc, param)?;
                let slot = self.alloc_temp(param);
                self.emit_store_local(slot, param);
                slots.push((slot, param.clone()));
            }
            return Ok(slots);
        }
        let Some(array_desc) = params.last().cloned() else {
            return Err("varargs method has no parameter array".to_owned());
        };
        let fixed = params.len() - 1;
        if args.len() < fixed {
            return Err("not enough arguments for a varargs call".to_owned());
        }
        let direct_array = if args.len() == params.len() {
            if let Some(last) = args.last() {
                if matches!(last, Expr::Literal(Lit::Null(_))) {
                    true
                } else {
                    let desc = self.expr_desc(last).unwrap_or_default();
                    desc == array_desc || desc.starts_with('[')
                }
            } else {
                false
            }
        } else {
            false
        };
        let mut slots = Vec::new();
        for (index, param) in params.iter().take(fixed).enumerate() {
            let arg = &args[index];
            let desc = self.compile_expr(arg, Some(param))?;
            self.convert_arg_top(arg, &desc, param)?;
            let slot = self.alloc_temp(param);
            self.emit_store_local(slot, param);
            slots.push((slot, param.clone()));
        }
        if direct_array {
            let arg = &args[fixed];
            let desc = self.compile_expr(arg, Some(&array_desc))?;
            self.convert_arg_top(arg, &desc, &array_desc)?;
            let slot = self.alloc_temp(&array_desc);
            self.emit_store_local(slot, &array_desc);
            slots.push((slot, array_desc));
            return Ok(slots);
        }
        let component = array_desc
            .strip_prefix('[')
            .ok_or_else(|| "varargs parameter is not an array".to_owned())?
            .to_owned();
        let extra = &args[fixed..];
        self.current_code().ldc(Const::Int(extra.len() as i32));
        self.emit_new_array_prefix(&array_desc)?;
        let array_slot = self.alloc_temp(&array_desc);
        self.emit_store_local(array_slot, &array_desc);
        for (index, arg) in extra.iter().enumerate() {
            self.emit_load_local(array_slot, &array_desc);
            self.current_code().ldc(Const::Int(index as i32));
            let desc = self.compile_expr(arg, Some(&component))?;
            self.convert_arg_top(arg, &desc, &component)?;
            self.current_code().op(array_store_opcode(&component));
        }
        slots.push((array_slot, array_desc));
        Ok(slots)
    }

    fn emit_class_array(&mut self, params: &[String]) -> Result<(), String> {
        self.current_code().ldc(Const::Int(params.len() as i32));
        self.current_code().class_ref(ANEWARRAY, "java/lang/Class");
        for (index, param) in params.iter().enumerate() {
            self.current_code().op(DUP);
            self.current_code().ldc(Const::Int(index as i32));
            self.emit_class_object(param)?;
            self.current_code().op(AASTORE);
        }
        Ok(())
    }

    fn emit_class_object(&mut self, desc: &str) -> Result<(), String> {
        if is_primitive_desc(desc) {
            let wrapper = wrapper_internal(desc);
            self.current_code()
                .member(GETSTATIC, wrapper, "TYPE", "Ljava/lang/Class;", false);
            return Ok(());
        }
        let scope_name = self.current_scope().class_name.clone();
        self.current_scope_mut().helpers.class = true;
        let binary = desc_binary_name(desc);
        self.push_string(&binary);
        self.current_code().member(
            INVOKESTATIC,
            &scope_name,
            "$class",
            "(Ljava/lang/String;)Ljava/lang/Class;",
            false,
        );
        Ok(())
    }

    fn emit_boxed_args_array(
        &mut self,
        args: &[(u16, String)],
        params: &[String],
    ) -> Result<(), String> {
        self.current_code().ldc(Const::Int(args.len() as i32));
        self.current_code().class_ref(ANEWARRAY, "java/lang/Object");
        for (index, ((slot, slot_desc), param)) in args.iter().zip(params.iter()).enumerate() {
            self.current_code().op(DUP);
            self.current_code().ldc(Const::Int(index as i32));
            self.emit_load_local(*slot, slot_desc);
            if is_primitive_desc(param) {
                let code = self.current_code();
                emit_box(code, param);
            }
            self.current_code().op(AASTORE);
        }
        Ok(())
    }

    fn emit_cast(&mut self, from: &str, to: &str) -> Result<(), String> {
        self.adapt_top_cast(from, to)
    }

    fn compile_assign(&mut self, assign: &java_lang::ast::AssignExpr) -> Result<String, String> {
        let target = assign_target_to_expr(&assign.target)?;
        let prepared = self.prepare_lvalue_for_assign(&assign.target, &target)?;
        let lvalue_desc = prepared.desc().to_owned();
        if assign.op.op == AssignOp::Assign {
            let rhs = self.compile_expr(&assign.value, Some(&lvalue_desc))?;
            self.convert_expr_top(&assign.value, &rhs, &lvalue_desc)?;
            self.store_lvalue(&prepared)?;
            self.load_lvalue(&prepared)?;
            return Ok(lvalue_desc);
        }
        self.load_lvalue(&prepared)?;
        let rhs = self.compile_expr(&assign.value, None)?;
        let bin_op = assign_op_to_bin(&assign.op.op)?;
        let result_desc = if bin_op == BinOp::Add
            && (lvalue_desc == "Ljava/lang/String;" || rhs == "Ljava/lang/String;")
        {
            // String +=: old string on stack, convert to StringBuilder.
            let rhs_slot = self.alloc_temp(&rhs);
            self.emit_store_local(rhs_slot, &rhs);
            self.current_code()
                .class_ref(NEW, "java/lang/StringBuilder");
            self.current_code().op(DUP);
            self.current_code().member(
                INVOKESPECIAL,
                "java/lang/StringBuilder",
                "<init>",
                "()V",
                false,
            );
            self.current_code().op(SWAP);
            self.current_code().member(
                INVOKEVIRTUAL,
                "java/lang/StringBuilder",
                "append",
                "(Ljava/lang/String;)Ljava/lang/StringBuilder;",
                false,
            );
            self.emit_load_local(rhs_slot, &rhs);
            self.emit_string_append(&rhs)?;
            self.current_code().member(
                INVOKEVIRTUAL,
                "java/lang/StringBuilder",
                "toString",
                "()Ljava/lang/String;",
                false,
            );
            "Ljava/lang/String;".to_owned()
        } else {
            self.emit_binary_from_stack(&bin_op, &lvalue_desc, &rhs, assign.span())?
        };
        self.adapt_top_cast(&result_desc, &lvalue_desc)?;
        self.store_lvalue(&prepared)?;
        self.load_lvalue(&prepared)?;
        Ok(lvalue_desc)
    }

    fn prepare_lvalue(&mut self, target: &AssignTarget) -> Result<PreparedLValue, String> {
        let expr = assign_target_to_expr(target)?;
        self.prepare_lvalue_for_assign(target, &expr)
    }

    fn prepare_lvalue_for_assign(
        &mut self,
        target: &AssignTarget,
        _expr: &Expr,
    ) -> Result<PreparedLValue, String> {
        match target {
            AssignTarget::Ident(ident) => {
                if let Some(local) = self.lookup_current_local(&ident.name) {
                    return Ok(PreparedLValue::Local {
                        slot: local.slot,
                        desc: local.desc,
                    });
                }
                if let Some(field) = self.oracle_field(ident.span()) {
                    return self.prepare_field_lvalue(&field, &ident.name, None);
                }
                if self.lookup_local_any(&ident.name).is_some()
                    || self.frame_locals.contains_key(&ident.name)
                {
                    return Err(format!(
                        "cannot assign to the captured variable '{}' inside a lambda",
                        ident.name
                    ));
                }
                Err(format!("cannot resolve the variable '{}'", ident.name))
            }
            AssignTarget::FieldAccess(access) => {
                let field = self
                    .oracle_field(access.field.span())
                    .ok_or_else(|| "cannot resolve the target field".to_owned())?;
                self.prepare_field_lvalue(&field, &access.field.name, Some(&access.target))
            }
            AssignTarget::ArrayAccess(access) => {
                let array_desc = self.compile_expr(&access.array, None)?;
                let array_slot = self.alloc_temp(&array_desc);
                self.emit_store_local(array_slot, &array_desc);
                let index_desc = self.compile_expr(&access.index, Some("I"))?;
                self.adapt_top(&index_desc, "I")?;
                let index_slot = self.alloc_temp("I");
                self.emit_store_local(index_slot, "I");
                let element = array_desc
                    .strip_prefix('[')
                    .ok_or_else(|| "indexed value is not an array".to_owned())?
                    .to_owned();
                Ok(PreparedLValue::Array {
                    array_slot,
                    array_desc,
                    index_slot,
                    desc: element,
                })
            }
        }
    }

    fn prepare_field_lvalue(
        &mut self,
        info: &super::super::oracle::FieldInfo,
        name: &str,
        target: Option<&Expr>,
    ) -> Result<PreparedLValue, String> {
        let owner_id = self.resolve_owner(&info.owner_key)?;
        let (declaring_id, field) = self.resolve_field(owner_id, name)?;
        let is_static = field.is_static() || info.is_static;
        let mut preferred_desc: Option<String> = None;
        let mut receiver: Option<(u16, String)> = None;
        if is_static {
            if let Some(target) = target {
                let type_desc = if self.oracle_is_type(target.span()) {
                    self.resolve_type_path(target).ok()
                } else {
                    self.resolve_type_path(target).ok()
                };
                if let Some(desc) = type_desc {
                    preferred_desc = Some(desc);
                } else {
                    let desc = self.compile_expr(target, None)?;
                    if desc != "V" {
                        emit_pop(self.current_code(), &desc);
                    }
                    if is_ref_desc(&desc) {
                        preferred_desc = Some(desc);
                    }
                }
            } else if self.frame_hierarchy_contains(declaring_id) {
                preferred_desc = Some(self.frame_desc.clone());
            }
        } else {
            let receiver_desc = match target {
                Some(target) => self.compile_expr(target, None)?,
                None => self.load_this_value()?,
            };
            if !is_ref_desc(&receiver_desc) {
                return Err("cannot access an instance field on a primitive value".to_owned());
            }
            let receiver_slot = self.alloc_temp(&receiver_desc);
            self.emit_store_local(receiver_slot, &receiver_desc);
            preferred_desc = Some(receiver_desc.clone());
            receiver = Some((receiver_slot, receiver_desc));
        }
        let link = self.link_member(declaring_id, field.mods, preferred_desc.as_deref())?;
        if is_static {
            return Ok(PreparedLValue::StaticField {
                owner_internal: link.owner_internal,
                owner_binary: link.owner_binary,
                name: name.to_owned(),
                desc: field.signature,
                reflection: link.reflection,
                is_interface: link.is_interface,
            });
        }
        let (mut receiver_slot, mut receiver_desc) = receiver.unwrap();
        if !link.reflection && receiver_desc != link.owner_desc {
            let new_slot = self.alloc_temp(&link.owner_desc);
            self.emit_load_local(receiver_slot, &receiver_desc);
            self.emit_cast(&receiver_desc, &link.owner_desc)?;
            self.emit_store_local(new_slot, &link.owner_desc);
            receiver_slot = new_slot;
            receiver_desc = link.owner_desc.clone();
        }
        Ok(PreparedLValue::InstanceField {
            receiver_slot,
            receiver_desc,
            owner_internal: link.owner_internal,
            owner_desc: link.owner_desc,
            owner_binary: link.owner_binary,
            name: name.to_owned(),
            desc: field.signature,
            reflection: link.reflection,
        })
    }

    fn load_lvalue(&mut self, lvalue: &PreparedLValue) -> Result<(), String> {
        match lvalue {
            PreparedLValue::Local { slot, desc } => {
                self.emit_load_local(*slot, desc);
            }
            PreparedLValue::StaticField {
                owner_internal,
                owner_binary,
                name,
                desc,
                reflection,
                is_interface,
            } => {
                if *reflection {
                    let scope_name = self.current_scope().class_name.clone();
                    self.current_scope_mut().helpers.get = true;
                    self.current_scope_mut().helpers.class = true;
                    self.current_code().op(ACONST_NULL);
                    self.push_string(owner_binary);
                    self.push_string(name);
                    self.current_code().op(ICONST_1);
                    self.current_code().member(
                        INVOKESTATIC,
                        &scope_name,
                        "$get",
                        "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;Z)Ljava/lang/Object;",
                        false,
                    );
                    self.adapt_top_cast("Ljava/lang/Object;", desc)?;
                } else {
                    self.current_code().member(
                        GETSTATIC,
                        owner_internal,
                        name,
                        desc,
                        *is_interface,
                    );
                }
            }
            PreparedLValue::InstanceField {
                receiver_slot,
                receiver_desc,
                owner_internal,
                owner_desc,
                owner_binary,
                name,
                desc,
                reflection,
            } => {
                if *reflection {
                    let scope_name = self.current_scope().class_name.clone();
                    self.current_scope_mut().helpers.get = true;
                    self.current_scope_mut().helpers.class = true;
                    self.emit_load_local(*receiver_slot, receiver_desc);
                    self.push_string(owner_binary);
                    self.push_string(name);
                    self.current_code().op(ICONST_0);
                    self.current_code().member(
                        INVOKESTATIC,
                        &scope_name,
                        "$get",
                        "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;Z)Ljava/lang/Object;",
                        false,
                    );
                    self.adapt_top_cast("Ljava/lang/Object;", desc)?;
                } else {
                    self.emit_load_local(*receiver_slot, receiver_desc);
                    if receiver_desc != owner_desc {
                        self.emit_cast(receiver_desc, owner_desc)?;
                    }
                    self.current_code()
                        .member(GETFIELD, owner_internal, name, desc, false);
                }
            }
            PreparedLValue::Array {
                array_slot,
                array_desc,
                index_slot,
                desc,
            } => {
                let _ = array_desc;
                self.emit_load_local(*array_slot, array_desc);
                self.emit_load_local(*index_slot, "I");
                self.current_code().op(array_load_opcode(desc));
            }
        }
        Ok(())
    }

    fn store_lvalue(&mut self, lvalue: &PreparedLValue) -> Result<(), String> {
        // Value is on top of stack.
        match lvalue {
            PreparedLValue::Local { slot, desc } => {
                self.emit_store_local(*slot, desc);
            }
            PreparedLValue::StaticField {
                owner_internal,
                owner_binary,
                name,
                desc,
                reflection,
                is_interface,
            } => {
                if *reflection {
                    let value_slot = self.alloc_temp(desc);
                    self.emit_store_local(value_slot, desc);
                    let scope_name = self.current_scope().class_name.clone();
                    self.current_scope_mut().helpers.set = true;
                    self.current_scope_mut().helpers.class = true;
                    self.current_code().op(ACONST_NULL);
                    self.push_string(owner_binary);
                    self.push_string(name);
                    self.current_code().op(ICONST_1);
                    self.emit_load_local(value_slot, desc);
                    if is_primitive_desc(desc) {
                        let code = self.current_code();
                        emit_box(code, desc);
                    }
                    self.current_code().member(
                        INVOKESTATIC,
                        &scope_name,
                        "$set",
                        "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;ZLjava/lang/Object;)V",
                        false,
                    );
                } else {
                    self.current_code().member(
                        PUTSTATIC,
                        owner_internal,
                        name,
                        desc,
                        *is_interface,
                    );
                }
            }
            PreparedLValue::InstanceField {
                receiver_slot,
                receiver_desc,
                owner_internal,
                owner_desc,
                owner_binary,
                name,
                desc,
                reflection,
            } => {
                if *reflection {
                    let value_slot = self.alloc_temp(desc);
                    self.emit_store_local(value_slot, desc);
                    let scope_name = self.current_scope().class_name.clone();
                    self.current_scope_mut().helpers.set = true;
                    self.current_scope_mut().helpers.class = true;
                    self.emit_load_local(*receiver_slot, receiver_desc);
                    self.push_string(owner_binary);
                    self.push_string(name);
                    self.current_code().op(ICONST_0);
                    self.emit_load_local(value_slot, desc);
                    if is_primitive_desc(desc) {
                        let code = self.current_code();
                        emit_box(code, desc);
                    }
                    self.current_code().member(
                        INVOKESTATIC,
                        &scope_name,
                        "$set",
                        "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;ZLjava/lang/Object;)V",
                        false,
                    );
                } else {
                    let value_slot = self.alloc_temp(desc);
                    self.emit_store_local(value_slot, desc);
                    self.emit_load_local(*receiver_slot, receiver_desc);
                    if receiver_desc != owner_desc {
                        self.emit_cast(receiver_desc, owner_desc)?;
                    }
                    self.emit_load_local(value_slot, desc);
                    self.current_code()
                        .member(PUTFIELD, owner_internal, name, desc, false);
                }
            }
            PreparedLValue::Array {
                array_slot,
                array_desc,
                index_slot,
                desc,
            } => {
                let value_slot = self.alloc_temp(desc);
                self.emit_store_local(value_slot, desc);
                self.emit_load_local(*array_slot, array_desc);
                self.emit_load_local(*index_slot, "I");
                self.emit_load_local(value_slot, desc);
                self.current_code().op(array_store_opcode(desc));
            }
        }
        Ok(())
    }

    fn emit_inc_dec(
        &mut self,
        promoted_desc: &str,
        prepared: &PreparedLValue,
        op: &UnaryOp,
    ) -> Result<String, String> {
        let _ = promoted_desc;
        let desc = prepared.desc().to_owned();
        let prefix = matches!(op, UnaryOp::PreInc | UnaryOp::PreDec);
        let inc = matches!(op, UnaryOp::PreInc | UnaryOp::PostInc);
        self.load_lvalue(prepared)?;
        let old_slot = self.alloc_temp(&desc);
        self.emit_store_local(old_slot, &desc);
        let promoted = promote_desc(&desc, &desc);
        self.emit_load_local(old_slot, &desc);
        self.adapt_top(&desc, &promoted)?;
        match promoted.as_str() {
            "J" => {
                self.current_code().ldc(Const::Int(1));
                self.current_code().op(I2L);
                self.current_code().op(if inc { LADD } else { LSUB });
            }
            "F" => {
                self.current_code().op(FCONST_1);
                self.current_code().op(if inc { FADD } else { FSUB });
            }
            "D" => {
                self.current_code().op(DCONST_1);
                self.current_code().op(if inc { DADD } else { DSUB });
            }
            _ => {
                self.current_code().op(ICONST_1);
                self.current_code().op(if inc { IADD } else { ISUB });
            }
        }
        self.adapt_top_cast(&promoted, &desc)?;
        self.store_lvalue(prepared)?;
        if prefix {
            self.load_lvalue(prepared)?;
        } else {
            self.emit_load_local(old_slot, &desc);
        }
        Ok(desc)
    }

    fn compile_block(&mut self, block: &Block) -> Result<(), String> {
        self.current_scope_mut().local_scopes.push(HashMap::new());
        for stmt in &block.stmts {
            if !self.current_scope().reachable {
                break;
            }
            self.compile_stmt(stmt)?;
        }
        self.current_scope_mut().local_scopes.pop();
        Ok(())
    }

    fn compile_stmt(&mut self, stmt: &Stmt) -> Result<(), String> {
        match stmt {
            Stmt::Empty(_) => Ok(()),
            Stmt::Expr(stmt) => {
                let desc = self.compile_expr(&stmt.expr, None)?;
                if desc != "V" {
                    emit_pop(self.current_code(), &desc);
                }
                Ok(())
            }
            Stmt::LocalVarDecl(decl) => self.compile_local_decl(decl),
            Stmt::Block(block) => self.compile_block(block),
            Stmt::If(if_stmt) => self.compile_if(if_stmt),
            Stmt::Return(ret) => self.compile_return(ret),
            Stmt::Throw(throw) => {
                let desc = self.compile_expr(&throw.expr, Some("Ljava/lang/Throwable;"))?;
                if !is_ref_desc(&desc) {
                    return Err("cannot throw a primitive value".to_owned());
                }
                self.current_code().op(ATHROW);
                self.current_scope_mut().reachable = false;
                Ok(())
            }
            Stmt::While(while_stmt) => self.compile_while(while_stmt),
            Stmt::DoWhile(do_while) => self.compile_do_while(do_while),
            Stmt::For(for_stmt) => self.compile_for(for_stmt),
            Stmt::EnhancedFor(enhanced) => self.compile_enhanced_for(enhanced),
            Stmt::Break(jump) => {
                let label = jump.label.as_ref().map(|ident| ident.name.clone());
                let (index, target) = self.find_break(label.as_deref())?;
                self.emit_finally_copies(Some(index))?;
                if self.current_scope().reachable {
                    self.mark_break_used(index);
                    self.current_code().branch(GOTO, target);
                }
                self.current_scope_mut().reachable = false;
                Ok(())
            }
            Stmt::Continue(jump) => {
                let label = jump.label.as_ref().map(|ident| ident.name.clone());
                let (loop_index, break_index, target) = self.find_loop(label.as_deref())?;
                self.emit_finally_copies(Some(break_index))?;
                if self.current_scope().reachable {
                    self.scopes.last_mut().unwrap().loops[loop_index].continue_used = true;
                    self.current_code().branch(GOTO, target);
                }
                self.current_scope_mut().reachable = false;
                Ok(())
            }
            Stmt::Labeled(labeled) => {
                let label = labeled.label.name.clone();
                self.compile_labeled_stmt(&label, &labeled.stmt)
            }
            Stmt::Assert(_) => {
                Err("assert statements are not supported in lambda bodies".to_owned())
            }
            Stmt::Synchronized(_) => {
                Err("synchronized statements are not supported in lambda bodies".to_owned())
            }
            Stmt::Try(try_stmt) => self.compile_try_stmt(try_stmt),
            Stmt::Switch(switch_stmt) => self.compile_switch_stmt(switch_stmt),
            Stmt::Yield(yield_stmt) => self.compile_yield_stmt(yield_stmt),
            Stmt::ClassDecl(_) => {
                Err("local classes are not supported in lambda bodies".to_owned())
            }
        }
    }

    fn close_active_regions_from(&mut self, try_id: u64) -> Vec<u64> {
        let scope = self.scopes.last_mut().unwrap();
        if !scope
            .active_regions
            .iter()
            .any(|region| region.try_id >= try_id && region.start.is_some())
        {
            return Vec::new();
        }
        let end = scope.code.new_label();
        scope.code.mark(end);
        let mut closed = Vec::new();
        let mut entries = Vec::new();
        for region in &mut scope.active_regions {
            if region.try_id >= try_id
                && let Some(start) = region.start.take()
            {
                closed.push(region.id);
                for target in &region.targets {
                    entries.push(PendingExceptionEntry {
                        try_id: region.try_id,
                        order: target.order,
                        entry: ExceptionEntry {
                            start,
                            end,
                            handler: target.handler,
                            catch_type: target.catch_type.clone(),
                        },
                    });
                }
            }
        }
        scope.exceptions.extend(entries);
        closed
    }

    fn reopen_region_ids(&mut self, ids: &[u64]) {
        if ids.is_empty() {
            return;
        }
        let scope = self.scopes.last_mut().unwrap();
        if !scope
            .active_regions
            .iter()
            .any(|region| ids.contains(&region.id) && region.start.is_none())
        {
            return;
        }
        let start = scope.code.new_label();
        scope.code.mark(start);
        for region in &mut scope.active_regions {
            if ids.contains(&region.id) && region.start.is_none() {
                region.start = Some(start);
            }
        }
    }

    fn open_active_region(&mut self, try_id: u64, targets: Vec<ActiveRegionTarget>) -> u64 {
        let scope = self.scopes.last_mut().unwrap();
        let id = scope.next_region_id;
        scope.next_region_id += 1;
        let start = scope.code.new_label();
        scope.code.mark(start);
        scope.active_regions.push(ActiveRegion {
            id,
            try_id,
            targets,
            start: Some(start),
        });
        id
    }

    fn close_regions_permanently(&mut self, ids: &[u64]) {
        if ids.is_empty() {
            return;
        }
        let scope = self.scopes.last_mut().unwrap();
        if !scope
            .active_regions
            .iter()
            .any(|region| ids.contains(&region.id) && region.start.is_some())
        {
            while scope
                .active_regions
                .iter()
                .any(|region| ids.contains(&region.id))
            {
                if let Some(pos) = scope
                    .active_regions
                    .iter()
                    .position(|region| ids.contains(&region.id))
                {
                    scope.active_regions.remove(pos);
                }
            }
            return;
        }
        let end = scope.code.new_label();
        scope.code.mark(end);
        let mut entries = Vec::new();
        let mut index = 0usize;
        while index < scope.active_regions.len() {
            if ids.contains(&scope.active_regions[index].id) {
                let region = scope.active_regions.remove(index);
                if let Some(start) = region.start {
                    for target in &region.targets {
                        entries.push(PendingExceptionEntry {
                            try_id: region.try_id,
                            order: target.order,
                            entry: ExceptionEntry {
                                start,
                                end,
                                handler: target.handler,
                                catch_type: target.catch_type.clone(),
                            },
                        });
                    }
                }
            } else {
                index += 1;
            }
        }
        scope.exceptions.extend(entries);
    }

    fn emit_finally_copies(&mut self, target_break_index: Option<usize>) -> Result<(), String> {
        let pending = self.current_scope().finally_stack.clone();
        let mut run: Vec<(usize, FinallyContext)> = pending
            .iter()
            .enumerate()
            .filter(|(_, context)| match target_break_index {
                Some(index) => context.entered_depth > index,
                None => true,
            })
            .map(|(index, context)| (index, context.clone()))
            .collect();
        if run.is_empty() {
            return Ok(());
        }
        run.reverse();
        let saved_paused = self.current_scope().paused_region_from;
        let mut closed_ids: Vec<u64> = Vec::new();
        for (outer_len, context) in run {
            self.current_scope_mut().finally_stack = pending[..outer_len].to_vec();
            self.current_scope_mut().paused_region_from = saved_paused.min(context.try_id);
            let mut ids = self.close_active_regions_from(context.try_id);
            closed_ids.append(&mut ids);
            self.current_scope_mut().reachable = true;
            self.compile_block(&context.body)?;
            if !self.current_scope().reachable {
                break;
            }
        }
        self.current_scope_mut().finally_stack = pending;
        self.current_scope_mut().paused_region_from = saved_paused;
        self.reopen_region_ids(&closed_ids);
        Ok(())
    }

    fn span_text(&self, span: java_lang::Span) -> String {
        self.rel(span)
            .and_then(|(start, end)| self.source_text.get(start..end))
            .unwrap_or("")
            .to_owned()
    }

    fn common_type_desc(&mut self, descs: &[String]) -> Result<String, String> {
        if descs.is_empty() {
            return Ok("Ljava/lang/Throwable;".to_owned());
        }
        if descs.iter().all(|desc| desc == &descs[0]) {
            return Ok(descs[0].clone());
        }
        let Some(first_id) = self.type_from_desc(&descs[0]) else {
            return Ok("Ljava/lang/Throwable;".to_owned());
        };
        let mut candidates = self.session.type_hierarchy(first_id);
        for id in candidates.drain(..) {
            let Some(signature) = self.session.class_signature(id) else {
                continue;
            };
            let mut all = true;
            for desc in descs.iter().skip(1) {
                if !self
                    .session
                    .is_assignable_signature(desc, &signature)
                    .unwrap_or(false)
                {
                    all = false;
                    break;
                }
            }
            if all {
                return Ok(signature);
            }
        }
        Ok("Ljava/lang/Throwable;".to_owned())
    }

    fn compile_try_stmt(&mut self, stmt: &TryStmt) -> Result<(), String> {
        let (block, catches, finally_block) = match stmt {
            TryStmt::Basic {
                block,
                catches,
                finally_block,
                ..
            } => (block, catches.clone(), finally_block.clone()),
            TryStmt::TryWithResources { .. } => {
                return Err(
                    "try-with-resources statements are not supported in lambda bodies".to_owned(),
                );
            }
        };
        let try_id = {
            let scope = self.scopes.last_mut().unwrap();
            let id = scope.next_try_id;
            scope.next_try_id += 1;
            id
        };
        let mut order_counter = 0u32;
        let mut catch_plans: Vec<CatchPlan> = Vec::new();
        let mut catch_region_ids: Vec<u64> = Vec::new();
        for clause in &catches {
            let handler = self.current_code().new_label();
            let mut types = Vec::new();
            let mut type_descs = Vec::new();
            for ty in &clause.param.ty.types {
                let desc = self.desc_from_type(ty)?;
                if !is_ref_desc(&desc) {
                    return Err("catch type must be a reference type".to_owned());
                }
                let internal = class_cp_name(&desc);
                types.push((internal, order_counter));
                order_counter += 1;
                type_descs.push(desc);
            }
            let name = clause.param.name.as_ref().map(|ident| ident.name.clone());
            let catch_desc = if let Some(ident) = &clause.param.name
                && let Some(local_name) = self.oracle_local(ident.span())
                && let Some(desc) = self.desc_from_name(&local_name)
            {
                desc
            } else {
                self.common_type_desc(&type_descs)?
            };
            let targets = types
                .into_iter()
                .map(|(internal, order)| ActiveRegionTarget {
                    handler,
                    catch_type: Some(internal),
                    order,
                })
                .collect();
            let region_id = self.open_active_region(try_id, targets);
            catch_region_ids.push(region_id);
            catch_plans.push(CatchPlan {
                handler,
                clause: clause.clone(),
                name,
                desc: catch_desc,
            });
        }
        let finally_handler = finally_block
            .as_ref()
            .map(|_| self.current_code().new_label());
        let finally_region = finally_handler.map(|handler| {
            self.open_active_region(
                try_id,
                vec![ActiveRegionTarget {
                    handler,
                    catch_type: None,
                    order: order_counter,
                }],
            )
        });
        let finally_body = finally_block.as_ref().map(|(_, block)| block.clone());
        if let Some(body) = &finally_body {
            let entered_depth = self.current_scope().breakables.len();
            self.current_scope_mut().finally_stack.push(FinallyContext {
                try_id,
                body: body.clone(),
                entered_depth,
            });
        }
        self.current_scope_mut().reachable = true;
        self.compile_block(block)?;
        let try_reachable = self.current_scope().reachable;
        self.close_regions_permanently(&catch_region_ids);
        let after_catches = self.current_code().new_label();
        if try_reachable {
            self.current_code().branch(GOTO, after_catches);
        }
        let mut any_catch_path = false;
        for plan in &catch_plans {
            self.current_code().mark(plan.handler);
            self.current_scope_mut().reachable = true;
            let slot = self.alloc_temp(&plan.desc);
            if is_ref_desc(&plan.desc)
                && plan.desc != "Ljava/lang/Object;"
                && plan.desc != "Ljava/lang/Throwable;"
            {
                self.current_code()
                    .class_ref(CHECKCAST, &class_cp_name(&plan.desc));
            }
            self.emit_store_local(slot, &plan.desc);
            self.current_scope_mut().local_scopes.push(HashMap::new());
            if let Some(name) = &plan.name {
                self.current_scope_mut()
                    .local_scopes
                    .last_mut()
                    .unwrap()
                    .insert(
                        name.clone(),
                        LocalVar {
                            slot,
                            desc: plan.desc.clone(),
                        },
                    );
            }
            self.compile_block(&plan.clause.block)?;
            if self.current_scope().reachable {
                self.current_code().branch(GOTO, after_catches);
                any_catch_path = true;
            }
            self.current_scope_mut().local_scopes.pop();
        }
        self.current_code().mark(after_catches);
        let normal_path = try_reachable || any_catch_path;
        if let Some(region_id) = finally_region {
            self.close_regions_permanently(&[region_id]);
        }
        if let Some(body) = finally_body {
            self.current_scope_mut().finally_stack.pop();
            let handler = finally_handler.unwrap();
            let end = self.current_code().new_label();
            let mut normal_finally_reachable = false;
            if normal_path {
                self.current_scope_mut().reachable = true;
                self.compile_block(&body)?;
                normal_finally_reachable = self.current_scope().reachable;
                if normal_finally_reachable {
                    self.current_code().branch(GOTO, end);
                }
            }
            self.current_code().mark(handler);
            self.current_scope_mut().reachable = true;
            let exception_slot = self.alloc_temp("Ljava/lang/Throwable;");
            self.emit_store_local(exception_slot, "Ljava/lang/Throwable;");
            self.compile_block(&body)?;
            if self.current_scope().reachable {
                self.emit_load_local(exception_slot, "Ljava/lang/Throwable;");
                self.current_code().op(ATHROW);
            }
            self.current_code().mark(end);
            self.current_scope_mut().reachable = normal_path && normal_finally_reachable;
        } else {
            self.current_scope_mut().reachable = normal_path;
        }
        Ok(())
    }

    fn switch_kind(&mut self, selector_desc: &str) -> Result<SwitchKind, String> {
        if matches!(selector_desc, "B" | "C" | "S" | "I")
            || matches!(
                selector_desc,
                "Ljava/lang/Byte;"
                    | "Ljava/lang/Short;"
                    | "Ljava/lang/Character;"
                    | "Ljava/lang/Integer;"
            )
        {
            return Ok(SwitchKind::Int);
        }
        if selector_desc == "Ljava/lang/String;" {
            return Ok(SwitchKind::String);
        }
        if let Some(id) = self.type_from_desc(selector_desc) {
            let is_enum = self.session.type_hierarchy(id).into_iter().any(|class_id| {
                self.session
                    .class_signature(class_id)
                    .is_some_and(|signature| signature == "Ljava/lang/Enum;")
            });
            if is_enum {
                return Ok(SwitchKind::Enum);
            }
        }
        Err(format!(
            "switch on '{}' is not supported in lambda bodies (only int, String and enum switches are supported)",
            selector_desc
        ))
    }

    fn emit_selector_npe(&mut self) {
        self.current_code()
            .class_ref(NEW, "java/lang/NullPointerException");
        self.current_code().op(DUP);
        self.current_code().member(
            INVOKESPECIAL,
            "java/lang/NullPointerException",
            "<init>",
            "()V",
            false,
        );
        self.current_code().op(ATHROW);
    }

    fn compile_switch_case_compare(
        &mut self,
        selector_slot: u16,
        selector_desc: &str,
        kind: SwitchKind,
        case: &SwitchCase,
        target_label: u32,
    ) -> Result<(), String> {
        match case {
            SwitchCase::Default { .. } => Ok(()),
            SwitchCase::CaseNull { .. } | SwitchCase::CaseNullDefault { .. } => {
                if kind == SwitchKind::Int {
                    return Err(
                        "case null is not supported for an int switch in lambda bodies".to_owned(),
                    );
                }
                let _ = target_label;
                Ok(())
            }
            SwitchCase::CasePattern { .. } => {
                Err("pattern switch cases are not supported in lambda bodies".to_owned())
            }
            SwitchCase::CaseValues { values, .. } => {
                for value in values {
                    match kind {
                        SwitchKind::Int => {
                            self.emit_load_local(selector_slot, "I");
                            let value_desc = self.compile_expr(value, Some("I"))?;
                            self.adapt_top(&value_desc, "I")?;
                            self.current_code().branch(IF_ICMPEQ, target_label);
                        }
                        SwitchKind::String => {
                            self.emit_load_local(selector_slot, selector_desc);
                            let value_desc =
                                self.compile_expr(value, Some("Ljava/lang/String;"))?;
                            self.adapt_top(&value_desc, "Ljava/lang/String;")?;
                            self.current_code().member(
                                INVOKEVIRTUAL,
                                "java/lang/String",
                                "equals",
                                "(Ljava/lang/Object;)Z",
                                false,
                            );
                            self.current_code().branch(IFNE, target_label);
                        }
                        SwitchKind::Enum => {
                            self.emit_load_local(selector_slot, selector_desc);
                            let value_desc = self.compile_expr(value, Some(selector_desc))?;
                            self.adapt_top(&value_desc, selector_desc)?;
                            self.current_code().branch(IF_ACMPEQ, target_label);
                        }
                    }
                }
                Ok(())
            }
        }
    }

    fn compile_switch_stmt(&mut self, switch_stmt: &SwitchStmt) -> Result<(), String> {
        let label = self.pending_statement_label.take();
        if switch_stmt.cases.iter().any(|group| {
            group
                .labels
                .iter()
                .any(|case| matches!(case, SwitchCase::CasePattern { .. }))
        }) {
            return Err("pattern switch cases are not supported in lambda bodies".to_owned());
        }
        let selector_static = self.expr_desc(&switch_stmt.selector)?;
        let kind = self.switch_kind(&selector_static)?;
        let selector_desc = match kind {
            SwitchKind::Int => "I".to_owned(),
            SwitchKind::String => "Ljava/lang/String;".to_owned(),
            SwitchKind::Enum => selector_static.clone(),
        };
        let desc = self.compile_expr(&switch_stmt.selector, Some(&selector_static))?;
        self.adapt_top(&desc, &selector_desc)?;
        let selector_slot = self.alloc_temp(&selector_desc);
        self.emit_store_local(selector_slot, &selector_desc);
        let end_label = self.current_code().new_label();
        let group_labels: Vec<u32> = switch_stmt
            .cases
            .iter()
            .map(|_| self.current_code().new_label())
            .collect();
        let mut default_target = None;
        let mut null_target = None;
        for (index, group) in switch_stmt.cases.iter().enumerate() {
            for case in &group.labels {
                match case {
                    SwitchCase::Default { .. } => default_target = Some(group_labels[index]),
                    SwitchCase::CaseNull { .. } => null_target = Some(group_labels[index]),
                    SwitchCase::CaseNullDefault { .. } => {
                        null_target = Some(group_labels[index]);
                        default_target = Some(group_labels[index]);
                    }
                    _ => {}
                }
            }
        }
        let npe_label = if kind != SwitchKind::Int && null_target.is_none() {
            Some(self.current_code().new_label())
        } else {
            None
        };
        if kind != SwitchKind::Int {
            self.emit_load_local(selector_slot, &selector_desc);
            if let Some(null_target) = null_target {
                self.current_code().branch(IFNULL, null_target);
            } else if let Some(npe) = npe_label {
                self.current_code().branch(IFNULL, npe);
            }
        }
        for (index, group) in switch_stmt.cases.iter().enumerate() {
            for case in &group.labels {
                self.compile_switch_case_compare(
                    selector_slot,
                    &selector_desc,
                    kind,
                    case,
                    group_labels[index],
                )?;
            }
        }
        if let Some(target) = default_target {
            self.current_code().branch(GOTO, target);
        } else {
            self.current_code().branch(GOTO, end_label);
        }
        if let Some(npe) = npe_label {
            self.current_code().mark(npe);
            self.emit_selector_npe();
        }
        let break_index = self.push_breakable(label, end_label);
        self.current_scope_mut().local_scopes.push(HashMap::new());
        let mut any_goto_end = false;
        let mut last_fallthrough = false;
        for (index, group) in switch_stmt.cases.iter().enumerate() {
            self.current_code().mark(group_labels[index]);
            self.current_scope_mut().reachable = true;
            let arrow = self.span_text(group.colon_span) == "->";
            for stmt in &group.stmts {
                if !self.current_scope().reachable {
                    break;
                }
                self.compile_stmt(stmt)?;
            }
            let reachable = self.current_scope().reachable;
            if arrow && reachable {
                self.current_code().branch(GOTO, end_label);
                any_goto_end = true;
            }
            if index + 1 == switch_stmt.cases.len() {
                last_fallthrough = reachable && !arrow;
            }
        }
        let break_used = self.current_scope().breakables[break_index].break_used;
        self.current_scope_mut().local_scopes.pop();
        self.pop_breakable();
        self.current_code().mark(end_label);
        let has_default = default_target.is_some();
        self.current_scope_mut().reachable =
            !has_default || break_used || any_goto_end || last_fallthrough;
        Ok(())
    }

    fn compile_switch_expr(
        &mut self,
        switch_expr: &SwitchExpr,
        expected: Option<&str>,
    ) -> Result<String, String> {
        if switch_expr
            .cases
            .iter()
            .any(|arm| matches!(switch_arm_case(arm), SwitchCase::CasePattern { .. }))
        {
            return Err("pattern switch cases are not supported in lambda bodies".to_owned());
        }
        let result_desc = if let Some(expected) = expected {
            expected.to_owned()
        } else {
            let result_name = self
                .oracle_type_of(switch_expr.span())
                .ok_or_else(|| "cannot determine the type of a switch expression".to_owned())?;
            self.desc_from_name(&result_name)
                .ok_or_else(|| "cannot determine the type of a switch expression".to_owned())?
        };
        let selector_static = self.expr_desc(&switch_expr.selector)?;
        let kind = self.switch_kind(&selector_static)?;
        let selector_desc = match kind {
            SwitchKind::Int => "I".to_owned(),
            SwitchKind::String => "Ljava/lang/String;".to_owned(),
            SwitchKind::Enum => selector_static.clone(),
        };
        let desc = self.compile_expr(&switch_expr.selector, Some(&selector_static))?;
        self.adapt_top(&desc, &selector_desc)?;
        let selector_slot = self.alloc_temp(&selector_desc);
        self.emit_store_local(selector_slot, &selector_desc);
        let end_label = self.current_code().new_label();
        let arm_labels: Vec<u32> = switch_expr
            .cases
            .iter()
            .map(|_| self.current_code().new_label())
            .collect();
        let mut default_target = None;
        let mut null_target = None;
        for (index, arm) in switch_expr.cases.iter().enumerate() {
            let case = switch_arm_case(arm);
            match case {
                SwitchCase::Default { .. } => default_target = Some(arm_labels[index]),
                SwitchCase::CaseNull { .. } => null_target = Some(arm_labels[index]),
                SwitchCase::CaseNullDefault { .. } => {
                    null_target = Some(arm_labels[index]);
                    default_target = Some(arm_labels[index]);
                }
                _ => {}
            }
        }
        let npe_label = if kind != SwitchKind::Int && null_target.is_none() {
            Some(self.current_code().new_label())
        } else {
            None
        };
        if kind != SwitchKind::Int {
            self.emit_load_local(selector_slot, &selector_desc);
            if let Some(null_target) = null_target {
                self.current_code().branch(IFNULL, null_target);
            } else if let Some(npe) = npe_label {
                self.current_code().branch(IFNULL, npe);
            }
        }
        for (index, arm) in switch_expr.cases.iter().enumerate() {
            let case = switch_arm_case(arm);
            self.compile_switch_case_compare(
                selector_slot,
                &selector_desc,
                kind,
                case,
                arm_labels[index],
            )?;
        }
        let error_label = if default_target.is_none() {
            Some(self.current_code().new_label())
        } else {
            None
        };
        if let Some(target) = default_target {
            self.current_code().branch(GOTO, target);
        } else {
            self.current_code().branch(GOTO, error_label.unwrap());
        }
        if let Some(npe) = npe_label {
            self.current_code().mark(npe);
            self.emit_selector_npe();
        }
        self.current_scope_mut().yield_targets.push(YieldContext {
            label: end_label,
            desc: result_desc.clone(),
            used: false,
        });
        for (index, arm) in switch_expr.cases.iter().enumerate() {
            self.current_code().mark(arm_labels[index]);
            self.current_scope_mut().reachable = true;
            match arm {
                SwitchArm::Expr(_case, _arrow, expr) => {
                    let value_desc = self.compile_expr(expr, Some(&result_desc))?;
                    self.convert_expr_top(expr, &value_desc, &result_desc)?;
                    self.current_code().branch(GOTO, end_label);
                    if let Some(context) = self.scopes.last_mut().unwrap().yield_targets.last_mut()
                    {
                        context.used = true;
                    }
                    self.current_scope_mut().reachable = false;
                }
                SwitchArm::Throw(_case, _arrow, expr) => {
                    let throw_desc = self.compile_expr(expr, Some("Ljava/lang/Throwable;"))?;
                    if !is_ref_desc(&throw_desc) {
                        return Err("cannot throw a primitive value".to_owned());
                    }
                    self.current_code().op(ATHROW);
                    self.current_scope_mut().reachable = false;
                }
                SwitchArm::Block(_case, _arrow, block) => {
                    self.current_scope_mut().local_scopes.push(HashMap::new());
                    self.compile_block(block)?;
                    self.current_scope_mut().local_scopes.pop();
                    if self.current_scope().reachable {
                        return Err(
                            "switch expression arm may complete without yielding a value"
                                .to_owned(),
                        );
                    }
                }
                SwitchArm::Colon(_case, stmts) => {
                    for stmt in stmts {
                        if !self.current_scope().reachable {
                            break;
                        }
                        self.compile_stmt(stmt)?;
                    }
                    if index + 1 == switch_expr.cases.len() && self.current_scope().reachable {
                        return Err(
                            "switch expression arm may complete without yielding a value"
                                .to_owned(),
                        );
                    }
                }
            }
        }
        let used = self
            .current_scope()
            .yield_targets
            .last()
            .is_some_and(|context| context.used);
        self.current_scope_mut().yield_targets.pop();
        if let Some(error) = error_label {
            self.current_code().mark(error);
            self.current_code()
                .class_ref(NEW, "java/lang/IncompatibleClassChangeError");
            self.current_code().op(DUP);
            self.current_code().member(
                INVOKESPECIAL,
                "java/lang/IncompatibleClassChangeError",
                "<init>",
                "()V",
                false,
            );
            self.current_code().op(ATHROW);
        }
        self.current_code().mark(end_label);
        if !used {
            return Err("switch expression may complete without yielding a value".to_owned());
        }
        self.current_scope_mut().reachable = true;
        Ok(result_desc)
    }

    fn compile_yield_stmt(&mut self, yield_stmt: &YieldStmt) -> Result<(), String> {
        let Some(context) = self.current_scope().yield_targets.last().cloned() else {
            return Err("yield outside of a switch expression".to_owned());
        };
        let desc = self.compile_expr(&yield_stmt.value, Some(&context.desc))?;
        self.convert_expr_top(&yield_stmt.value, &desc, &context.desc)?;
        self.current_code().branch(GOTO, context.label);
        if let Some(entry) = self.scopes.last_mut().unwrap().yield_targets.last_mut() {
            entry.used = true;
        }
        self.current_scope_mut().reachable = false;
        Ok(())
    }

    fn compile_labeled_stmt(&mut self, label: &str, stmt: &Stmt) -> Result<(), String> {
        match stmt {
            Stmt::While(_)
            | Stmt::DoWhile(_)
            | Stmt::For(_)
            | Stmt::EnhancedFor(_)
            | Stmt::Switch(_) => {
                self.pending_statement_label = Some(label.to_owned());
                self.compile_stmt(stmt)
            }
            Stmt::Labeled(inner) => {
                let end = self.current_code().new_label();
                let index = self.push_breakable(Some(label.to_owned()), end);
                self.pending_statement_label = Some(inner.label.name.clone());
                self.compile_stmt(&inner.stmt)?;
                let body_reachable = self.current_scope().reachable;
                self.current_code().mark(end);
                let break_used = self.current_scope().breakables[index].break_used;
                self.pop_breakable();
                self.current_scope_mut().reachable = body_reachable || break_used;
                Ok(())
            }
            Stmt::Block(block) => {
                let end = self.current_code().new_label();
                let index = self.push_breakable(Some(label.to_owned()), end);
                self.compile_block(block)?;
                let body_reachable = self.current_scope().reachable;
                self.current_code().mark(end);
                let break_used = self.current_scope().breakables[index].break_used;
                self.pop_breakable();
                self.current_scope_mut().reachable = body_reachable || break_used;
                Ok(())
            }
            _ => {
                let end = self.current_code().new_label();
                let index = self.push_breakable(Some(label.to_owned()), end);
                self.compile_stmt(stmt)?;
                let body_reachable = self.current_scope().reachable;
                self.current_code().mark(end);
                let break_used = self.current_scope().breakables[index].break_used;
                self.pop_breakable();
                self.current_scope_mut().reachable = body_reachable || break_used;
                Ok(())
            }
        }
    }

    fn compile_local_decl(
        &mut self,
        decl: &java_lang::ast::LocalVarDeclStmt,
    ) -> Result<(), String> {
        for declarator in &decl.declarators {
            let (name, desc) = self.local_decl_type(decl, declarator)?;
            let slot = self.alloc_temp(&desc);
            if let Some(initializer) = &declarator.initializer {
                let init_desc = self.compile_expr(initializer, Some(&desc))?;
                self.convert_expr_top(initializer, &init_desc, &desc)?;
                self.emit_store_local(slot, &desc);
            }
            if let Some(name) = name {
                self.current_scope_mut()
                    .local_scopes
                    .last_mut()
                    .unwrap()
                    .insert(name, LocalVar { slot, desc });
            }
        }
        Ok(())
    }

    fn local_decl_type(
        &mut self,
        decl: &java_lang::ast::LocalVarDeclStmt,
        declarator: &VariableDeclarator,
    ) -> Result<(Option<String>, String), String> {
        let mut desc = match &decl.ty {
            java_lang::ast::LocalVarType::Type(ty) => self.desc_from_type(ty)?,
            java_lang::ast::LocalVarType::Var(_) => {
                let name_span = declarator
                    .name
                    .as_ref()
                    .map(|ident| ident.span())
                    .ok_or_else(|| "unnamed var declaration is not supported".to_owned())?;
                let local_name = self.oracle_local(name_span).ok_or_else(|| {
                    "cannot determine the type of a 'var' variable in a lambda body".to_owned()
                })?;
                self.desc_from_name(&local_name)
                    .ok_or_else(|| "cannot determine the type of a 'var' variable".to_owned())?
            }
        };
        for _ in &declarator.dims {
            desc = format!("[{desc}");
        }
        let name = declarator.name.as_ref().map(|ident| ident.name.clone());
        Ok((name, desc))
    }

    fn compile_if(&mut self, if_stmt: &java_lang::ast::IfStmt) -> Result<(), String> {
        let cond_desc = self.compile_expr(&if_stmt.cond, Some("Z"))?;
        self.adapt_top(&cond_desc, "Z")?;
        if let Some((_, else_stmt)) = &if_stmt.else_clause {
            let else_label = self.current_code().new_label();
            let end_label = self.current_code().new_label();
            self.current_code().branch(IFEQ, else_label);
            self.compile_stmt(&if_stmt.then_stmt)?;
            let then_reachable = self.current_scope().reachable;
            if then_reachable {
                self.current_code().branch(GOTO, end_label);
            }
            self.current_code().mark(else_label);
            self.current_scope_mut().reachable = true;
            self.compile_stmt(else_stmt)?;
            let else_reachable = self.current_scope().reachable;
            self.current_code().mark(end_label);
            self.current_scope_mut().reachable = then_reachable || else_reachable;
        } else {
            let end_label = self.current_code().new_label();
            self.current_code().branch(IFEQ, end_label);
            self.compile_stmt(&if_stmt.then_stmt)?;
            self.current_code().mark(end_label);
            self.current_scope_mut().reachable = true;
        }
        Ok(())
    }

    fn compile_return(&mut self, ret: &java_lang::ast::ReturnStmt) -> Result<(), String> {
        let sam_ret = self.current_scope().sam_ret.clone();
        let has_finally = !self.current_scope().finally_stack.is_empty();
        match &ret.value {
            Some(value) => {
                if sam_ret == "V" {
                    return Err("cannot return a value from a void lambda".to_owned());
                }
                let desc = self.compile_expr(value, Some(&sam_ret))?;
                self.convert_expr_top(value, &desc, &sam_ret)?;
                if has_finally {
                    let slot = self.alloc_temp(&sam_ret);
                    self.emit_store_local(slot, &sam_ret);
                    self.emit_finally_copies(None)?;
                    if self.current_scope().reachable {
                        self.emit_load_local(slot, &sam_ret);
                        self.current_code().op(return_opcode(&sam_ret));
                    }
                } else {
                    self.current_code().op(return_opcode(&sam_ret));
                }
            }
            None => {
                if sam_ret != "V" {
                    return Err("missing return value in lambda body".to_owned());
                }
                if has_finally {
                    self.emit_finally_copies(None)?;
                }
                if self.current_scope().reachable {
                    self.current_code().op(RETURN);
                }
            }
        }
        self.current_scope_mut().reachable = false;
        Ok(())
    }

    fn compile_while(&mut self, while_stmt: &java_lang::ast::WhileStmt) -> Result<(), String> {
        let label = self.pending_statement_label.take();
        let start = self.current_code().new_label();
        let end = self.current_code().new_label();
        self.current_code().mark(start);
        let cond = self.compile_expr(&while_stmt.cond, Some("Z"))?;
        self.adapt_top(&cond, "Z")?;
        self.current_code().branch(IFEQ, end);
        self.push_loop(label, end, start);
        self.current_scope_mut().reachable = true;
        self.compile_stmt(&while_stmt.body)?;
        if self.current_scope().reachable {
            self.current_code().branch(GOTO, start);
        }
        self.pop_loop();
        self.current_code().mark(end);
        self.current_scope_mut().reachable = true;
        Ok(())
    }

    fn compile_do_while(&mut self, do_while: &java_lang::ast::DoWhileStmt) -> Result<(), String> {
        let label = self.pending_statement_label.take();
        let start = self.current_code().new_label();
        let cond_label = self.current_code().new_label();
        let end = self.current_code().new_label();
        self.current_code().mark(start);
        self.push_loop(label, end, cond_label);
        self.current_scope_mut().reachable = true;
        self.compile_stmt(&do_while.body)?;
        let body_reachable = self.current_scope().reachable;
        let continue_used = self
            .current_scope()
            .loops
            .last()
            .is_some_and(|l| l.continue_used);
        if body_reachable || continue_used {
            self.current_code().mark(cond_label);
            self.current_scope_mut().reachable = true;
            let cond = self.compile_expr(&do_while.cond, Some("Z"))?;
            self.adapt_top(&cond, "Z")?;
            self.current_code().branch(IFNE, start);
        }
        let break_used = self
            .current_scope()
            .loops
            .last()
            .is_some_and(|l| l.break_used);
        self.pop_loop();
        self.current_code().mark(end);
        self.current_scope_mut().reachable = body_reachable || break_used;
        Ok(())
    }

    fn compile_for(&mut self, for_stmt: &java_lang::ast::ForStmt) -> Result<(), String> {
        let label = self.pending_statement_label.take();
        self.current_scope_mut().local_scopes.push(HashMap::new());
        match &for_stmt.init {
            ForInit::Exprs(exprs) => {
                for expr in exprs {
                    let desc = self.compile_expr(expr, None)?;
                    if desc != "V" {
                        emit_pop(self.current_code(), &desc);
                    }
                }
            }
            ForInit::LocalVarDecl(decl) => self.compile_local_decl(decl)?,
        }
        let cond_label = self.current_code().new_label();
        let update_label = self.current_code().new_label();
        let end = self.current_code().new_label();
        self.current_code().mark(cond_label);
        if let Some(cond) = &for_stmt.cond {
            let desc = self.compile_expr(cond, Some("Z"))?;
            self.adapt_top(&desc, "Z")?;
            self.current_code().branch(IFEQ, end);
        }
        self.push_loop(label, end, update_label);
        self.current_scope_mut().reachable = true;
        self.compile_stmt(&for_stmt.body)?;
        let body_reachable = self.current_scope().reachable;
        let continue_used = self
            .current_scope()
            .loops
            .last()
            .is_some_and(|l| l.continue_used);
        let break_used = self
            .current_scope()
            .loops
            .last()
            .is_some_and(|l| l.break_used);
        self.pop_loop();
        self.current_code().mark(update_label);
        if body_reachable || continue_used {
            self.current_scope_mut().reachable = true;
            for expr in &for_stmt.update {
                let desc = self.compile_expr(expr, None)?;
                if desc != "V" {
                    emit_pop(self.current_code(), &desc);
                }
            }
            self.current_code().branch(GOTO, cond_label);
        }
        self.current_code().mark(end);
        self.current_scope_mut().reachable = for_stmt.cond.is_some() || break_used;
        self.current_scope_mut().local_scopes.pop();
        Ok(())
    }

    fn compile_enhanced_for(
        &mut self,
        enhanced: &java_lang::ast::EnhancedForStmt,
    ) -> Result<(), String> {
        let label = self.pending_statement_label.take();
        if enhanced.var_decl.declarators.len() != 1 {
            return Err("unsupported enhanced for declaration".to_owned());
        }
        self.current_scope_mut().local_scopes.push(HashMap::new());
        let (name, element_desc) =
            self.local_decl_type(&enhanced.var_decl, &enhanced.var_decl.declarators[0])?;
        let iterable_desc = self.compile_expr(&enhanced.iterable, None)?;
        let iterable_slot = self.alloc_temp(&iterable_desc);
        self.emit_store_local(iterable_slot, &iterable_desc);
        let var_slot = self.alloc_temp(&element_desc);
        if let Some(name) = name {
            self.current_scope_mut()
                .local_scopes
                .last_mut()
                .unwrap()
                .insert(
                    name,
                    LocalVar {
                        slot: var_slot,
                        desc: element_desc.clone(),
                    },
                );
        }
        let cond_label = self.current_code().new_label();
        let end = self.current_code().new_label();
        if iterable_desc.starts_with('[') {
            let array_element = iterable_desc[1..].to_owned();
            let index_slot = self.alloc_temp("I");
            let increment_label = self.current_code().new_label();
            self.current_code().ldc(Const::Int(0));
            self.emit_store_local(index_slot, "I");
            self.current_code().mark(cond_label);
            self.emit_load_local(index_slot, "I");
            self.emit_load_local(iterable_slot, &iterable_desc);
            self.current_code().op(ARRAYLENGTH);
            self.current_code().branch(IF_ICMPGE, end);
            self.emit_load_local(iterable_slot, &iterable_desc);
            self.emit_load_local(index_slot, "I");
            self.current_code().op(array_load_opcode(&array_element));
            self.adapt_top(&array_element, &element_desc)?;
            self.emit_store_local(var_slot, &element_desc);
            self.push_loop(label.clone(), end, increment_label);
            self.current_scope_mut().reachable = true;
            self.compile_stmt(&enhanced.body)?;
            let body_reachable = self.current_scope().reachable;
            let continue_used = self
                .current_scope()
                .loops
                .last()
                .is_some_and(|l| l.continue_used);
            self.pop_loop();
            if body_reachable || continue_used {
                self.current_code().mark(increment_label);
                self.current_scope_mut().reachable = true;
                self.current_code().iinc(index_slot as u8, 1);
                self.current_code().branch(GOTO, cond_label);
            }
            self.current_code().mark(end);
            self.current_scope_mut().reachable = true;
        } else {
            let iterator_desc = "Ljava/util/Iterator;".to_owned();
            self.emit_load_local(iterable_slot, &iterable_desc);
            if iterable_desc != "Ljava/util/Iterator;" {
                self.current_code().invokeinterface(
                    "java/lang/Iterable",
                    "iterator",
                    "()Ljava/util/Iterator;",
                    1,
                );
            }
            let iterator_slot = self.alloc_temp(&iterator_desc);
            self.emit_store_local(iterator_slot, &iterator_desc);
            self.current_code().mark(cond_label);
            self.emit_load_local(iterator_slot, &iterator_desc);
            self.current_code()
                .invokeinterface("java/util/Iterator", "hasNext", "()Z", 1);
            self.current_code().branch(IFEQ, end);
            self.emit_load_local(iterator_slot, &iterator_desc);
            self.current_code().invokeinterface(
                "java/util/Iterator",
                "next",
                "()Ljava/lang/Object;",
                1,
            );
            self.adapt_top_cast("Ljava/lang/Object;", &element_desc)?;
            self.emit_store_local(var_slot, &element_desc);
            self.push_loop(label, end, cond_label);
            self.current_scope_mut().reachable = true;
            self.compile_stmt(&enhanced.body)?;
            if self.current_scope().reachable {
                self.current_code().branch(GOTO, cond_label);
            }
            self.pop_loop();
            self.current_code().mark(end);
            self.current_scope_mut().reachable = true;
        }
        self.current_scope_mut().local_scopes.pop();
        Ok(())
    }

    fn push_loop(&mut self, label: Option<String>, break_label: u32, continue_label: u32) {
        let scope = self.scopes.last_mut().unwrap();
        let break_index = scope.breakables.len();
        scope.breakables.push(BreakContext {
            label: label.clone(),
            break_label,
            break_used: false,
        });
        scope.loops.push(LoopContext {
            label,
            break_label,
            continue_label,
            break_used: false,
            continue_used: false,
            break_index,
        });
    }

    fn pop_loop(&mut self) {
        let scope = self.scopes.last_mut().unwrap();
        scope.loops.pop();
        scope.breakables.pop();
    }

    fn push_breakable(&mut self, label: Option<String>, break_label: u32) -> usize {
        let scope = self.scopes.last_mut().unwrap();
        let index = scope.breakables.len();
        scope.breakables.push(BreakContext {
            label,
            break_label,
            break_used: false,
        });
        index
    }

    fn pop_breakable(&mut self) -> Option<BreakContext> {
        self.scopes.last_mut().unwrap().breakables.pop()
    }

    fn find_loop(&self, label: Option<&str>) -> Result<(usize, usize, u32), String> {
        let loops = &self.scopes.last().unwrap().loops;
        for (index, entry) in loops.iter().enumerate().rev() {
            if let Some(label) = label {
                if entry.label.as_deref() == Some(label) {
                    return Ok((index, entry.break_index, entry.continue_label));
                }
            } else {
                return Ok((index, entry.break_index, entry.continue_label));
            }
        }
        Err("continue outside of a loop".to_owned())
    }

    fn find_break(&self, label: Option<&str>) -> Result<(usize, u32), String> {
        let breakables = &self.scopes.last().unwrap().breakables;
        for (index, entry) in breakables.iter().enumerate().rev() {
            if let Some(label) = label {
                if entry.label.as_deref() == Some(label) {
                    return Ok((index, entry.break_label));
                }
            } else {
                return Ok((index, entry.break_label));
            }
        }
        Err("break outside of a loop or switch".to_owned())
    }

    fn mark_break_used(&mut self, break_index: usize) {
        let scope = self.scopes.last_mut().unwrap();
        if let Some(entry) = scope.breakables.get_mut(break_index) {
            entry.break_used = true;
        }
        let break_label = scope.breakables.get(break_index).map(|b| b.break_label);
        if let Some(label) = break_label {
            for loop_entry in &mut scope.loops {
                if loop_entry.break_label == label {
                    loop_entry.break_used = true;
                }
            }
        }
    }

    fn compile_method_ref_top(
        &mut self,
        method_ref: &MethodRefExpr,
        target_name: &str,
    ) -> Result<Design, String> {
        let built = self.build_method_ref_class(method_ref, target_name)?;
        self.classes.push(built.generated.clone());
        Ok(Design {
            classes: self.classes.clone(),
            top: built.generated,
        })
    }

    fn compile_nested_method_ref_real(
        &mut self,
        method_ref: &MethodRefExpr,
    ) -> Result<String, String> {
        let target_name = self.oracle_type_of(method_ref.span()).ok_or_else(|| {
            "cannot determine the functional interface of a method reference".to_owned()
        })?;
        let built = self.build_method_ref_class(method_ref, &target_name)?;
        self.classes.push(built.generated.clone());
        self.current_code().class_ref(NEW, &built.generated.name);
        self.current_code().op(DUP);
        if let Some(receiver) = built.receiver {
            let actual = self.compile_expr(&receiver, None)?;
            self.adapt_top(&actual, &built.receiver_desc)?;
        }
        self.current_code().member(
            INVOKESPECIAL,
            &built.generated.name,
            "<init>",
            &built.generated.constructor_desc,
            false,
        );
        Ok(format!("L{};", built.generated.name))
    }

    fn build_method_ref_class(
        &mut self,
        method_ref: &MethodRefExpr,
        target_name: &str,
    ) -> Result<BuiltMethodRef, String> {
        let target_desc = self.desc_from_name(target_name).ok_or_else(|| {
            format!(
                "cannot determine the functional interface of '{}'",
                self.snippet(method_ref.span())
            )
        })?;
        let sam = self.functional_interface_sam(&target_desc)?;
        let class_name = self.next_class_name();
        let mut fields: Vec<LambdaField> = Vec::new();
        let mut field_origins: Vec<FieldOrigin> = Vec::new();
        let mut receiver: Option<Expr> = None;
        let mut receiver_desc = String::new();
        let interface_desc = target_desc.clone();
        let mut code = CodeBuilder::new();
        let base_scope = HashMap::new();
        let mut next_slot = 1u16;
        for param in &sam.params {
            next_slot += desc_slot_size(param);
        }
        let mut helpers = HelperSet::default();
        let is_top = self.scopes.is_empty();
        match &method_ref.target {
            MethodRefTarget::ArrayType(ty) => {
                if sam.params.len() != 1 {
                    return Err(
                        "an array constructor reference needs one integer parameter".to_owned()
                    );
                }
                let array_desc = self.desc_from_type(ty)?;
                let param = sam.params[0].clone();
                emit_load(&mut code, 1, &param);
                emit_conversion(&mut code, &param, "I", ConversionMode::Cast, None)?;
                emit_new_array_prefix_raw(&mut code, &array_desc)?;
                if sam.return_type == "V" {
                    emit_pop(&mut code, &array_desc);
                    code.op(RETURN);
                } else {
                    emit_conversion(
                        &mut code,
                        &array_desc,
                        &sam.return_type,
                        ConversionMode::Cast,
                        None,
                    )?;
                    code.op(return_opcode(&sam.return_type));
                }
            }
            MethodRefTarget::Super(_) | MethodRefTarget::SuperFromType { .. } => {
                return Err("super method references are not supported in lambda bodies".to_owned());
            }
            _ => {
                let info = self.oracle_method_ref(method_ref.span()).ok_or_else(|| {
                    format!(
                        "cannot resolve the method reference '{}' in the debuggee",
                        self.snippet(method_ref.span())
                    )
                })?;
                let owner_id = self.resolve_owner(&info.owner_key)?;
                let owner_desc = self.class_desc(owner_id)?;
                let owner_internal = self.class_internal(owner_id)?;
                let owner_binary = self.owner_binary(owner_id)?;
                let qualifier_id = if info.receiver_key.is_empty() || info.receiver_key == "unknown"
                {
                    owner_id
                } else {
                    self.resolve_owner(&info.receiver_key).unwrap_or(owner_id)
                };
                let qualifier_desc = self.class_desc(qualifier_id)?;
                match info.kind {
                    MethodRefKind::Constructor => {
                        let (declaring_id, ctor) =
                            self.resolve_constructor(owner_id, &info.erased_params)?;
                        let reflection = self.needs_reflection(ctor.mods, declaring_id)?;
                        let param_descs = ctor.params.clone();
                        if sam.params.len() != param_descs.len() {
                            return Err(
                                "constructor reference has incompatible parameters".to_owned()
                            );
                        }
                        let mut arg_slots = Vec::new();
                        let mut slot = 1u16;
                        for (index, param) in sam.params.iter().enumerate() {
                            emit_load(&mut code, slot, param);
                            emit_conversion(
                                &mut code,
                                param,
                                &param_descs[index],
                                ConversionMode::Cast,
                                None,
                            )?;
                            let tmp = slot;
                            // Reuse the SAM slot as the converted argument.
                            emit_store(&mut code, tmp, &param_descs[index]);
                            arg_slots.push((tmp, param_descs[index].clone()));
                            slot += desc_slot_size(param);
                        }
                        let semantic = self
                            .oracle_type_of(method_ref.span())
                            .and_then(|n| self.desc_from_name(&n))
                            .unwrap_or_else(|| owner_desc.clone());
                        if reflection {
                            helpers.new = true;
                            helpers.class = true;
                            emit_reflection_new_raw(
                                &mut code,
                                &class_name,
                                &owner_binary,
                                &param_descs,
                                &arg_slots,
                            )?;
                            if sam.return_type == "V" {
                                code.op(POP);
                                code.op(RETURN);
                            } else {
                                emit_conversion(
                                    &mut code,
                                    "Ljava/lang/Object;",
                                    &sam.return_type,
                                    ConversionMode::Cast,
                                    None,
                                )?;
                                code.op(return_opcode(&sam.return_type));
                            }
                            let scope = LambdaScope {
                                class_name: class_name.clone(),
                                interface_desc: interface_desc.clone(),
                                sam_name: sam.name.clone(),
                                sam_desc: sam.descriptor.clone(),
                                sam_ret: sam.return_type.clone(),
                                fields,
                                field_origins,
                                capture_fields: HashMap::new(),
                                local_scopes: vec![base_scope],
                                next_slot,
                                max_locals: next_slot.max(1),
                                code,
                                reachable: false,
                                helpers,
                                loops: Vec::new(),
                                breakables: Vec::new(),
                                exceptions: Vec::new(),
                                finally_stack: Vec::new(),
                                active_regions: Vec::new(),
                                yield_targets: Vec::new(),
                                next_try_id: 0,
                                next_region_id: 0,
                                paused_region_from: u64::MAX,
                                parent: if self.scopes.is_empty() {
                                    None
                                } else {
                                    Some(self.scopes.len() - 1)
                                },
                            };
                            let generated = self.finish_scope(scope)?;
                            return Ok(BuiltMethodRef {
                                generated,
                                receiver,
                                receiver_desc,
                            });
                        }
                        code.class_ref(NEW, &owner_internal);
                        code.op(DUP);
                        for (arg_slot, arg_desc) in &arg_slots {
                            emit_load(&mut code, *arg_slot, arg_desc);
                        }
                        code.member(
                            INVOKESPECIAL,
                            &owner_internal,
                            "<init>",
                            &ctor.signature,
                            false,
                        );
                        if sam.return_type == "V" {
                            emit_pop(&mut code, &owner_desc);
                            code.op(RETURN);
                        } else {
                            emit_conversion(
                                &mut code,
                                &owner_desc,
                                &sam.return_type,
                                ConversionMode::Cast,
                                None,
                            )?;
                            code.op(return_opcode(&sam.return_type));
                        }
                        let _ = semantic;
                    }
                    MethodRefKind::Bound => {
                        let receiver_expr = method_ref_receiver_expr(method_ref)?;
                        let (declaring_id, method) =
                            self.resolve_method(owner_id, &info.name, &info.erased_params)?;
                        let receiver_static = self
                            .expr_desc(&receiver_expr)
                            .unwrap_or_else(|_| qualifier_desc.clone());
                        let preferred = if is_ref_desc(&receiver_static) {
                            Some(receiver_static.as_str())
                        } else {
                            None
                        };
                        let link = self.link_member(declaring_id, method.mods, preferred)?;
                        let field_desc = if link.reflection {
                            if self.desc_accessible(&receiver_static) {
                                receiver_static.clone()
                            } else if self.desc_accessible(&qualifier_desc) {
                                qualifier_desc.clone()
                            } else if self.desc_accessible(&owner_desc) {
                                owner_desc.clone()
                            } else {
                                "Ljava/lang/Object;".to_owned()
                            }
                        } else {
                            link.owner_desc.clone()
                        };
                        fields.push(LambdaField {
                            name: "$c0".to_owned(),
                            desc: field_desc.clone(),
                        });
                        if is_top {
                            field_origins.push(FieldOrigin::Top(TopCapture::ValueExpr(Box::new(
                                receiver_expr.clone(),
                            ))));
                        } else {
                            field_origins.push(FieldOrigin::Child(ChildSource::Local {
                                slot: 0,
                                desc: field_desc.clone(),
                            }));
                        }
                        receiver = Some(receiver_expr);
                        receiver_desc = field_desc.clone();
                        let param_descs = method.params.clone();
                        if sam.params.len() != param_descs.len() {
                            return Err("method reference has incompatible parameters".to_owned());
                        }
                        let recv_temp = next_slot;
                        next_slot += 1;
                        code.op_u8(ALOAD, 0);
                        code.member(GETFIELD, &class_name, "$c0", &field_desc, false);
                        code.op_u8(ASTORE, recv_temp as u8);
                        let mut arg_slots = Vec::new();
                        let mut slot = 1u16;
                        for (index, param) in sam.params.iter().enumerate() {
                            emit_load(&mut code, slot, param);
                            emit_conversion(
                                &mut code,
                                param,
                                &param_descs[index],
                                ConversionMode::Cast,
                                None,
                            )?;
                            let tmp = next_slot;
                            next_slot += desc_slot_size(&param_descs[index]);
                            emit_store(&mut code, tmp, &param_descs[index]);
                            arg_slots.push((tmp, param_descs[index].clone()));
                            slot += desc_slot_size(param);
                        }
                        if link.reflection {
                            helpers.call = true;
                            helpers.class = true;
                            emit_reflection_call_raw(
                                &mut code,
                                Some((recv_temp, field_desc.clone())),
                                &class_name,
                                &link.owner_binary,
                                &method.name,
                                &param_descs,
                                &arg_slots,
                                false,
                            )?;
                            if method.return_type == "V" {
                                code.op(POP);
                                if sam.return_type == "V" {
                                    code.op(RETURN);
                                } else {
                                    return Err(
                                        "void method reference used with a value interface"
                                            .to_owned(),
                                    );
                                }
                            } else if sam.return_type == "V" {
                                emit_pop(&mut code, "Ljava/lang/Object;");
                                code.op(RETURN);
                            } else {
                                emit_conversion(
                                    &mut code,
                                    "Ljava/lang/Object;",
                                    &method.return_type,
                                    ConversionMode::Cast,
                                    None,
                                )?;
                                emit_conversion(
                                    &mut code,
                                    &method.return_type,
                                    &sam.return_type,
                                    ConversionMode::Cast,
                                    None,
                                )?;
                                code.op(return_opcode(&sam.return_type));
                            }
                        } else {
                            emit_load(&mut code, recv_temp, &field_desc);
                            for (arg_slot, arg_desc) in &arg_slots {
                                emit_load(&mut code, *arg_slot, arg_desc);
                            }
                            if link.is_interface {
                                let count: u8 = (1 + param_descs
                                    .iter()
                                    .map(|d| desc_slot_size(d))
                                    .sum::<u16>())
                                    as u8;
                                code.invokeinterface(
                                    &link.owner_internal,
                                    &method.name,
                                    &method.signature,
                                    count,
                                );
                            } else {
                                code.member(
                                    INVOKEVIRTUAL,
                                    &link.owner_internal,
                                    &method.name,
                                    &method.signature,
                                    false,
                                );
                            }
                            if method.return_type == "V" {
                                if sam.return_type == "V" {
                                    code.op(RETURN);
                                } else {
                                    return Err(
                                        "void method reference used with a value interface"
                                            .to_owned(),
                                    );
                                }
                            } else if sam.return_type == "V" {
                                emit_pop(&mut code, &method.return_type);
                                code.op(RETURN);
                            } else {
                                emit_conversion(
                                    &mut code,
                                    &method.return_type,
                                    &sam.return_type,
                                    ConversionMode::Cast,
                                    None,
                                )?;
                                code.op(return_opcode(&sam.return_type));
                            }
                        }
                    }
                    MethodRefKind::Static | MethodRefKind::Unbound => {
                        let (declaring_id, method) =
                            self.resolve_method(owner_id, &info.name, &info.erased_params)?;
                        let preferred = if is_ref_desc(&qualifier_desc) {
                            Some(qualifier_desc.as_str())
                        } else {
                            None
                        };
                        let link = self.link_member(declaring_id, method.mods, preferred)?;
                        let receiver_storage_desc = if link.reflection {
                            if self.desc_accessible(&qualifier_desc) {
                                qualifier_desc.clone()
                            } else if self.desc_accessible(&owner_desc) {
                                owner_desc.clone()
                            } else {
                                "Ljava/lang/Object;".to_owned()
                            }
                        } else {
                            link.owner_desc.clone()
                        };
                        let param_descs = method.params.clone();
                        let is_static = method.is_static();
                        let is_unbound = info.kind == MethodRefKind::Unbound && !is_static;
                        let expected = if is_unbound {
                            param_descs.len() + 1
                        } else {
                            param_descs.len()
                        };
                        if sam.params.len() != expected {
                            return Err("method reference has incompatible parameters".to_owned());
                        }
                        let mut arg_slots = Vec::new();
                        let mut slot = 1u16;
                        let mut receiver_slot: Option<(u16, String)> = None;
                        if is_unbound {
                            emit_load(&mut code, slot, &sam.params[0]);
                            emit_conversion(
                                &mut code,
                                &sam.params[0],
                                &receiver_storage_desc,
                                ConversionMode::Cast,
                                None,
                            )?;
                            let recv = next_slot;
                            next_slot += desc_slot_size(&receiver_storage_desc);
                            emit_store(&mut code, recv, &receiver_storage_desc);
                            receiver_slot = Some((recv, receiver_storage_desc.clone()));
                            slot += desc_slot_size(&sam.params[0]);
                        }
                        let start = if is_unbound { 1 } else { 0 };
                        for (index, param) in sam.params[start..].iter().enumerate() {
                            let target_index = index;
                            emit_load(&mut code, slot, param);
                            emit_conversion(
                                &mut code,
                                param,
                                &param_descs[target_index],
                                ConversionMode::Cast,
                                None,
                            )?;
                            let tmp = next_slot;
                            next_slot += desc_slot_size(&param_descs[target_index]);
                            emit_store(&mut code, tmp, &param_descs[target_index]);
                            arg_slots.push((tmp, param_descs[target_index].clone()));
                            slot += desc_slot_size(param);
                        }
                        if link.reflection {
                            helpers.call = true;
                            helpers.class = true;
                            if is_static {
                                emit_reflection_call_raw(
                                    &mut code,
                                    None,
                                    &class_name,
                                    &link.owner_binary,
                                    &method.name,
                                    &param_descs,
                                    &arg_slots,
                                    true,
                                )?;
                            } else {
                                let recv =
                                    receiver_slot.as_ref().map(|(s, desc)| (*s, desc.clone()));
                                emit_reflection_call_raw(
                                    &mut code,
                                    recv,
                                    &class_name,
                                    &link.owner_binary,
                                    &method.name,
                                    &param_descs,
                                    &arg_slots,
                                    false,
                                )?;
                            }
                            if method.return_type == "V" {
                                code.op(POP);
                                if sam.return_type == "V" {
                                    code.op(RETURN);
                                } else {
                                    return Err(
                                        "void method reference used with a value interface"
                                            .to_owned(),
                                    );
                                }
                            } else if sam.return_type == "V" {
                                emit_pop(&mut code, "Ljava/lang/Object;");
                                code.op(RETURN);
                            } else {
                                emit_conversion(
                                    &mut code,
                                    "Ljava/lang/Object;",
                                    &method.return_type,
                                    ConversionMode::Cast,
                                    None,
                                )?;
                                emit_conversion(
                                    &mut code,
                                    &method.return_type,
                                    &sam.return_type,
                                    ConversionMode::Cast,
                                    None,
                                )?;
                                code.op(return_opcode(&sam.return_type));
                            }
                        } else {
                            if let Some((recv_slot, recv_desc)) = &receiver_slot {
                                emit_load(&mut code, *recv_slot, recv_desc);
                            }
                            for (arg_slot, arg_desc) in &arg_slots {
                                emit_load(&mut code, *arg_slot, arg_desc);
                            }
                            if is_static {
                                code.member(
                                    INVOKESTATIC,
                                    &link.owner_internal,
                                    &method.name,
                                    &method.signature,
                                    link.is_interface,
                                );
                            } else if link.is_interface {
                                let count: u8 = (1 + param_descs
                                    .iter()
                                    .map(|d| desc_slot_size(d))
                                    .sum::<u16>())
                                    as u8;
                                code.invokeinterface(
                                    &link.owner_internal,
                                    &method.name,
                                    &method.signature,
                                    count,
                                );
                            } else {
                                code.member(
                                    INVOKEVIRTUAL,
                                    &link.owner_internal,
                                    &method.name,
                                    &method.signature,
                                    false,
                                );
                            }
                            if method.return_type == "V" {
                                if sam.return_type == "V" {
                                    code.op(RETURN);
                                } else {
                                    return Err(
                                        "void method reference used with a value interface"
                                            .to_owned(),
                                    );
                                }
                            } else if sam.return_type == "V" {
                                emit_pop(&mut code, &method.return_type);
                                code.op(RETURN);
                            } else {
                                emit_conversion(
                                    &mut code,
                                    &method.return_type,
                                    &sam.return_type,
                                    ConversionMode::Cast,
                                    None,
                                )?;
                                code.op(return_opcode(&sam.return_type));
                            }
                        }
                    }
                }
            }
        }
        let scope = LambdaScope {
            class_name: class_name.clone(),
            interface_desc: interface_desc.clone(),
            sam_name: sam.name.clone(),
            sam_desc: sam.descriptor.clone(),
            sam_ret: sam.return_type.clone(),
            fields,
            field_origins,
            capture_fields: HashMap::new(),
            local_scopes: vec![base_scope],
            next_slot,
            max_locals: next_slot.max(1),
            code,
            reachable: false,
            helpers,
            loops: Vec::new(),
            breakables: Vec::new(),
            exceptions: Vec::new(),
            finally_stack: Vec::new(),
            active_regions: Vec::new(),
            yield_targets: Vec::new(),
            next_try_id: 0,
            next_region_id: 0,
            paused_region_from: u64::MAX,
            parent: if self.scopes.is_empty() {
                None
            } else {
                Some(self.scopes.len() - 1)
            },
        };
        let _ = interface_desc;
        let generated = self.finish_scope(scope)?;
        Ok(BuiltMethodRef {
            generated,
            receiver,
            receiver_desc,
        })
    }
}

struct BuiltMethodRef {
    generated: GeneratedClass,
    receiver: Option<Expr>,
    receiver_desc: String,
}

struct MemberLink {
    owner_internal: String,
    owner_desc: String,
    owner_binary: String,
    is_interface: bool,
    reflection: bool,
}

enum PreparedLValue {
    Local {
        slot: u16,
        desc: String,
    },
    StaticField {
        owner_internal: String,
        owner_binary: String,
        name: String,
        desc: String,
        reflection: bool,
        is_interface: bool,
    },
    InstanceField {
        receiver_slot: u16,
        receiver_desc: String,
        owner_internal: String,
        owner_desc: String,
        owner_binary: String,
        name: String,
        desc: String,
        reflection: bool,
    },
    Array {
        array_slot: u16,
        array_desc: String,
        index_slot: u16,
        desc: String,
    },
}

impl PreparedLValue {
    fn desc(&self) -> &str {
        match self {
            PreparedLValue::Local { desc, .. } => desc,
            PreparedLValue::StaticField { desc, .. } => desc,
            PreparedLValue::InstanceField { desc, .. } => desc,
            PreparedLValue::Array { desc, .. } => desc,
        }
    }
}

#[derive(Clone)]
struct SamInfo {
    name: String,
    descriptor: String,
    params: Vec<String>,
    return_type: String,
}

fn emit_reflection_call_raw(
    code: &mut CodeBuilder,
    receiver: Option<(u16, String)>,
    class_name: &str,
    owner_binary: &str,
    method_name: &str,
    param_descs: &[String],
    arg_slots: &[(u16, String)],
    is_static: bool,
) -> Result<(), String> {
    if let Some((slot, desc)) = &receiver {
        emit_load(code, *slot, desc);
    } else {
        code.op(ACONST_NULL);
    }
    code.ldc(Const::String(owner_binary.to_owned()));
    code.ldc(Const::String(method_name.to_owned()));
    code.ldc(Const::Int(param_descs.len() as i32));
    code.class_ref(ANEWARRAY, "java/lang/Class");
    for (index, param) in param_descs.iter().enumerate() {
        code.op(DUP);
        code.ldc(Const::Int(index as i32));
        if is_primitive_desc(param) {
            code.member(
                GETSTATIC,
                wrapper_internal(param),
                "TYPE",
                "Ljava/lang/Class;",
                false,
            );
        } else {
            code.ldc(Const::String(desc_binary_name(param)));
            code.member(
                INVOKESTATIC,
                class_name,
                "$class",
                "(Ljava/lang/String;)Ljava/lang/Class;",
                false,
            );
        }
        code.op(AASTORE);
    }
    code.ldc(Const::Int(arg_slots.len() as i32));
    code.class_ref(ANEWARRAY, "java/lang/Object");
    for (index, ((slot, desc), param)) in arg_slots.iter().zip(param_descs.iter()).enumerate() {
        code.op(DUP);
        code.ldc(Const::Int(index as i32));
        emit_load(code, *slot, desc);
        if is_primitive_desc(param) {
            emit_box(code, param);
        }
        code.op(AASTORE);
    }
    code.op(if is_static { ICONST_1 } else { ICONST_0 });
    code.member(
        INVOKESTATIC,
        class_name,
        "$call",
        "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;[Ljava/lang/Class;[Ljava/lang/Object;Z)Ljava/lang/Object;",
        false,
    );
    Ok(())
}

fn emit_reflection_new_raw(
    code: &mut CodeBuilder,
    class_name: &str,
    owner_binary: &str,
    param_descs: &[String],
    arg_slots: &[(u16, String)],
) -> Result<(), String> {
    code.ldc(Const::String(owner_binary.to_owned()));
    code.ldc(Const::Int(param_descs.len() as i32));
    code.class_ref(ANEWARRAY, "java/lang/Class");
    for (index, param) in param_descs.iter().enumerate() {
        code.op(DUP);
        code.ldc(Const::Int(index as i32));
        if is_primitive_desc(param) {
            code.member(
                GETSTATIC,
                wrapper_internal(param),
                "TYPE",
                "Ljava/lang/Class;",
                false,
            );
        } else {
            code.ldc(Const::String(desc_binary_name(param)));
            code.member(
                INVOKESTATIC,
                class_name,
                "$class",
                "(Ljava/lang/String;)Ljava/lang/Class;",
                false,
            );
        }
        code.op(AASTORE);
    }
    code.ldc(Const::Int(arg_slots.len() as i32));
    code.class_ref(ANEWARRAY, "java/lang/Object");
    for (index, ((slot, desc), param)) in arg_slots.iter().zip(param_descs.iter()).enumerate() {
        code.op(DUP);
        code.ldc(Const::Int(index as i32));
        emit_load(code, *slot, desc);
        if is_primitive_desc(param) {
            emit_box(code, param);
        }
        code.op(AASTORE);
    }
    code.member(
        INVOKESTATIC,
        class_name,
        "$new",
        "(Ljava/lang/String;[Ljava/lang/Class;[Ljava/lang/Object;)Ljava/lang/Object;",
        false,
    );
    Ok(())
}

fn span_type_in_oracle(oracle: &Oracle, span: java_lang::Span) -> String {
    let Some(start) = span.start().checked_sub(EXPR_PREFIX.len()) else {
        return "unknown".to_owned();
    };
    let Some(end) = span.end().checked_sub(EXPR_PREFIX.len()) else {
        return "unknown".to_owned();
    };
    oracle
        .expr_types
        .get(&(start, end))
        .cloned()
        .unwrap_or_else(|| "unknown".to_owned())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SwitchKind {
    Int,
    String,
    Enum,
}

fn switch_arm_case(arm: &SwitchArm) -> &SwitchCase {
    match arm {
        SwitchArm::Expr(case, _, _)
        | SwitchArm::Block(case, _, _)
        | SwitchArm::Throw(case, _, _)
        | SwitchArm::Colon(case, _) => case,
    }
}

fn parse_method_desc(desc: &str) -> (Vec<String>, String) {
    let bytes = desc.as_bytes();
    let mut params = Vec::new();
    let mut i = 1usize;
    while i < bytes.len() && bytes[i] != b')' {
        let start = i;
        while i < bytes.len() && bytes[i] == b'[' {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'L' {
            while i < bytes.len() && bytes[i] != b';' {
                i += 1;
            }
            i += 1;
        } else {
            i += 1;
        }
        params.push(desc[start..i.min(desc.len())].to_owned());
    }
    let ret = if i < desc.len() {
        desc[i + 1..].to_owned()
    } else {
        "V".to_owned()
    };
    (params, ret)
}

fn desc_internal(desc: &str) -> String {
    desc.strip_prefix('L')
        .and_then(|s| s.strip_suffix(';'))
        .unwrap_or(desc)
        .to_owned()
}

fn desc_binary_name(desc: &str) -> String {
    if desc.starts_with('[') {
        desc.replace('/', ".")
    } else {
        desc_internal(desc).replace('/', ".")
    }
}

fn is_primitive_desc(desc: &str) -> bool {
    desc.len() == 1
        && matches!(
            desc.as_bytes()[0],
            b'Z' | b'B' | b'C' | b'S' | b'I' | b'J' | b'F' | b'D'
        )
}

fn is_ref_desc(desc: &str) -> bool {
    matches!(desc.as_bytes().first(), Some(b'L') | Some(b'['))
}

fn is_wide_desc(desc: &str) -> bool {
    matches!(desc, "J" | "D")
}

fn desc_slot_size(desc: &str) -> u16 {
    if is_wide_desc(desc) {
        2
    } else if desc == "V" {
        0
    } else {
        1
    }
}

fn is_boolean_desc(desc: &str) -> bool {
    desc == "Z" || desc == "Ljava/lang/Boolean;"
}

fn numeric_primitive_desc(desc: &str) -> Option<String> {
    match desc {
        "B" | "S" | "C" | "I" => Some("I".to_owned()),
        "J" => Some("J".to_owned()),
        "F" => Some("F".to_owned()),
        "D" => Some("D".to_owned()),
        "Z" => Some("Z".to_owned()),
        "Ljava/lang/Byte;"
        | "Ljava/lang/Short;"
        | "Ljava/lang/Character;"
        | "Ljava/lang/Integer;" => Some("I".to_owned()),
        "Ljava/lang/Long;" => Some("J".to_owned()),
        "Ljava/lang/Float;" => Some("F".to_owned()),
        "Ljava/lang/Double;" => Some("D".to_owned()),
        "Ljava/lang/Boolean;" => Some("Z".to_owned()),
        _ => None,
    }
}

fn promote_desc(left: &str, right: &str) -> String {
    let lp = numeric_primitive_desc(left).unwrap_or_else(|| "I".to_owned());
    let rp = numeric_primitive_desc(right).unwrap_or_else(|| "I".to_owned());
    promote_prim(&lp, &rp)
}

fn promote_prim(left: &str, right: &str) -> String {
    let rank = |p: &str| match p {
        "D" => 4,
        "F" => 3,
        "J" => 2,
        _ => 1,
    };
    if left == "Z" && right == "Z" {
        return "Z".to_owned();
    }
    if rank(left) >= rank(right) {
        if left == "Z" {
            "I".to_owned()
        } else {
            left.to_owned()
        }
    } else if right == "Z" {
        "I".to_owned()
    } else {
        right.to_owned()
    }
}

fn return_opcode(desc: &str) -> u8 {
    match desc {
        "V" => RETURN,
        "J" => LRETURN,
        "F" => FRETURN,
        "D" => DRETURN,
        "Z" | "B" | "C" | "S" | "I" => IRETURN,
        _ => ARETURN,
    }
}

fn emit_load(code: &mut CodeBuilder, slot: u16, desc: &str) {
    let op = match desc.as_bytes().first() {
        Some(b'J') => LLOAD,
        Some(b'F') => FLOAD,
        Some(b'D') => DLOAD,
        Some(b'L') | Some(b'[') => ALOAD,
        _ => ILOAD,
    };
    code.op_u8(op, slot as u8);
}

fn emit_store(code: &mut CodeBuilder, slot: u16, desc: &str) {
    let op = match desc.as_bytes().first() {
        Some(b'J') => LSTORE,
        Some(b'F') => FSTORE,
        Some(b'D') => DSTORE,
        Some(b'L') | Some(b'[') => ASTORE,
        _ => ISTORE,
    };
    code.op_u8(op, slot as u8);
}

fn emit_pop(code: &mut CodeBuilder, desc: &str) {
    if is_wide_desc(desc) {
        code.op(POP2);
    } else {
        code.op(POP);
    }
}

fn wrapper_internal(desc: &str) -> &'static str {
    match desc.as_bytes().first() {
        Some(b'Z') => "java/lang/Boolean",
        Some(b'B') => "java/lang/Byte",
        Some(b'C') => "java/lang/Character",
        Some(b'S') => "java/lang/Short",
        Some(b'J') => "java/lang/Long",
        Some(b'F') => "java/lang/Float",
        Some(b'D') => "java/lang/Double",
        _ => "java/lang/Integer",
    }
}

fn unbox_method(desc: &str) -> &'static str {
    match desc.as_bytes().first() {
        Some(b'Z') => "booleanValue",
        Some(b'B') => "byteValue",
        Some(b'C') => "charValue",
        Some(b'S') => "shortValue",
        Some(b'J') => "longValue",
        Some(b'F') => "floatValue",
        Some(b'D') => "doubleValue",
        _ => "intValue",
    }
}

fn emit_box(code: &mut CodeBuilder, desc: &str) {
    let wrapper = wrapper_internal(desc);
    code.member(
        INVOKESTATIC,
        wrapper,
        "valueOf",
        &format!("({desc})L{wrapper};"),
        false,
    );
}

fn unlock_wrapper(desc: &str) -> Option<&'static str> {
    match desc {
        "Ljava/lang/Boolean;" => Some("Z"),
        "Ljava/lang/Byte;" => Some("B"),
        "Ljava/lang/Character;" => Some("C"),
        "Ljava/lang/Short;" => Some("S"),
        "Ljava/lang/Integer;" => Some("I"),
        "Ljava/lang/Long;" => Some("J"),
        "Ljava/lang/Float;" => Some("F"),
        "Ljava/lang/Double;" => Some("D"),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConversionMode {
    Assignment,
    Invocation,
    Cast,
}

#[derive(Clone, Copy)]
struct IntConstant {
    kind: &'static str,
    value: i64,
}

fn primitive_widens(from: &str, to: &str) -> bool {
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

fn constant_narrow_fits(value: i64, target: &str) -> bool {
    match target {
        "B" => (i8::MIN as i64..=i8::MAX as i64).contains(&value),
        "S" => (i16::MIN as i64..=i16::MAX as i64).contains(&value),
        "C" => (0..=u16::MAX as i64).contains(&value),
        _ => false,
    }
}

fn can_constant_narrow(constant: Option<IntConstant>, from: &str, to: &str) -> bool {
    let Some(constant) = constant else {
        return false;
    };
    matches!(from, "B" | "S" | "C" | "I")
        && matches!(constant.kind, "B" | "S" | "C" | "I")
        && matches!(to, "B" | "S" | "C")
        && constant_narrow_fits(constant.value, to)
}

/// Emits JLS 5.2 (assignment), 5.3 (invocation) or 5.5 (casting) conversion.
fn emit_conversion(
    code: &mut CodeBuilder,
    from: &str,
    to: &str,
    mode: ConversionMode,
    constant: Option<IntConstant>,
) -> Result<(), String> {
    if from == to || to == "V" {
        return Ok(());
    }
    if from == "V" {
        return Err("a void expression cannot be converted to a value".to_owned());
    }
    if is_primitive_desc(to) {
        let primitive = if is_primitive_desc(from) {
            Some(from)
        } else if let Some(prim) = unlock_wrapper(from) {
            let wrapper = wrapper_internal(prim);
            code.class_ref(CHECKCAST, wrapper);
            code.member(
                INVOKEVIRTUAL,
                wrapper,
                unbox_method(prim),
                &format!("(){}", prim),
                false,
            );
            Some(prim)
        } else if is_ref_desc(from) {
            if mode == ConversionMode::Cast {
                let wrapper = wrapper_internal(to);
                code.class_ref(CHECKCAST, wrapper);
                code.member(
                    INVOKEVIRTUAL,
                    wrapper,
                    unbox_method(to),
                    &format!("(){}", to),
                    false,
                );
                Some(to)
            } else {
                return Err(format!("cannot convert {from} to {to}"));
            }
        } else {
            None
        };
        let Some(primitive) = primitive else {
            return Err(format!("cannot convert {from} to {to}"));
        };
        if primitive == to {
            return Ok(());
        }
        if primitive == "Z" || to == "Z" {
            return Err(format!("cannot convert {from} to {to}"));
        }
        if primitive_widens(primitive, to) {
            emit_primitive_conversion(code, primitive, to);
            return Ok(());
        }
        if mode == ConversionMode::Cast {
            emit_primitive_conversion(code, primitive, to);
            return Ok(());
        }
        if mode == ConversionMode::Assignment && can_constant_narrow(constant, primitive, to) {
            // The narrowed integral value stays on the operand stack as an int.
            return Ok(());
        }
        return Err(format!("cannot convert {from} to {to}"));
    }
    if is_ref_desc(to) {
        if is_primitive_desc(from) {
            if let Some(target_primitive) = unlock_wrapper(to) {
                if mode == ConversionMode::Assignment
                    && matches!(target_primitive, "B" | "S" | "C")
                    && can_constant_narrow(constant, from, target_primitive)
                {
                    emit_box(code, target_primitive);
                    return Ok(());
                }
                if target_primitive != from {
                    if mode == ConversionMode::Cast && from != "Z" && target_primitive != "Z" {
                        emit_primitive_conversion(code, from, target_primitive);
                        emit_box(code, target_primitive);
                        return Ok(());
                    }
                    return Err(format!("cannot convert {from} to {to}"));
                }
                emit_box(code, from);
                return Ok(());
            }
            emit_box(code, from);
            if to != "Ljava/lang/Object;" {
                code.class_ref(CHECKCAST, &class_cp_name(to));
            }
            return Ok(());
        }
        if is_ref_desc(from) {
            if to != "Ljava/lang/Object;" {
                code.class_ref(CHECKCAST, &class_cp_name(to));
            }
            return Ok(());
        }
    }
    Err(format!("cannot convert {from} to {to}"))
}

fn emit_primitive_conversion(code: &mut CodeBuilder, from: &str, to: &str) {
    if from == to {
        return;
    }
    let to_int = |code: &mut CodeBuilder| match from {
        "J" => code.op(L2I),
        "F" => code.op(F2I),
        "D" => code.op(D2I),
        _ => {}
    };
    match to {
        "I" => to_int(code),
        "B" => {
            to_int(code);
            code.op(I2B);
        }
        "C" => {
            to_int(code);
            code.op(I2C);
        }
        "S" => {
            to_int(code);
            code.op(I2S);
        }
        "J" => match from {
            "B" | "C" | "S" | "I" => code.op(I2L),
            "F" => code.op(F2L),
            "D" => code.op(D2L),
            _ => {}
        },
        "F" => match from {
            "B" | "C" | "S" | "I" => code.op(I2F),
            "J" => code.op(L2F),
            "D" => code.op(D2F),
            _ => {}
        },
        "D" => match from {
            "B" | "C" | "S" | "I" => code.op(I2D),
            "J" => code.op(L2D),
            "F" => code.op(F2D),
            _ => {}
        },
        _ => {}
    }
}

fn int_constant_expr(expr: &Expr) -> Option<IntConstant> {
    match expr {
        Expr::Paren { expr, .. } => int_constant_expr(expr),
        Expr::Literal(lit) => match lit {
            Lit::Int(value) => match super::parse_int_literal(&value.value).ok()? {
                JValue::Int(value) => Some(IntConstant {
                    kind: "I",
                    value: i64::from(value),
                }),
                JValue::Long(value) => Some(IntConstant { kind: "J", value }),
                _ => None,
            },
            Lit::Char(value) => {
                let text = super::unescape_java(&value.value);
                let ch = text.chars().next()?;
                Some(IntConstant {
                    kind: "C",
                    value: i64::from(ch as u32),
                })
            }
            Lit::Bool(value) => Some(IntConstant {
                kind: "Z",
                value: i64::from(value.value),
            }),
            _ => None,
        },
        Expr::Cast(cast) => {
            let target = match &cast.target_type {
                Type::Primitive(primitive) => match primitive.kind {
                    PrimitiveTypeKind::Byte => "B",
                    PrimitiveTypeKind::Char => "C",
                    PrimitiveTypeKind::Short => "S",
                    PrimitiveTypeKind::Int => "I",
                    PrimitiveTypeKind::Long => "J",
                    PrimitiveTypeKind::Boolean
                    | PrimitiveTypeKind::Float
                    | PrimitiveTypeKind::Double => return None,
                },
                _ => return None,
            };
            let inner = int_constant_expr(&cast.expr)?;
            if inner.kind == "Z" || target == "Z" {
                return None;
            }
            let value = match target {
                "B" => i64::from(inner.value as i8),
                "S" => i64::from(inner.value as i16),
                "C" => i64::from(inner.value as u16),
                "I" => i64::from(inner.value as i32),
                "J" => inner.value,
                _ => return None,
            };
            Some(IntConstant {
                kind: target,
                value,
            })
        }
        Expr::Unary(unary) => {
            let inner = int_constant_expr(&unary.expr)?;
            if inner.kind == "Z" {
                return None;
            }
            match unary.op {
                UnaryOp::Neg | UnaryOp::BitNot => {
                    if inner.kind == "J" {
                        let value = if unary.op == UnaryOp::Neg {
                            inner.value.wrapping_neg()
                        } else {
                            !inner.value
                        };
                        Some(IntConstant { kind: "J", value })
                    } else {
                        let x = inner.value as i32;
                        let value = if unary.op == UnaryOp::Neg {
                            x.wrapping_neg()
                        } else {
                            !x
                        };
                        Some(IntConstant {
                            kind: "I",
                            value: i64::from(value),
                        })
                    }
                }
                _ => None,
            }
        }
        Expr::Binary(binary) => {
            let left = int_constant_expr(&binary.left)?;
            let right = int_constant_expr(&binary.right)?;
            if left.kind == "Z" || right.kind == "Z" {
                return None;
            }
            let long = left.kind == "J" || right.kind == "J";
            if !matches!(
                binary.op.op,
                BinOp::Add
                    | BinOp::Sub
                    | BinOp::Mul
                    | BinOp::Div
                    | BinOp::Rem
                    | BinOp::And
                    | BinOp::Or
                    | BinOp::Xor
                    | BinOp::LShift
                    | BinOp::RShift
                    | BinOp::URShift
            ) {
                return None;
            }
            if long {
                let a = left.value;
                let b = right.value;
                let value = match binary.op.op {
                    BinOp::Add => a.wrapping_add(b),
                    BinOp::Sub => a.wrapping_sub(b),
                    BinOp::Mul => a.wrapping_mul(b),
                    BinOp::Div => {
                        if b == 0 {
                            return None;
                        }
                        a.wrapping_div(b)
                    }
                    BinOp::Rem => {
                        if b == 0 {
                            return None;
                        }
                        a.wrapping_rem(b)
                    }
                    BinOp::And => a & b,
                    BinOp::Or => a | b,
                    BinOp::Xor => a ^ b,
                    BinOp::LShift => a.wrapping_shl((b & 0x3f) as u32),
                    BinOp::RShift => a.wrapping_shr((b & 0x3f) as u32),
                    BinOp::URShift => ((a as u64).wrapping_shr((b & 0x3f) as u32)) as i64,
                    _ => return None,
                };
                Some(IntConstant { kind: "J", value })
            } else {
                let a = left.value as i32;
                let b = right.value as i32;
                let value = match binary.op.op {
                    BinOp::Add => a.wrapping_add(b),
                    BinOp::Sub => a.wrapping_sub(b),
                    BinOp::Mul => a.wrapping_mul(b),
                    BinOp::Div => {
                        if b == 0 {
                            return None;
                        }
                        a.wrapping_div(b)
                    }
                    BinOp::Rem => {
                        if b == 0 {
                            return None;
                        }
                        a.wrapping_rem(b)
                    }
                    BinOp::And => a & b,
                    BinOp::Or => a | b,
                    BinOp::Xor => a ^ b,
                    BinOp::LShift => a.wrapping_shl((b & 0x1f) as u32),
                    BinOp::RShift => a.wrapping_shr((b & 0x1f) as u32),
                    BinOp::URShift => ((a as u32).wrapping_shr((b & 0x1f) as u32)) as i32,
                    _ => return None,
                };
                Some(IntConstant {
                    kind: "I",
                    value: i64::from(value),
                })
            }
        }
        _ => None,
    }
}

fn class_cp_name(desc: &str) -> String {
    if desc.starts_with('[') {
        desc.to_owned()
    } else {
        desc_internal(desc)
    }
}

fn array_load_opcode(element: &str) -> u8 {
    match element.as_bytes().first() {
        Some(b'Z') | Some(b'B') => BALOAD,
        Some(b'C') => CALOAD,
        Some(b'S') => SALOAD,
        Some(b'I') => IALOAD,
        Some(b'J') => LALOAD,
        Some(b'F') => FALOAD,
        Some(b'D') => DALOAD,
        _ => AALOAD,
    }
}

fn array_store_opcode(element: &str) -> u8 {
    match element.as_bytes().first() {
        Some(b'Z') | Some(b'B') => BASTORE,
        Some(b'C') => CASTORE,
        Some(b'S') => SASTORE,
        Some(b'I') => IASTORE,
        Some(b'J') => LASTORE,
        Some(b'F') => FASTORE,
        Some(b'D') => DASTORE,
        _ => AASTORE,
    }
}

fn primitive_array_type(component: &str) -> Option<u8> {
    match component {
        "Z" => Some(4),
        "C" => Some(5),
        "F" => Some(6),
        "D" => Some(7),
        "B" => Some(8),
        "S" => Some(9),
        "I" => Some(10),
        "J" => Some(11),
        _ => None,
    }
}

fn emit_new_array_prefix_raw(code: &mut CodeBuilder, array_desc: &str) -> Result<(), String> {
    let component = array_desc
        .strip_prefix('[')
        .ok_or_else(|| "not an array type".to_owned())?;
    if let Some(atype) = primitive_array_type(component) {
        code.newarray(atype);
    } else if component.starts_with('[') {
        code.class_ref(ANEWARRAY, component);
    } else {
        code.class_ref(ANEWARRAY, &desc_internal(component));
    }
    Ok(())
}

fn branch_int_compare(op: &BinOp) -> u8 {
    match op {
        BinOp::Lt => IF_ICMPLT,
        BinOp::Gt => IF_ICMPGT,
        BinOp::Le => IF_ICMPLE,
        _ => IF_ICMPGE,
    }
}

fn assign_target_to_expr(target: &AssignTarget) -> Result<Expr, String> {
    Ok(match target {
        AssignTarget::Ident(ident) => Expr::Ident(ident.clone()),
        AssignTarget::FieldAccess(access) => Expr::FieldAccess(access.clone()),
        AssignTarget::ArrayAccess(access) => Expr::ArrayAccess(access.clone()),
    })
}

fn assign_op_to_bin(op: &AssignOp) -> Result<BinOp, String> {
    Ok(match op {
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
        AssignOp::Assign => return Err("not a compound assignment".to_owned()),
    })
}

fn expr_to_assign_target(expr: &Expr) -> Result<AssignTarget, String> {
    match expr {
        Expr::Ident(ident) => Ok(AssignTarget::Ident(ident.clone())),
        Expr::FieldAccess(access) => Ok(AssignTarget::FieldAccess(access.clone())),
        Expr::ArrayAccess(access) => Ok(AssignTarget::ArrayAccess(access.clone())),
        _ => Err("unsupported increment or decrement target".to_owned()),
    }
}

fn lambda_param_names(lambda: &LambdaExpr) -> Result<Vec<Option<java_lang::Ident>>, String> {
    Ok(match &lambda.params {
        LambdaParams::Single(name) => vec![param_name(name)?],
        LambdaParams::IdentList { idents, .. } => idents
            .iter()
            .map(param_name)
            .collect::<Result<Vec<_>, _>>()?,
        LambdaParams::List { params, .. } => params
            .iter()
            .map(|param| param_name(&param.name))
            .collect::<Result<Vec<_>, _>>()?,
    })
}

fn param_name(name: &LambdaParamName) -> Result<Option<java_lang::Ident>, String> {
    Ok(match name {
        LambdaParamName::Named(ident) => Some(ident.clone()),
        LambdaParamName::Unnamed(_) => None,
    })
}

fn lambda_param_declared_type(lambda: &LambdaExpr, index: usize) -> Option<Type> {
    match &lambda.params {
        LambdaParams::List { params, .. } => params.get(index).map(|param| param.ty.clone()),
        _ => None,
    }
}

fn method_ref_receiver_expr(method_ref: &MethodRefExpr) -> Result<Expr, String> {
    match &method_ref.target {
        MethodRefTarget::Expr(expr) => Ok((**expr).clone()),
        MethodRefTarget::Type(path) => {
            let mut segments = path.segments.iter();
            let Some(first) = segments.next() else {
                return Err("empty method reference target".to_owned());
            };
            let mut expr = Expr::Ident(first.ident.clone());
            for segment in segments {
                expr = Expr::FieldAccess(java_lang::ast::FieldAccessExpr {
                    target: Box::new(expr),
                    dot_span: segment.ident.span(),
                    field: segment.ident.clone(),
                });
            }
            Ok(expr)
        }
        _ => Err("this method reference target is not supported".to_owned()),
    }
}

fn is_long_desc(desc: &str) -> bool {
    desc == "J" || desc == "Ljava/lang/Long;"
}

fn lub_desc(a: &str, b: &str) -> String {
    if a == b {
        return a.to_owned();
    }
    if a.is_empty() {
        return b.to_owned();
    }
    if b.is_empty() {
        return a.to_owned();
    }
    if is_primitive_desc(a) || is_primitive_desc(b) {
        return promote_desc(a, b);
    }
    if a.starts_with('[') || b.starts_with('[') {
        return "Ljava/lang/Object;".to_owned();
    }
    "Ljava/lang/Object;".to_owned()
}

fn receiver_has_anonymous_class(expr: &Expr) -> bool {
    match expr {
        Expr::Paren { expr, .. } => receiver_has_anonymous_class(expr),
        Expr::NewClass(new_class) => new_class.body.is_some(),
        _ => false,
    }
}
