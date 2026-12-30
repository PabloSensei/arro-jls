//! One DAP session: the DAP reader/writer, the JDWP connection and the state of the
//! debuggee (threads, frames, breakpoints, variables).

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
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::BufReader;
use std::net::TcpStream;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};

use super::evaluate::format_value;
use super::protocol::{
    Builder, Cursor, IdSizes, JdwpWriter, Location, Value as JValue, jdwp_error_text,
    jdwp_handshake, read_dap_frame, read_jdwp_packet, write_dap_frame,
};
use super::sources::{ProjectInfo, class_name_of_signature, package_of_signature, same_path};
mod breakpoints;
mod connection;
mod reload;
mod stepping;
mod variables;

pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(10);
pub const EVAL_CALL_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone, Debug)]
pub struct SessionConfig {
    pub root: Option<PathBuf>,
    pub project: Option<String>,
}

pub enum Incoming {
    Dap(Value),
    DapClosed,
    Packet(Vec<u8>),
    JdwpClosed,
}

/// Starts the reader and session threads for one accepted DAP client.
pub fn spawn(stream: TcpStream, config: SessionConfig) -> std::io::Result<()> {
    crate::panic_guard::install_hook();
    let reader = stream.try_clone()?;
    let (sender, receiver) = channel();
    let reader_sender = sender.clone();
    std::thread::Builder::new()
        .name("arro-jls-dap-reader".to_owned())
        .spawn(move || dap_reader(reader, reader_sender))?;
    std::thread::Builder::new()
        .name("arro-jls-debug-session".to_owned())
        .stack_size(4 * 1024 * 1024)
        .spawn(move || {
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                let mut session = Session::new(stream, receiver, sender, config);
                session.run();
            }));
            if outcome.is_err() {
                // The hook already logged one line; the session thread is done.
            }
        })?;
    Ok(())
}

fn dap_reader(stream: TcpStream, sender: Sender<Incoming>) {
    let mut reader = BufReader::new(stream);
    loop {
        let frame = catch_unwind(AssertUnwindSafe(|| match read_dap_frame(&mut reader) {
            Ok(Some(body)) => serde_json::from_slice::<Value>(&body).ok(),
            Ok(None) | Err(_) => None,
        }));
        let Ok(Some(message)) = frame else {
            let _ = sender.send(Incoming::DapClosed);
            return;
        };
        if sender.send(Incoming::Dap(message)).is_err() {
            return;
        }
    }
}

fn jdwp_reader(mut stream: TcpStream, sender: Sender<Incoming>) {
    loop {
        let packet = catch_unwind(AssertUnwindSafe(|| read_jdwp_packet(&mut stream)));
        match packet {
            Ok(Ok(Some(packet))) => {
                if sender.send(Incoming::Packet(packet)).is_err() {
                    return;
                }
            }
            Ok(Ok(None)) | Ok(Err(_)) | Err(_) => {
                let _ = sender.send(Incoming::JdwpClosed);
                return;
            }
        }
    }
}

#[derive(Default, Clone)]
pub struct ClassInfo {
    pub id: u64,
    pub type_tag: u8,
    pub signature: String,
    pub package: String,
    pub mods: Option<u32>,
    pub source_file: Option<String>,
    pub source_loaded: bool,
    pub fields: Option<Vec<JdwpField>>,
    pub methods: Option<Vec<JdwpMethod>>,
    pub superclass: Option<Option<u64>>,
    pub interfaces: Option<Vec<u64>>,
    pub line_tables: HashMap<u64, Vec<(u64, i32)>>,
    pub variable_tables: HashMap<u64, Option<(i32, Vec<VarEntry>)>>,
}

#[derive(Clone, Debug)]
pub struct JdwpField {
    pub id: u64,
    pub name: String,
    pub signature: String,
    pub mods: u32,
}

impl JdwpField {
    pub fn is_static(&self) -> bool {
        self.mods & 0x0008 != 0
    }
    pub fn is_synthetic(&self) -> bool {
        self.mods & 0x1000 != 0 || self.name.starts_with('$')
    }
}

#[derive(Clone, Debug)]
pub struct JdwpMethod {
    pub id: u64,
    pub name: String,
    pub signature: String,
    pub mods: u32,
    pub params: Vec<String>,
    pub return_type: String,
}

impl JdwpMethod {
    pub fn is_static(&self) -> bool {
        self.mods & 0x0008 != 0
    }
}

#[derive(Clone, Debug)]
pub struct VarEntry {
    pub code_index: u64,
    pub name: String,
    pub signature: String,
    pub length: u64,
    pub slot: i32,
}

#[derive(Clone, Debug)]
pub struct FrameRef {
    pub dap_id: i64,
    pub thread_id: u64,
    pub frame_id: u64,
    pub depth: i32,
    pub class_id: u64,
    pub method_id: u64,
    pub index: u64,
    pub line: i32,
    pub method_name: String,
    pub class_name: String,
    pub source: Option<PathBuf>,
    pub source_ref: Option<i64>,
    pub is_static: bool,
}

#[derive(Clone, Debug)]
pub enum MutTarget {
    LocalSlot {
        slot: i32,
        signature: String,
    },
    Field {
        object: Option<u64>,
        class_id: u64,
        field_id: u64,
        signature: String,
    },
    ArrayElement {
        array_id: u64,
        index: i32,
    },
}

#[derive(Clone, Debug)]
pub struct VarItem {
    pub name: String,
    pub value: JValue,
    pub type_name: String,
    pub evaluate_name: Option<String>,
    pub presentation: Option<Value>,
    pub mutable: Option<MutTarget>,
    pub reference: Option<i64>,
}

#[derive(Clone)]
pub enum Handle {
    Scope {
        frame_id: i64,
        static_scope: bool,
        items: Option<Vec<VarItem>>,
    },
    Object {
        id: u64,
        type_id: Option<u64>,
        signature: Option<String>,
        items: Option<Vec<VarItem>>,
        primary: Vec<VarItem>,
    },
    Array {
        id: u64,
        signature: String,
        len: i32,
        items: Option<Vec<VarItem>>,
    },
}

#[derive(Clone)]
struct Breakpoint {
    id: i64,
    file: PathBuf,
    requested_line: u32,
    line: u32,
    condition: Option<String>,
    hit_condition: Option<String>,
    log_message: Option<String>,
    verified: bool,
    hit_count: u32,
    requests: Vec<i32>,
}

#[derive(Clone)]
#[allow(dead_code)]
struct FunctionBreakpoint {
    id: i64,
    class_name: String,
    method_name: String,
    condition: Option<String>,
    hit_condition: Option<String>,
    verified: bool,
    hit_count: u32,
    requests: Vec<i32>,
}

#[derive(Clone)]
struct DataBreakpoint {
    id: i64,
    class_name: String,
    field_name: String,
    condition: Option<String>,
    hit_condition: Option<String>,
    hit_count: u32,
    requests: Vec<i32>,
}

#[derive(Clone, Copy)]
enum RequestOwner {
    Breakpoint(i64),
    FunctionBreakpoint(i64),
    DataBreakpoint(i64),
    Exception,
    Step,
    RestartStep,
    ClassPrepare,
}

#[derive(Clone, Debug, Default)]
struct ExceptionStop {
    class_name: String,
    description: String,
    message: Option<String>,
    stack: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum StepMode {
    Next,
    In,
    Out,
}

pub struct Session {
    pub(crate) dap_out: TcpStream,
    dap_seq: i64,
    incoming: Receiver<Incoming>,
    incoming_sender: Sender<Incoming>,
    backlog_dap: VecDeque<Value>,
    pending_packets: VecDeque<Vec<u8>>,
    dap_closed: bool,
    jdwp_closed: bool,
    finished: bool,

    pub(crate) project: ProjectInfo,
    pub(crate) writer: Option<JdwpWriter>,
    pub(crate) sizes: IdSizes,
    pub(crate) vm_suspended: bool,
    initialized_sent: bool,
    configured: bool,
    can_redefine: bool,
    can_pop_frames: bool,

    pub(crate) classes: HashMap<u64, ClassInfo>,
    pub(crate) class_ids: HashMap<String, Vec<u64>>,
    pub(crate) object_types: HashMap<u64, (u8, u64)>,
    pub(crate) threads: HashMap<u64, String>,
    pub(crate) thread_order: Vec<u64>,

    breakpoints: Vec<Breakpoint>,
    function_breakpoints: Vec<FunctionBreakpoint>,
    data_breakpoints: Vec<DataBreakpoint>,
    request_owner: HashMap<i32, RequestOwner>,
    class_prepare_request: Option<i32>,
    prepare_requests: Vec<i32>,
    exception_requests: Vec<i32>,
    exception_filters: HashSet<String>,
    step_request: Option<i32>,
    pending_step: Option<(StepMode, u64, Option<String>)>,
    restart_breakpoint: Option<i32>,
    next_bp_id: i64,

    pub(crate) frames: HashMap<i64, FrameRef>,
    frames_by_key: HashMap<(u64, u64), i64>,
    next_frame_id: i64,
    pub(crate) current_thread: Option<u64>,
    pub(crate) selected_frame: Option<i64>,
    pub(crate) handles: HashMap<i64, Handle>,
    pub(crate) handles_by_object: HashMap<u64, i64>,
    next_handle_id: i64,
    pinned_objects: HashSet<u64>,
    pub(crate) last_return_value: Option<(JValue, String)>,
    pub(crate) lambda_cache: crate::debug::evaluate::LambdaCache,
    pub(crate) oracle_cache: crate::debug::oracle::OracleCache,
    pub(crate) eval_context_cache:
        HashMap<PathBuf, (u128, u64, crate::debug::evaluate::EvalContext)>,
    pub(crate) eval_parse_cache: HashMap<
        String,
        (
            Option<java_lang::ast::Expr>,
            Option<Vec<java_lang::ast::Stmt>>,
        ),
    >,
    pub(crate) frames_dirty: bool,
    pub(crate) name_resolution_cache: HashMap<(u64, String), Option<u64>>,
    pub(crate) hex_values: bool,

    last_exception: ExceptionStop,
    last_redefined: SystemTime,
    pub(crate) step_targets: HashMap<i64, String>,
    pub(crate) eval_depth: usize,
    pub(crate) suppress_events: bool,
    show_static_variables: bool,
    step_filters: StepFilters,
    default_step_filters: StepFilters,
    source_refs: HashMap<i64, String>,
    source_refs_by_class: HashMap<u64, i64>,
    next_source_ref: i64,
}

#[derive(Clone, Debug, Default)]
struct StepFilters {
    skip_classes: Vec<String>,
    skip_synthetics: bool,
    skip_constructors: bool,
    skip_static_initializers: bool,
    just_my_code: bool,
}

impl Session {
    fn new(
        dap_out: TcpStream,
        incoming: Receiver<Incoming>,
        incoming_sender: Sender<Incoming>,
        config: SessionConfig,
    ) -> Self {
        let mut project = ProjectInfo::detect(config.root);
        if let Some(name) = config.project {
            let _ = name;
        }
        if let Some(root) = &project.root {
            // The project layout is already discovered; keep the root for missing folders.
            let _ = root;
        }
        project.outputs = project.current_outputs();
        Self {
            dap_out,
            dap_seq: 1,
            incoming,
            incoming_sender,
            backlog_dap: VecDeque::new(),
            pending_packets: VecDeque::new(),
            dap_closed: false,
            jdwp_closed: false,
            finished: false,
            project,
            writer: None,
            sizes: IdSizes::default(),
            vm_suspended: false,
            initialized_sent: false,
            configured: false,
            can_redefine: false,
            can_pop_frames: false,
            classes: HashMap::new(),
            class_ids: HashMap::new(),
            object_types: HashMap::new(),
            threads: HashMap::new(),
            thread_order: Vec::new(),
            breakpoints: Vec::new(),
            function_breakpoints: Vec::new(),
            data_breakpoints: Vec::new(),
            request_owner: HashMap::new(),
            class_prepare_request: None,
            prepare_requests: Vec::new(),
            exception_requests: Vec::new(),
            exception_filters: HashSet::new(),
            step_request: None,
            pending_step: None,
            restart_breakpoint: None,
            next_bp_id: 1,
            frames: HashMap::new(),
            frames_by_key: HashMap::new(),
            next_frame_id: 1,
            current_thread: None,
            selected_frame: None,
            handles: HashMap::new(),
            handles_by_object: HashMap::new(),
            next_handle_id: 1,
            pinned_objects: HashSet::new(),
            last_return_value: None,
            lambda_cache: crate::debug::evaluate::LambdaCache::default(),
            oracle_cache: crate::debug::oracle::OracleCache::default(),
            eval_context_cache: HashMap::new(),
            eval_parse_cache: HashMap::new(),
            frames_dirty: false,
            name_resolution_cache: HashMap::new(),
            hex_values: false,
            last_exception: ExceptionStop::default(),
            last_redefined: SystemTime::now(),
            step_targets: HashMap::new(),
            eval_depth: 0,
            suppress_events: false,
            show_static_variables: false,
            step_filters: StepFilters::default(),
            default_step_filters: StepFilters::default(),
            source_refs: HashMap::new(),
            source_refs_by_class: HashMap::new(),
            next_source_ref: 1,
        }
    }

    // ------------------------------------------------------------------
    // DAP output
    // ------------------------------------------------------------------

    fn send_dap(&mut self, mut message: Value) {
        if let Some(seq) = message.get_mut("seq") {
            *seq = json!(self.dap_seq);
        }
        self.dap_seq += 1;
        let Ok(body) = serde_json::to_vec(&message) else {
            return;
        };
        if write_dap_frame(&mut self.dap_out, &body).is_err() {
            self.dap_closed = true;
        }
    }

    fn respond_ok(&mut self, request_seq: i64, command: &str, body: Value) {
        let message = json!({
            "seq": self.dap_seq,
            "type": "response",
            "request_seq": request_seq,
            "success": true,
            "command": command,
            "body": body,
        });
        self.send_dap(message);
    }

    fn respond_error(&mut self, request_seq: i64, command: &str, message: &str) {
        let value = json!({
            "seq": self.dap_seq,
            "type": "response",
            "request_seq": request_seq,
            "success": false,
            "command": command,
            "message": message,
        });
        self.send_dap(value);
    }

    fn event(&mut self, event: &str, body: Value) {
        let message = json!({
            "seq": self.dap_seq,
            "type": "event",
            "event": event,
            "body": body,
        });
        self.send_dap(message);
    }

    fn output(&mut self, category: &str, text: &str) {
        self.event("output", json!({"category": category, "output": text}));
    }

    // ------------------------------------------------------------------
    // Main loop
    // ------------------------------------------------------------------

    fn run(&mut self) {
        while !self.finished && !self.dap_closed {
            if let Some(request) = self.backlog_dap.pop_front() {
                self.handle_dap(request);
                continue;
            }
            if let Some(packet) = self.pending_packets.pop_front() {
                self.handle_jdwp_packet_guarded(&packet);
                continue;
            }
            if self.jdwp_closed {
                self.on_vm_gone();
                break;
            }
            match self.incoming.recv() {
                Ok(Incoming::Dap(message)) => self.handle_dap(message),
                Ok(Incoming::Packet(packet)) => self.handle_jdwp_packet_guarded(&packet),
                Ok(Incoming::DapClosed) => {
                    self.dap_closed = true;
                }
                Ok(Incoming::JdwpClosed) => {
                    self.jdwp_closed = true;
                }
                Err(std::sync::mpsc::RecvError) => break,
            }
        }
        self.cleanup();
    }

    fn reset_transient_state(&mut self) {
        self.eval_depth = 0;
        self.suppress_events = false;
        self.pending_step = None;
        self.step_request = None;
        self.frames_dirty = true;
        self.last_return_value = None;
        self.lambda_cache = crate::debug::evaluate::LambdaCache::default();
        self.oracle_cache = crate::debug::oracle::OracleCache::default();
        self.eval_context_cache.clear();
        self.eval_parse_cache.clear();
        self.name_resolution_cache.clear();
    }

    fn handle_dap(&mut self, message: Value) {
        let request_seq = message.get("seq").and_then(Value::as_i64).unwrap_or(0);
        let command = message
            .get("command")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let is_request = message.get("type").and_then(Value::as_str) == Some("request");
        let outcome = catch_unwind(AssertUnwindSafe(|| self.handle_dap_inner(message)));
        if outcome.is_err() {
            self.reset_transient_state();
            if is_request && let Some(command) = command {
                self.respond_error(request_seq, &command, "internal error");
            }
        }
    }

    fn handle_jdwp_packet_guarded(&mut self, packet: &[u8]) {
        let outcome = catch_unwind(AssertUnwindSafe(|| self.handle_jdwp_packet(packet)));
        if outcome.is_err() {
            self.reset_transient_state();
        }
    }

    fn cleanup(&mut self) {
        self.release_handles();
        if let Some(mut writer) = self.writer.take() {
            if self.vm_suspended && !self.jdwp_closed {
                let _ = self.send_raw(&mut writer, 1, 9, Vec::new());
            }
            writer.shutdown();
        }
    }

    fn on_vm_gone(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        if !self.dap_closed {
            self.event("terminated", json!({}));
        }
    }

    // ------------------------------------------------------------------
    // DAP requests
    // ------------------------------------------------------------------

    fn handle_dap_inner(&mut self, message: Value) {
        if message.get("type").and_then(Value::as_str) != Some("request") {
            return;
        }
        let request_seq = message.get("seq").and_then(Value::as_i64).unwrap_or(0);
        let Some(command) = message
            .get("command")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return;
        };
        if crate::panic_guard::test_hook_enabled() && command == "__arroTestPanic" {
            panic!("test debug request panic");
        }
        let arguments = message.get("arguments").cloned().unwrap_or(Value::Null);
        match command.as_str() {
            "initialize" => {
                let body = json!({
                    "supportsConfigurationDoneRequest": true,
                    "supportsFunctionBreakpoints": true,
                    "supportsConditionalBreakpoints": true,
                    "supportsHitConditionalBreakpoints": true,
                    "supportsEvaluateForHovers": true,
                    "supportsSetVariable": true,
                    "supportsRestartFrame": true,
                    "supportsExceptionInfoRequest": true,
                    "supportsDataBreakpoints": true,
                    "supportsLogPoints": true,
                    "supportsStepInTargetsRequest": true,
                    "supportsTerminateRequest": true,
                    "supportsCompletionsRequest": false,
                    "exceptionBreakpointFilters": [
                        {"filter": "caught", "label": "Caught Exceptions", "default": false},
                        {"filter": "uncaught", "label": "Uncaught Exceptions", "default": true}
                    ]
                });
                self.respond_ok(request_seq, &command, body);
            }
            "launch" => {
                self.respond_error(
                    request_seq,
                    &command,
                    "launch is not supported by arro-jls; start the JVM with -agentlib:jdwp and attach",
                );
            }
            "attach" => self.handle_attach(request_seq, &command, &arguments),
            "configurationDone" => {
                self.configured = true;
                self.respond_ok(request_seq, &command, json!({}));
                if self.writer.is_some() && !self.jdwp_closed {
                    let _ = self.call_string(1, 9, Vec::new());
                    self.vm_suspended = false;
                }
            }
            "disconnect" | "terminate" => {
                let terminate = arguments
                    .get("terminateDebuggee")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.respond_ok(request_seq, &command, json!({}));
                self.handle_disconnect(terminate);
            }
            "setBreakpoints" => self.handle_set_breakpoints(request_seq, &command, &arguments),
            "setFunctionBreakpoints" => {
                self.handle_set_function_breakpoints(request_seq, &command, &arguments)
            }
            "setDataBreakpoints" => {
                self.handle_set_data_breakpoints(request_seq, &command, &arguments)
            }
            "dataBreakpointInfo" => {
                self.handle_data_breakpoint_info(request_seq, &command, &arguments)
            }
            "setExceptionBreakpoints" => {
                self.handle_set_exception_breakpoints(request_seq, &command, &arguments)
            }
            "threads" => self.handle_threads(request_seq, &command),
            "stackTrace" => self.handle_stack_trace(request_seq, &command, &arguments),
            "scopes" => self.handle_scopes(request_seq, &command, &arguments),
            "variables" => self.handle_variables(request_seq, &command, &arguments),
            "setVariable" => self.handle_set_variable(request_seq, &command, &arguments),
            "evaluate" => self.handle_evaluate(request_seq, &command, &arguments),
            "continue" => self.handle_continue(request_seq, &command, &arguments),
            "pause" => self.handle_pause(request_seq, &command, &arguments),
            "next" => self.handle_step(request_seq, &command, &arguments, StepMode::Next),
            "stepIn" => self.handle_step(request_seq, &command, &arguments, StepMode::In),
            "stepOut" => self.handle_step(request_seq, &command, &arguments, StepMode::Out),
            "stepInTargets" => self.handle_step_in_targets(request_seq, &command, &arguments),
            "restartFrame" => self.handle_restart_frame(request_seq, &command, &arguments),
            "exceptionInfo" => self.handle_exception_info(request_seq, &command, &arguments),
            "redefineClasses" => self.handle_redefine_classes(request_seq, &command, &arguments),
            "completions" => {
                self.respond_ok(request_seq, &command, json!({"targets": []}));
            }
            "source" => self.handle_source(request_seq, &command, &arguments),
            _ => {
                self.respond_error(
                    request_seq,
                    &command,
                    &format!("unsupported request: {command}"),
                );
            }
        }
    }

    fn handle_attach(&mut self, request_seq: i64, command: &str, arguments: &Value) {
        if self.writer.is_some() {
            self.respond_error(request_seq, command, "already attached");
            return;
        }
        let host = arguments
            .get("hostName")
            .and_then(Value::as_str)
            .filter(|host| !host.trim().is_empty())
            .unwrap_or("127.0.0.1")
            .to_owned();
        let Some(port) = arguments
            .get("port")
            .and_then(Value::as_u64)
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port != 0)
        else {
            self.respond_error(request_seq, command, "attach needs a port");
            return;
        };
        if let Some(project) = arguments.get("projectName").and_then(Value::as_str) {
            self.project.project = Some(project.to_owned());
        }
        if let Some(show) = arguments
            .get("showStaticVariables")
            .and_then(Value::as_bool)
        {
            self.show_static_variables = show;
        }
        if let Some(hex) = arguments.get("showHex").and_then(Value::as_bool) {
            self.hex_values = hex;
        }
        if let Some(hex) = arguments
            .get("format")
            .and_then(|format| format.get("hex"))
            .and_then(Value::as_bool)
        {
            self.hex_values = hex;
        }
        self.step_filters = StepFilters::default();
        self.apply_step_filters(arguments);
        self.default_step_filters = self.step_filters.clone();
        if let Some(paths) = arguments.get("sourcePaths").and_then(Value::as_array) {
            let paths: Vec<String> = paths
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            self.project.add_source_paths(&paths);
        } else if let Some(paths) = arguments.get("sourcePaths").and_then(Value::as_str) {
            self.project.add_source_paths(&[paths.to_owned()]);
        }
        match self.connect_jdwp(&host, port) {
            Ok(()) => {
                self.last_redefined = SystemTime::now();
                self.respond_ok(request_seq, command, json!({}));
                if !self.initialized_sent {
                    self.initialized_sent = true;
                    self.event("initialized", json!({}));
                }
            }
            Err(message) => {
                self.respond_error(request_seq, command, &message);
            }
        }
    }

    fn handle_disconnect(&mut self, terminate: bool) {
        if self.writer.is_some() {
            if terminate {
                let mut builder = Builder::new(self.sizes);
                builder.i32(0);
                let data = builder.into_vec();
                if let Some(writer) = self.writer.as_mut() {
                    let id = writer.allocate_id();
                    let _ = writer.send_command(id, 1, 10, &data);
                }
            } else {
                if self.vm_suspended {
                    if let Some(writer) = self.writer.as_mut() {
                        let id = writer.allocate_id();
                        let _ = writer.send_command(id, 1, 9, &[]);
                    }
                    self.vm_suspended = false;
                }
                if let Some(writer) = self.writer.as_mut() {
                    let id = writer.allocate_id();
                    let _ = writer.send_command(id, 1, 6, &[]);
                }
            }
        }
        if let Some(writer) = self.writer.take() {
            writer.shutdown();
        }
        self.finished = true;
        if !self.dap_closed {
            self.event("terminated", json!({}));
        }
    }

    fn class_source_info(&mut self, class_id: u64) -> Option<(String, String, String, u8)> {
        if let Some(info) = self.classes.get(&class_id)
            && info.source_loaded
            && !info.signature.is_empty()
        {
            return Some((
                info.package.clone(),
                info.source_file.clone().unwrap_or_default(),
                info.signature.clone(),
                info.type_tag,
            ));
        }
        let signature = self.class_signature(class_id)?;
        let package = package_of_signature(&signature);
        // Deriving the file from the class name avoids a JDWP call per class and is
        // exact for every top-level class and every nested/anonymous class of a file
        // whose top-level type matches the file name.
        let body = signature
            .strip_prefix('L')
            .unwrap_or(&signature)
            .trim_end_matches(';');
        let simple = body.rsplit('/').next().unwrap_or(body);
        let outer = simple.split('$').next().unwrap_or(simple);
        let derived = format!("{outer}.java");
        let type_tag = self
            .classes
            .get(&class_id)
            .map(|info| info.type_tag)
            .unwrap_or(1);
        if type_tag != 3
            && !signature.starts_with('[')
            && !package.starts_with("java.")
            && !package.starts_with("javax.")
            && !package.starts_with("jdk.")
            && !package.starts_with("sun.")
            && self.project.source_file(&package, &derived).is_some()
        {
            if let Some(info) = self.classes.get_mut(&class_id) {
                info.signature = signature.clone();
                info.package = package.clone();
                info.source_file = Some(derived.clone());
                info.source_loaded = true;
                info.type_tag = type_tag;
            }
            return Some((package, derived, signature, type_tag));
        }
        if type_tag == 3 || signature.starts_with('[') {
            if let Some(info) = self.classes.get_mut(&class_id) {
                info.source_loaded = true;
                info.source_file = Some(String::new());
            }
            return Some((package, String::new(), signature, type_tag));
        }
        let source_file = self.fetch_source_file(class_id).unwrap_or_default();
        let type_tag = self
            .classes
            .get(&class_id)
            .map(|info| info.type_tag)
            .unwrap_or(1);
        if let Some(info) = self.classes.get_mut(&class_id) {
            info.signature = signature.clone();
            info.package = package.clone();
            info.source_file = Some(source_file.clone());
            info.source_loaded = true;
            info.type_tag = type_tag;
        }
        Some((package, source_file, signature, type_tag))
    }

    fn fetch_source_file(&mut self, class_id: u64) -> Option<String> {
        let mut builder = self.builder();
        builder.ref_type_id(class_id);
        let reply = self.call_string(2, 7, builder.into_vec()).ok()?;
        let mut cursor = Cursor::new(&reply, self.sizes);
        cursor.string().ok()
    }
}

pub enum JDWPFailure {
    Error(u16),
    Io(String),
    Closed,
}

struct ParsedReply {
    id: i32,
    error: u16,
    data: Vec<u8>,
}

fn parse_reply(packet: &[u8]) -> Option<ParsedReply> {
    if packet.len() < 11 {
        return None;
    }
    let flags = packet[8];
    if flags & 0x80 == 0 {
        return None;
    }
    let id = i32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    let error = u16::from_be_bytes([packet[9], packet[10]]);
    Some(ParsedReply {
        id,
        error,
        data: packet[11..].to_vec(),
    })
}

fn count_modifiers(modifiers: &[u8]) -> usize {
    // Modifiers are a sequence of (kind, data); the caller passes one modifier built
    // for a known kind, so one is the right answer here.
    if modifiers.is_empty() { 0 } else { 1 }
}

fn parse_member_name(name: &str) -> (String, String) {
    let trimmed = name.trim();
    if let Some((class, member)) = trimmed.split_once('#') {
        return (class.trim().to_owned(), member.trim().to_owned());
    }
    if let Some((class, member)) = trimmed.rsplit_once('.') {
        if !class.contains('/') {
            return (class.to_owned(), member.to_owned());
        }
    }
    (String::new(), String::new())
}

impl Session {
    pub(crate) fn source_for_class(&mut self, class_id: u64) -> Option<PathBuf> {
        let (package, source_file, signature, _) = self.class_source_info(class_id)?;
        if source_file.is_empty() {
            return None;
        }
        if let Some(path) = self.project.source_file(&package, &source_file) {
            return Some(path);
        }
        let class_name = class_name_of_signature(&signature);
        super::sources::extract_external_source(&class_name)
    }

    fn ensure_class_outline(&mut self, class_id: u64) -> Option<i64> {
        if let Some(id) = self.source_refs_by_class.get(&class_id) {
            return Some(*id);
        }
        let signature = self.class_signature(class_id)?;
        if signature.starts_with('[') {
            return None;
        }
        let class_name = class_name_of_signature(&signature);
        let package = package_of_signature(&signature);
        let simple = class_name
            .rsplit('.')
            .next()
            .unwrap_or(&class_name)
            .replace('$', ".");
        let mut text = format!("/* Arro class outline: {class_name} (source not available) */\n");
        if !package.is_empty() {
            text.push_str(&format!("package {package};\n\n"));
        }
        text.push_str(&format!("public class {simple} {{\n"));
        let fields = self.fields_of(class_id).unwrap_or_default();
        for field in fields.iter().filter(|field| !field.is_synthetic()) {
            text.push_str(&format!(
                "    {} {};\n",
                jvm_type_to_name(&field.signature),
                field.name
            ));
        }
        let methods = self.methods_of(class_id).unwrap_or_default();
        for method in methods
            .iter()
            .filter(|method| method.mods & 0x1000 == 0 && method.name != "<clinit>")
        {
            let name = if method.name == "<init>" {
                simple.rsplit('.').next().unwrap_or(&simple).to_owned()
            } else {
                method.name.clone()
            };
            let params = method
                .params
                .iter()
                .map(|param| jvm_type_to_name(param))
                .collect::<Vec<_>>()
                .join(", ");
            let returns = jvm_type_to_name(&method.return_type);
            if method.name == "<init>" {
                text.push_str(&format!("    {name}({params});\n"));
            } else {
                text.push_str(&format!("    {returns} {name}({params});\n"));
            }
        }
        text.push_str("}\n");
        let id = self.next_source_ref;
        self.next_source_ref += 1;
        self.source_refs.insert(id, text);
        self.source_refs_by_class.insert(class_id, id);
        Some(id)
    }

    fn handle_source(&mut self, request_seq: i64, command: &str, arguments: &Value) {
        if let Some(reference) = arguments
            .get("sourceReference")
            .and_then(Value::as_i64)
            .filter(|reference| *reference > 0)
        {
            if let Some(content) = self.source_refs.get(&reference).cloned() {
                self.respond_ok(
                    request_seq,
                    command,
                    json!({"content": content, "mimeType": "text/x-java"}),
                );
                return;
            }
            self.respond_error(request_seq, command, "unknown source reference");
            return;
        }
        if let Some(path) = arguments
            .get("source")
            .and_then(|source| source.get("path"))
            .and_then(Value::as_str)
        {
            match std::fs::read_to_string(path) {
                Ok(content) => {
                    self.respond_ok(
                        request_seq,
                        command,
                        json!({"content": content, "mimeType": "text/x-java"}),
                    );
                    return;
                }
                Err(error) => {
                    self.respond_error(request_seq, command, &error.to_string());
                    return;
                }
            }
        }
        self.respond_error(request_seq, command, "source is not available");
    }

    fn handle_threads(&mut self, request_seq: i64, command: &str) {
        let ids = self.fetch_threads();
        let threads: Vec<Value> = ids
            .iter()
            .map(|id| {
                let name = self
                    .threads
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| format!("Thread-{id}"));
                json!({"id": *id as i64, "name": name})
            })
            .collect();
        self.respond_ok(request_seq, command, json!({"threads": threads}));
    }

    fn handle_stack_trace(&mut self, request_seq: i64, command: &str, arguments: &Value) {
        let thread_id = arguments
            .get("threadId")
            .and_then(Value::as_i64)
            .map(|id| id as u64)
            .unwrap_or(0);
        let start = arguments
            .get("startFrame")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0) as i32;
        let mut levels = arguments.get("levels").and_then(Value::as_i64).unwrap_or(0);
        let total = {
            let mut builder = self.builder();
            builder.object_id(thread_id);
            match self.call_string(11, 7, builder.into_vec()) {
                Ok(reply) => {
                    let mut cursor = Cursor::new(&reply, self.sizes);
                    cursor.i32().unwrap_or(0).max(0)
                }
                Err(_) => 0,
            }
        };
        if levels <= 0 {
            levels = (total - start).max(0) as i64;
        }
        let frames = self
            .fetch_frames(thread_id, start, levels as i32)
            .unwrap_or_default();
        let stack_frames: Vec<Value> = frames
            .iter()
            .map(|frame| {
                let simple_class = frame
                    .class_name
                    .rsplit_once('.')
                    .map(|(_, name)| name.to_owned())
                    .unwrap_or_else(|| frame.class_name.clone());
                let params = self
                    .method_info(frame.class_id, frame.method_id)
                    .map(|method| {
                        method
                            .params
                            .iter()
                            .map(|param| jvm_type_to_name(param))
                            .collect::<Vec<_>>()
                            .join(",")
                    })
                    .unwrap_or_default();
                let mut entry = json!({
                    "id": frame.dap_id,
                    "name": format!("{simple_class}.{}({params})", frame.method_name),
                    "line": frame.line.max(1),
                    "column": 1,
                });
                if let Some(source) = &frame.source {
                    entry["source"] = json!({
                        "name": source.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default(),
                        "path": source.to_string_lossy().replace('\\', "/"),
                    });
                } else if let Some(reference) = frame.source_ref {
                    let simple = frame
                        .class_name
                        .rsplit('.')
                        .next()
                        .unwrap_or(&frame.class_name)
                        .to_owned();
                    entry["source"] = json!({
                        "name": format!("{simple}.class"),
                        "sourceReference": reference,
                    });
                }
                entry
            })
            .collect();
        if let Some(first) = frames.first() {
            self.selected_frame = Some(first.dap_id);
        }
        self.respond_ok(
            request_seq,
            command,
            json!({"stackFrames": stack_frames, "totalFrames": total}),
        );
    }

    fn handle_exception_info(&mut self, request_seq: i64, command: &str, _arguments: &Value) {
        let info = self.last_exception.clone();
        self.respond_ok(
            request_seq,
            command,
            json!({
                "exceptionId": info.class_name,
                "description": info.description,
                "breakMode": "always",
                "details": {
                    "message": info.message,
                    "typeName": info.class_name,
                    "fullTypeName": info.class_name,
                    "stackTrace": info.stack,
                }
            }),
        );
    }

    // ------------------------------------------------------------------
    // JDWP event handling
    // ------------------------------------------------------------------

    fn handle_jdwp_packet(&mut self, packet: &[u8]) {
        if packet.len() < 11 {
            return;
        }
        let flags = packet[8];
        if flags & 0x80 != 0 {
            // A stale reply from a call that timed out; nobody waits for it.
            return;
        }
        let command_set = packet[9];
        let command = packet[10];
        if command_set == 64 && command == 100 {
            self.handle_composite_event(&packet[11..]);
        }
    }

    fn handle_composite_event(&mut self, data: &[u8]) {
        let mut cursor = Cursor::new(data, self.sizes);
        let Ok(suspend_policy) = cursor.u8() else {
            return;
        };
        let Ok(count) = cursor.i32() else {
            return;
        };
        if suspend_policy == 1 || suspend_policy == 2 {
            self.vm_suspended = true;
        }
        let mut resume_needed = false;
        let mut stopped = false;
        for _ in 0..count.clamp(0, 1000) {
            let Ok(kind) = cursor.u8() else { break };
            let Ok(request_id) = cursor.i32() else { break };
            match kind {
                8 => {
                    // ClassPrepare: thread, typeTag, typeID, signature, status
                    let Ok(_thread) = cursor.object_id() else {
                        break;
                    };
                    let Ok(type_tag) = cursor.u8() else { break };
                    let Ok(type_id) = cursor.ref_type_id() else {
                        break;
                    };
                    let Ok(signature) = cursor.string() else {
                        break;
                    };
                    let _status = cursor.i32().unwrap_or(0);
                    self.remember_class(type_id, type_tag, signature.clone());
                    let resolved = self.resolve_pending_breakpoints_for_class(type_id);
                    if !resolved.is_empty() {
                        for id in resolved {
                            self.send_breakpoint_event(id);
                        }
                        self.rebuild_prepare_requests();
                    }
                    self.resolve_function_breakpoints_for_class(type_id);
                    resume_needed = true;
                }
                2 | 1 | 40 | 20 | 21 => {
                    // Breakpoint, SingleStep, MethodEntry, FieldAccess, FieldModification
                    let Ok(thread_id) = cursor.object_id() else {
                        break;
                    };
                    let Ok(location) = cursor.location() else {
                        break;
                    };
                    let mut extra_value = None;
                    let mut field_id = 0u64;
                    let mut object_id = 0u64;
                    if kind == 20 || kind == 21 {
                        let Ok(_ref_tag) = cursor.u8() else { break };
                        let Ok(_type_id) = cursor.ref_type_id() else {
                            break;
                        };
                        let Ok(fid) = cursor.field_id() else { break };
                        let Ok(obj) = cursor.object_id() else { break };
                        field_id = fid;
                        object_id = obj;
                        if kind == 21 {
                            if let Ok(value) = cursor.tagged_value() {
                                extra_value = Some(value);
                            }
                        }
                    }
                    if kind == 1 {
                        // Pending step decision
                        let outcome = self.handle_step_event(request_id, thread_id, &location);
                        match outcome {
                            StopOutcome::Stop => {
                                stopped = true;
                            }
                            StopOutcome::Resume => resume_needed = true,
                            StopOutcome::ResumeAndStep => {
                                // Continue stepping for a smart step target or a filtered frame.
                                if let Some((mode, thread, target)) = self.pending_step.clone() {
                                    self.install_step_request(thread, mode, target);
                                }
                                resume_needed = true;
                            }
                        }
                    } else if kind == 2 {
                        match self.request_owner.get(&request_id).copied() {
                            Some(RequestOwner::Breakpoint(_)) => {
                                let outcome =
                                    self.handle_breakpoint_event(request_id, thread_id, &location);
                                match outcome {
                                    StopOutcome::Stop => stopped = true,
                                    StopOutcome::Resume | StopOutcome::ResumeAndStep => {
                                        resume_needed = true;
                                    }
                                }
                            }
                            Some(RequestOwner::RestartStep) => {
                                if let Some(req) = self.restart_breakpoint.take() {
                                    self.request_owner.remove(&req);
                                    self.clear_event_request(2, req);
                                }
                                self.restart_breakpoint = None;
                                self.current_thread = Some(thread_id);
                                self.selected_frame = None;
                                self.reset_stop_caches();
                                self.send_stopped(
                                    "restartframe",
                                    thread_id,
                                    Some("Restarted frame"),
                                );
                                stopped = true;
                            }
                            _ => {}
                        }
                    } else if kind == 40 {
                        let outcome =
                            self.handle_method_entry_event(request_id, thread_id, &location);
                        match outcome {
                            StopOutcome::Stop => stopped = true,
                            StopOutcome::Resume | StopOutcome::ResumeAndStep => {
                                resume_needed = true
                            }
                        }
                    } else {
                        let outcome = self.handle_data_event(
                            request_id,
                            thread_id,
                            field_id,
                            object_id,
                            extra_value,
                        );
                        match outcome {
                            StopOutcome::Stop => stopped = true,
                            StopOutcome::Resume | StopOutcome::ResumeAndStep => {
                                resume_needed = true
                            }
                        }
                    }
                }
                4 => {
                    // Exception: thread, location, exception object, catch location
                    let Ok(thread_id) = cursor.object_id() else {
                        break;
                    };
                    let Ok(_location) = cursor.location() else {
                        break;
                    };
                    let Ok(exception) = cursor.tagged_value() else {
                        break;
                    };
                    let Ok(_catch_location) = cursor.location() else {
                        break;
                    };
                    if matches!(
                        self.request_owner.get(&request_id),
                        Some(RequestOwner::Exception)
                    ) {
                        self.current_thread = Some(thread_id);
                        self.reset_stop_caches();
                        let exception_id = exception.object_id().unwrap_or(0);
                        let signature = self
                            .object_signature(exception_id)
                            .unwrap_or_else(|| "Ljava/lang/Throwable;".to_owned());
                        let class_name = class_name_of_signature(&signature);
                        let message = if exception_id != 0 {
                            self.exception_message(exception_id)
                        } else {
                            None
                        };
                        let stack = self.format_stack_text(thread_id);
                        self.last_exception = ExceptionStop {
                            class_name: class_name.clone(),
                            description: message
                                .clone()
                                .unwrap_or_else(|| format!("{class_name} was thrown")),
                            message,
                            stack,
                        };
                        self.pin_object(exception_id);
                        self.send_stopped(
                            "exception",
                            thread_id,
                            Some(&format!(
                                "Exception thrown: {}",
                                self.last_exception.description
                            )),
                        );
                        stopped = true;
                    }
                }
                90 => {
                    // VMStart
                    let _ = cursor.object_id();
                }
                99 => {
                    // VMDeath
                    self.finished = true;
                    self.event("exited", json!({"exitCode": 0}));
                    self.event("terminated", json!({}));
                    stopped = true;
                }
                _ => {
                    // Unknown event with unknown size cannot be skipped safely.
                    break;
                }
            }
        }
        if !stopped && resume_needed && self.writer.is_some() && !self.jdwp_closed {
            let _ = self.call_string(1, 9, Vec::new());
            self.vm_suspended = false;
        }
    }

    fn location_line(&mut self, location: &Location) -> Option<i32> {
        let table = self.line_table(location.class_id, location.method_id)?;
        Some(Self::line_for_index(&table, location.index))
    }

    fn format_stack_text(&mut self, thread_id: u64) -> String {
        let frames = self.fetch_frames(thread_id, 0, 20).unwrap_or_default();
        let mut text = String::new();
        for frame in frames {
            let place = frame
                .source
                .as_ref()
                .and_then(|source| source.file_name())
                .map(|name| format!("{}:{}", name.to_string_lossy(), frame.line))
                .unwrap_or_else(|| "Unknown Source".to_owned());
            text.push_str(&format!(
                "at {}.{}({})\n",
                frame.class_name, frame.method_name, place
            ));
        }
        text
    }

    // ------------------------------------------------------------------
    // Evaluation and hot swap
    // ------------------------------------------------------------------

    fn handle_evaluate(&mut self, request_seq: i64, command: &str, arguments: &Value) {
        let expression = arguments
            .get("expression")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let frame_id = arguments
            .get("frameId")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let frame = if frame_id != 0 {
            self.frames.get(&frame_id).cloned()
        } else {
            self.selected_frame
                .and_then(|id| self.frames.get(&id).cloned())
        };
        let Some(mut frame) = frame else {
            self.respond_error(request_seq, command, "no frame to evaluate in");
            return;
        };
        self.ensure_frame_current(&mut frame);
        let request_hex = arguments
            .get("format")
            .and_then(|format| format.get("hex"))
            .and_then(Value::as_bool);
        let previous_hex = self.hex_values;
        if let Some(hex) = request_hex {
            self.hex_values = hex;
        }
        match self.evaluate_text(frame.thread_id, &frame, expression) {
            Ok(value) => {
                let (text, type_name) = format_value(self, &value, None);
                self.hex_values = previous_hex;
                let reference = self.handle_for_value(&value).unwrap_or(0);
                self.respond_ok(
                    request_seq,
                    command,
                    json!({
                        "result": text,
                        "type": type_name,
                        "variablesReference": reference,
                    }),
                );
            }
            Err(error) => {
                self.hex_values = previous_hex;
                self.respond_error(request_seq, command, &error);
            }
        }
    }
}

#[derive(Clone, Copy)]
pub enum InvokeTarget {
    Object { object_id: u64, class_id: u64 },
    Class { class_id: u64, tag: u8 },
}

enum StopOutcome {
    Stop,
    Resume,
    ResumeAndStep,
}

fn parse_method_descriptor(descriptor: &str) -> (Vec<String>, String) {
    let mut params = Vec::new();
    let bytes = descriptor.as_bytes();
    let mut i = 0;
    if bytes.first() == Some(&b'(') {
        i = 1;
    }
    while i < bytes.len() && bytes[i] != b')' {
        let start = i;
        while i < bytes.len() && bytes[i] == b'[' {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        match bytes[i] {
            b'L' => {
                while i < bytes.len() && bytes[i] != b';' {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            }
            _ => i += 1,
        }
        if i <= bytes.len() {
            params.push(descriptor[start..i].to_owned());
        }
    }
    if i < bytes.len() && bytes[i] == b')' {
        i += 1;
    }
    let return_type = descriptor.get(i..).unwrap_or("V").to_owned();
    (params, return_type)
}

pub fn jvm_type_to_name(descriptor: &str) -> String {
    let descriptor = descriptor.trim();
    let array_dims = descriptor.bytes().take_while(|byte| *byte == b'[').count();
    let base = &descriptor[array_dims..];
    let mut name = match base {
        "B" => "byte".to_owned(),
        "C" => "char".to_owned(),
        "D" => "double".to_owned(),
        "F" => "float".to_owned(),
        "I" => "int".to_owned(),
        "J" => "long".to_owned(),
        "S" => "short".to_owned(),
        "Z" => "boolean".to_owned(),
        "V" => "void".to_owned(),
        other if other.starts_with('L') && other.ends_with(';') => {
            let full = other[1..other.len() - 1].replace('/', ".");
            match full.rsplit_once('.') {
                Some((_, simple)) => simple.to_owned(),
                None => full,
            }
        }
        other => other.to_owned(),
    };
    for _ in 0..array_dims {
        name.push_str("[]");
    }
    name
}

pub fn descriptor_tag(descriptor: &str) -> u8 {
    match descriptor.as_bytes().first().copied() {
        Some(b'B') => b'B',
        Some(b'C') => b'C',
        Some(b'D') => b'D',
        Some(b'F') => b'F',
        Some(b'I') => b'I',
        Some(b'J') => b'J',
        Some(b'S') => b'S',
        Some(b'Z') => b'Z',
        _ => {
            if descriptor.starts_with('[') {
                b'['
            } else {
                b'L'
            }
        }
    }
}

fn coerce_for_send(tag: u8, value: &JValue) -> Option<JValue> {
    match tag {
        b'Z' => Some(JValue::Bool(value.bool_of()?)),
        b'B' => Some(JValue::Byte(value.as_i64()? as i8)),
        b'C' => Some(JValue::Char(value.as_i64()? as u16)),
        b'S' => Some(JValue::Short(value.as_i64()? as i16)),
        b'I' => Some(JValue::Int(value.as_i64()? as i32)),
        b'J' => Some(JValue::Long(value.as_i64()?)),
        b'F' => Some(JValue::Float(value.as_f64()? as f32)),
        b'D' => Some(JValue::Double(value.as_f64()?)),
        b'L' | b'[' | b's' | b't' | b'g' | b'c' | b'l' => match value {
            JValue::Obj { tag, id } => Some(JValue::Obj { tag: *tag, id: *id }),
            JValue::Null => Some(JValue::Null),
            _ => None,
        },
        _ => None,
    }
}

fn class_signature_candidates(name: &str) -> Vec<String> {
    let trimmed = name.trim().trim_start_matches("L").trim_end_matches(';');
    if trimmed.starts_with('[') {
        return vec![trimmed.to_owned()];
    }
    let mut names = vec![trimmed.replace('.', "/")];
    if trimmed.contains('.') {
        // Try nested class encodings (`Outer.Inner` -> `Outer$Inner`, and progressively).
        let parts: Vec<&str> = trimmed.split('.').collect();
        for split in 1..parts.len() {
            let mut candidate = parts[..split].join("/");
            candidate.push('$');
            candidate.push_str(&parts[split..].join("$"));
            names.push(candidate);
        }
    } else if trimmed.contains('$') {
        // Already internal nested form.
    }
    names.into_iter().map(|name| format!("L{name};")).collect()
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

fn hit_condition_matches(condition: &str, hits: u32) -> bool {
    let text = condition.trim();
    if text.is_empty() {
        return true;
    }
    let (op, number) = if let Some(rest) = text.strip_prefix(">=") {
        (">=", rest)
    } else if let Some(rest) = text.strip_prefix("<=") {
        ("<=", rest)
    } else if let Some(rest) = text.strip_prefix("==") {
        ("==", rest)
    } else if let Some(rest) = text.strip_prefix("!=") {
        ("!=", rest)
    } else if let Some(rest) = text.strip_prefix('>') {
        (">", rest)
    } else if let Some(rest) = text.strip_prefix('<') {
        ("<", rest)
    } else if let Some(rest) = text.strip_prefix('=') {
        ("==", rest)
    } else if let Some(rest) = text.strip_prefix('%') {
        ("%", rest)
    } else {
        ("==", text)
    };
    let Ok(value) = number.trim().parse::<u32>() else {
        return false;
    };
    if value == 0 {
        return false;
    }
    match op {
        ">=" => hits >= value,
        "<=" => hits <= value,
        "==" => hits == value,
        "!=" => hits != value,
        ">" => hits > value,
        "<" => hits < value,
        "%" => hits % value == 0,
        _ => false,
    }
}

fn class_pattern_matches(pattern: &str, class_name: &str) -> bool {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return false;
    }
    let simple = class_name.rsplit('.').next().unwrap_or(class_name);
    glob_match(pattern, class_name) || glob_match(pattern, simple)
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut mark = 0usize;
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            p += 1;
            mark = t;
        } else if let Some(star_pos) = star {
            p = star_pos + 1;
            mark += 1;
            t = mark;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

/// The executable location closest to a requested source line inside one method.
/// A line outside the method's own line range is not adjusted into that method.
fn adjusted_breakpoint_line(lines: &[(u64, i32)], requested: i32) -> Option<(u64, i32)> {
    let min = lines
        .iter()
        .map(|(_, line)| *line)
        .filter(|line| *line > 0)
        .min()?;
    let max = lines
        .iter()
        .map(|(_, line)| *line)
        .filter(|line| *line > 0)
        .max()?;
    if requested < min || requested > max {
        return None;
    }
    let mut next: Option<(u64, i32)> = None;
    for (index, line) in lines {
        if *line <= 0 {
            continue;
        }
        if *line == requested {
            return Some((*index, *line));
        }
        if *line > requested && next.is_none_or(|(_, best)| *line < best) {
            next = Some((*index, *line));
        }
    }
    next
}

/// Class name patterns that catch the classes declared in a source file. All classes
/// of a file share its package and start with the name of a top-level type.
fn prepare_patterns_for_file(file: &std::path::Path) -> Vec<String> {
    let mut patterns = Vec::new();
    let text = std::fs::read_to_string(file).unwrap_or_default();
    let mut package = String::new();
    let mut names: Vec<String> = Vec::new();
    if let Some(parsed) = crate::resilient::parse_repaired(&text) {
        if let Some(pkg) = parsed.unit.package() {
            package = pkg
                .name
                .segments
                .iter()
                .map(|segment| segment.ident.name.as_str())
                .collect::<Vec<_>>()
                .join(".");
        }
        match &parsed.unit.kind {
            java_lang::ast::CompilationUnitKind::Ordinary { type_decls, .. } => {
                for decl in type_decls {
                    let name = match decl {
                        java_lang::ast::TypeDecl::Class(class) => Some(class.name.name.clone()),
                        java_lang::ast::TypeDecl::Interface(interface) => {
                            Some(interface.name.name.clone())
                        }
                        java_lang::ast::TypeDecl::Enum(enum_decl) => {
                            Some(enum_decl.name.name.clone())
                        }
                        java_lang::ast::TypeDecl::Record(record) => Some(record.name.name.clone()),
                        java_lang::ast::TypeDecl::AnnotationType(annotation) => {
                            Some(annotation.name.name.clone())
                        }
                        _ => None,
                    };
                    if let Some(name) = name {
                        names.push(name);
                    }
                }
            }
            java_lang::ast::CompilationUnitKind::Compact(_) => {
                if let Some(stem) = file.file_stem() {
                    names.push(stem.to_string_lossy().into_owned());
                }
            }
            _ => {}
        }
    }
    if names.is_empty() {
        if let Some(stem) = file.file_stem() {
            names.push(stem.to_string_lossy().into_owned());
        }
    }
    for name in names {
        if package.is_empty() {
            patterns.push(format!("{name}*"));
        } else {
            patterns.push(format!("{package}.{name}*"));
        }
    }
    patterns
}
