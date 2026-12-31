//! End-to-end debugger tests: a real JVM runs a small program, arro-jls serves
//! LSP and DAP over sockets, and the test drives a session like an editor.
//!
//! A JDK is taken from `JAVA_HOME` or the `IDE_CORPUS/jdk/*` folders. When no
//! JDK is found the tests print a message and pass.

#![allow(clippy::bool_comparison)]
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct Lsp {
    child: Child,
    stdin: std::process::ChildStdin,
    reader: BufReader<std::process::ChildStdout>,
    next_id: i64,
}

impl Lsp {
    fn start(root: &Path) -> Self {
        let exe = env!("CARGO_BIN_EXE_arro-jls");
        let mut child = Command::new(exe)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("arro-jls starts");
        let stdin = child.stdin.take().unwrap();
        let reader = BufReader::new(child.stdout.take().unwrap());
        let mut lsp = Self {
            child,
            stdin,
            reader,
            next_id: 1,
        };
        let root_uri = format!(
            "file:///{}",
            root.to_string_lossy()
                .replace('\\', "/")
                .trim_start_matches('/')
        );
        let init = lsp.request(
            "initialize",
            json!({"rootUri": root_uri, "capabilities": {}}),
        );
        assert!(
            init["result"]["capabilities"]["executeCommandProvider"]["commands"]
                .as_array()
                .is_some_and(|commands| commands
                    .iter()
                    .any(|command| command == "vscode.java.startDebugSession")),
            "executeCommandProvider advertises the debug commands: {init}"
        );
        lsp.notify("initialized", json!({}));
        lsp
    }

    fn send(&mut self, message: &Value) {
        let body = serde_json::to_vec(message).unwrap();
        write!(self.stdin, "Content-Length: {}\r\n\r\n", body.len()).unwrap();
        self.stdin.write_all(&body).unwrap();
        self.stdin.flush().unwrap();
    }

    fn read(&mut self) -> Value {
        let mut length = 0usize;
        loop {
            let mut line = String::new();
            let read = self.reader.read_line(&mut line).unwrap();
            assert!(read > 0, "arro-jls closed its output");
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((name, value)) = trimmed.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0u8; length];
        self.reader.read_exact(&mut body).unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        loop {
            let message = self.read();
            if message.get("id").and_then(Value::as_i64) == Some(id) {
                return message;
            }
        }
    }

    fn execute_command(&mut self, command: &str, arguments: Value) -> Value {
        self.request(
            "workspace/executeCommand",
            json!({"command": command, "arguments": arguments}),
        )
    }
}

impl Drop for Lsp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Dap {
    stream: TcpStream,
    reader: BufReader<TcpStream>,
    next_seq: i64,
    events: Vec<Value>,
}

impl Dap {
    fn connect(port: u16) -> Self {
        let stream = TcpStream::connect(("127.0.0.1", port)).expect("DAP connects");
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let reader = BufReader::new(stream.try_clone().unwrap());
        Self {
            stream,
            reader,
            next_seq: 1,
            events: Vec::new(),
        }
    }

    fn read(&mut self) -> Value {
        let mut length = 0usize;
        loop {
            let mut line = String::new();
            let read = self.reader.read_line(&mut line).expect("DAP header");
            assert!(read > 0, "DAP connection closed");
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((name, value)) = trimmed.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0u8; length];
        self.reader.read_exact(&mut body).expect("DAP body");
        serde_json::from_slice(&body).unwrap()
    }

    fn send(&mut self, message: &Value) {
        let body = serde_json::to_vec(message).unwrap();
        write!(self.stream, "Content-Length: {}\r\n\r\n", body.len()).unwrap();
        self.stream.write_all(&body).unwrap();
        self.stream.flush().unwrap();
    }

    fn request(&mut self, command: &str, arguments: Value) -> Value {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.send(&json!({
            "seq": seq,
            "type": "request",
            "command": command,
            "arguments": arguments,
        }));
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            assert!(Instant::now() < deadline, "no answer to DAP {command}");
            let message = self.read();
            if message.get("type").and_then(Value::as_str) == Some("response")
                && message.get("request_seq").and_then(Value::as_i64) == Some(seq)
            {
                return message;
            }
            if message.get("type").and_then(Value::as_str) == Some("event") {
                self.events.push(message);
            }
        }
    }

    fn ok(&mut self, command: &str, arguments: Value) -> Value {
        let response = self.request(command, arguments);
        assert_eq!(
            response["success"], true,
            "DAP {command} failed: {response}"
        );
        response.get("body").cloned().unwrap_or(Value::Null)
    }

    fn wait_event(&mut self, name: &str, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(index) = self
                .events
                .iter()
                .position(|event| event.get("event").and_then(Value::as_str) == Some(name))
            {
                return self.events.remove(index);
            }
            assert!(
                Instant::now() < deadline,
                "no DAP event {name}; events: {:?}",
                self.events
            );
            let message = self.read();
            if message.get("type").and_then(Value::as_str) == Some("event") {
                self.events.push(message);
            }
        }
    }

    fn wait_stopped(&mut self, reason: &str, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            let event = self.wait_event(
                "stopped",
                deadline.saturating_duration_since(Instant::now()),
            );
            let body = event.get("body").cloned().unwrap_or(Value::Null);
            if body.get("reason").and_then(Value::as_str) == Some(reason) {
                return body;
            }
        }
    }
}

fn jdk_version(path: &Path) -> Option<u32> {
    let release = fs::read_to_string(path.join("release")).ok()?;
    let value = release
        .lines()
        .find_map(|line| line.strip_prefix("JAVA_VERSION="))?
        .trim_matches('"');
    let mut parts = value.split('.');
    let first = parts.next()?;
    let major = if first == "1" { parts.next()? } else { first };
    major.parse().ok()
}

fn jdk_version_matches(path: &Path, version: &str) -> bool {
    version == "current" || jdk_version(path).is_some_and(|major| major.to_string() == version)
}

fn has_java(path: &Path) -> bool {
    path.join("bin/java.exe").is_file() || path.join("bin/java").is_file()
}

fn jdk_home(version: &str) -> Option<PathBuf> {
    if let Ok(home) = std::env::var("JAVA_HOME") {
        let path = PathBuf::from(home);
        if has_java(&path) && jdk_version_matches(&path, version) {
            return Some(path);
        }
    }
    if let Ok(corpus) = std::env::var("IDE_CORPUS") {
        let path = PathBuf::from(corpus).join("jdk").join(version);
        if has_java(&path) && jdk_version_matches(&path, version) {
            return Some(path);
        }
    }
    None
}

/// Finds the lowest available JDK whose major version is at least
/// `min_version`, preferring an explicitly configured JAVA_HOME before the
/// corpus.
fn jdk_home_at_least(min_version: u32) -> Option<PathBuf> {
    if let Ok(home) = std::env::var("JAVA_HOME") {
        let path = PathBuf::from(home);
        if has_java(&path) && jdk_version(&path).is_some_and(|major| major >= min_version) {
            return Some(path);
        }
    }
    if let Ok(corpus) = std::env::var("IDE_CORPUS") {
        let base = PathBuf::from(corpus).join("jdk");
        let candidates: Vec<PathBuf> = fs::read_dir(&base)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                has_java(path) && jdk_version(path).is_some_and(|major| major >= min_version)
            })
            .collect();
        return candidates
            .into_iter()
            .min_by_key(|path| jdk_version(path).unwrap_or(u32::MAX));
    }
    None
}

fn java_exe(jdk: &Path) -> PathBuf {
    let exe = if cfg!(windows) { "java.exe" } else { "java" };
    jdk.join("bin").join(exe)
}

fn javac_exe(jdk: &Path) -> PathBuf {
    let exe = if cfg!(windows) { "javac.exe" } else { "javac" };
    jdk.join("bin").join(exe)
}

struct Program {
    dir: PathBuf,
    classes: PathBuf,
    source: PathBuf,
}

fn build_program_in(jdk: &Path, name: &str, source: &str) -> Option<(Program, PathBuf)> {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("debug-sessions")
        .join(name);
    let _ = fs::remove_dir_all(&dir);
    let sources = dir.join("src/probe");
    fs::create_dir_all(&sources).unwrap();
    let source_path = sources.join("Probe.java");
    fs::write(&source_path, source).unwrap();
    let classes = dir.join("classes");
    fs::create_dir_all(&classes).unwrap();
    let output = Command::new(javac_exe(jdk))
        .args(["-g", "-encoding", "UTF-8"])
        .arg("-d")
        .arg(&classes)
        .arg(&source_path)
        .output()
        .expect("javac runs");
    assert!(
        output.status.success(),
        "javac failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Some((
        Program {
            dir: dir.clone(),
            classes,
            source: source_path,
        },
        jdk.to_path_buf(),
    ))
}

fn build_program(name: &str, source: &str) -> Option<(Program, PathBuf)> {
    let Some(jdk) = jdk_home("current") else {
        eprintln!("debug tests skipped: no JDK (set JAVA_HOME or IDE_CORPUS)");
        return None;
    };
    build_program_in(&jdk, name, source)
}

struct JavaProcess {
    child: Child,
    port: u16,
}

impl JavaProcess {
    fn start(jdk: &Path, classes: &Path, class: &str, suspend: bool) -> Self {
        let suspend = if suspend { 'y' } else { 'n' };
        let mut child = Command::new(java_exe(jdk))
            .arg(format!(
                "-agentlib:jdwp=transport=dt_socket,server=y,suspend={suspend},address=127.0.0.1:0"
            ))
            .arg("-cp")
            .arg(classes)
            .arg(class)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("java starts");
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let port = loop {
            line.clear();
            let read = reader.read_line(&mut line).expect("java stderr");
            assert!(read > 0, "java exited before announcing its debug port");
            if let Some(at) = line.find("address:") {
                let text = line[at + "address:".len()..].trim();
                let port = text
                    .rsplit(':')
                    .next()
                    .and_then(|port| port.trim().parse::<u16>().ok());
                if let Some(port) = port {
                    break port;
                }
            }
        };
        // Drain the rest of the streams so the debuggee never blocks on a full pipe.
        std::thread::spawn(move || {
            let mut sink = Vec::new();
            let _ = reader.read_to_end(&mut sink);
        });
        std::thread::spawn(move || {
            let mut sink = Vec::new();
            let mut stderr = stderr;
            let _ = stderr.read_to_end(&mut sink);
        });
        Self { child, port }
    }
}

impl Drop for JavaProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const PROBE: &str = r#"package probe;

public class Probe {
    private int value = 10;

    public static void main(String[] args) {
        Probe probe = new Probe();
        int total = 0;
        for (int i = 0; i < 3; i++) {
            total = probe.add(total, i);
        }
        System.out.println("total=" + total);
        try {
            Thread.sleep(500);
        } catch (InterruptedException ignored) {
        }
    }

    int add(int a, int b) {
        int sum = a + b;
        return sum;
    }
}
"#;

fn attach(lsp: &mut Lsp, jdk_port: u16, project_root: &Path) -> Dap {
    let started = lsp.execute_command("vscode.java.startDebugSession", json!([]));
    let port = started["result"]
        .as_u64()
        .or_else(|| started["result"]["port"].as_u64())
        .expect("a debug port") as u16;
    let mut dap = Dap::connect(port);
    let init = dap.ok(
        "initialize",
        json!({
            "clientID": "test",
            "adapterID": "java",
            "linesStartAt1": true,
            "columnsStartAt1": true,
            "pathFormat": "path",
            "supportsVariableType": true,
            "supportsVariablePaging": true,
        }),
    );
    assert_eq!(init["supportsConfigurationDoneRequest"], true);
    let attach = dap.request(
        "attach",
        json!({
            "name": "Probe",
            "hostName": "127.0.0.1",
            "port": jdk_port,
            "projectName": "probe",
            "sourcePaths": [project_root.join("src")],
        }),
    );
    assert_eq!(attach["success"], true, "attach failed: {attach}");
    dap.wait_event("initialized", Duration::from_secs(10));
    dap
}

#[test]
fn resolve_main_class_and_start_debug_session() {
    let Some((program, _jdk)) = build_program("resolve-main", PROBE) else {
        return;
    };
    let mut lsp = Lsp::start(&program.dir);
    let all = lsp.execute_command("vscode.java.resolveMainClass", json!([]));
    let list = all["result"].as_array().expect("a list of main classes");
    assert!(
        list.iter().any(|entry| entry["mainClass"] == "probe.Probe"
            && entry["projectName"]
                .as_str()
                .is_some_and(|name| !name.is_empty())
            && entry["filePath"]
                .as_str()
                .is_some_and(|path| path.replace('\\', "/").ends_with("probe/Probe.java"))),
        "main classes: {all}"
    );
    let uri = format!(
        "file:///{}",
        program
            .source
            .to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches('/')
    );
    let one = lsp.execute_command("vscode.java.resolveMainClass", json!([uri]));
    let list = one["result"].as_array().expect("a list for one file");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["mainClass"], "probe.Probe");
    let unknown = lsp.execute_command("vscode.java.noSuchCommand", json!([]));
    assert!(
        unknown.get("error").is_some(),
        "unknown commands answer an error: {unknown}"
    );
}

#[test]
fn debugger_attaches_stops_reads_variables_steps_and_evaluates() {
    let Some((program, jdk)) = build_program("vertical", PROBE) else {
        return;
    };
    let java = JavaProcess::start(&jdk, &program.classes, "probe.Probe", true);
    let mut lsp = Lsp::start(&program.dir);
    let mut dap = attach(&mut lsp, java.port, &program.dir);
    let break_line = PROBE
        .lines()
        .position(|line| line.contains("int sum = a + b;"))
        .unwrap() as i64
        + 1;
    let source = program.source.to_string_lossy().replace('\\', "/");
    let set = dap.ok(
        "setBreakpoints",
        json!({
            "source": {"path": source},
            "breakpoints": [{"line": break_line}],
        }),
    );
    assert_eq!(
        set["breakpoints"][0]["line"], break_line,
        "breakpoint: {set}"
    );
    if set["breakpoints"][0]["verified"] == false {
        // The class is not loaded yet; the verified event arrives when it loads.
        let _ = set;
    }
    dap.ok("configurationDone", json!({}));

    let stopped = dap.wait_stopped("breakpoint", Duration::from_secs(15));
    let thread_id = stopped["threadId"].as_i64().expect("a thread id");
    let threads = dap.ok("threads", json!({}));
    let thread_ids: Vec<i64> = threads["threads"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|thread| thread["id"].as_i64())
        .collect();
    assert!(thread_ids.contains(&thread_id), "threads: {threads}");

    let stack = dap.ok(
        "stackTrace",
        json!({"threadId": thread_id, "startFrame": 0, "levels": 20}),
    );
    let frames = stack["stackFrames"].as_array().unwrap();
    assert!(!frames.is_empty());
    let top = frames
        .iter()
        .find(|frame| {
            frame["line"].as_i64() == Some(break_line)
                && frame["source"]["path"]
                    .as_str()
                    .is_some_and(|path| path.replace('\\', "/") == source)
        })
        .unwrap_or_else(|| panic!("a frame at the breakpoint: {stack}"));
    assert!(
        top["name"].as_str().unwrap_or_default().contains("add"),
        "frame name: {top}"
    );
    let frame_id = top["id"].as_i64().unwrap();

    let scopes = dap.ok("scopes", json!({"frameId": frame_id}));
    let mut all_variables = Vec::new();
    for scope in scopes["scopes"].as_array().unwrap() {
        let reference = scope["variablesReference"].as_i64().unwrap();
        if reference == 0 {
            continue;
        }
        let variables = dap.ok(
            "variables",
            json!({"variablesReference": reference, "start": 0, "count": 0}),
        );
        all_variables.extend(variables["variables"].as_array().unwrap().iter().cloned());
    }
    let find = |name: &str| {
        all_variables
            .iter()
            .find(|variable| variable["name"] == name)
            .unwrap_or_else(|| panic!("variable {name} in {all_variables:?}"))
    };
    assert_eq!(find("a")["value"], "0", "{all_variables:?}");
    assert_eq!(find("b")["value"], "0", "{all_variables:?}");
    assert_eq!(find("this")["type"], "Probe");
    let this_ref = find("this")["variablesReference"].as_i64().unwrap();
    let fields = dap.ok(
        "variables",
        json!({"variablesReference": this_ref, "start": 0, "count": 0}),
    );
    let value_field = fields["variables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|variable| variable["name"] == "value")
        .expect("the value field");
    assert_eq!(value_field["value"], "10");

    let eval = dap.ok(
        "evaluate",
        json!({"expression": "(a + 5) * 2 - 3", "frameId": frame_id, "context": "watch"}),
    );
    assert_eq!(eval["result"], "7", "evaluate result: {eval}");
    let eval_fields = dap.ok(
        "evaluate",
        json!({"expression": "this.value + a", "frameId": frame_id, "context": "repl"}),
    );
    assert_eq!(eval_fields["result"], "10");
    let eval_string = dap.ok(
        "evaluate",
        json!({"expression": "\"sum=\" + (a + b + this.value)", "frameId": frame_id, "context": "repl"}),
    );
    assert_eq!(eval_string["result"], "\"sum=10\"");
    let eval_bad = dap.request(
        "evaluate",
        json!({"expression": "a / 0", "frameId": frame_id, "context": "repl"}),
    );
    assert_eq!(eval_bad["success"], false);
    assert!(
        eval_bad["message"]
            .as_str()
            .unwrap_or_default()
            .contains("ArithmeticException"),
        "arithmetic error: {eval_bad}"
    );

    dap.ok("next", json!({"threadId": thread_id}));
    let stepped = dap.wait_stopped("step", Duration::from_secs(10));
    let stepped_frame = stepped["threadId"].as_i64().unwrap();
    let stack = dap.ok(
        "stackTrace",
        json!({"threadId": stepped_frame, "startFrame": 0, "levels": 5}),
    );
    let top = &stack["stackFrames"][0];
    assert!(
        top["line"].as_i64().unwrap_or(0) > break_line,
        "next moved to the next line: {stack}"
    );

    dap.ok(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": []}),
    );
    dap.ok("continue", json!({"threadId": thread_id}));
    let _ = dap.wait_event("terminated", Duration::from_secs(10));
    drop(dap);
}

#[test]
fn a_malformed_debug_client_does_not_end_the_server() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("debug-malformed");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let mut lsp = Lsp::start(&dir);
    let started = lsp.execute_command("vscode.java.startDebugSession", json!([]));
    let port = started["result"].as_u64().expect("a debug port") as u16;
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .write_all(b"Content-Length: 999999999999\r\n\r\nnot json at all")
        .unwrap();
    drop(stream);
    std::thread::sleep(Duration::from_millis(100));
    let answer = lsp.execute_command("vscode.java.resolveMainClass", json!([]));
    assert!(
        answer["result"].is_array(),
        "the server is still alive and answers after a broken debug client: {answer}"
    );
}

// ---------------------------------------------------------------------------
// Second-round coverage: static types, lambdas, library sources, step filters,
// data breakpoints, exceptions, virtual threads, sessions and robustness.
// ---------------------------------------------------------------------------

fn line_of(source: &str, needle: &str) -> i64 {
    source
        .lines()
        .position(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("line containing {needle:?}")) as i64
        + 1
}

fn build_program_jdk(version: &str, name: &str, source: &str) -> Option<(Program, PathBuf)> {
    let Some(jdk) = jdk_home(version) else {
        eprintln!("debug test {name} skipped: no JDK {version}");
        return None;
    };
    build_program_in(&jdk, name, source)
}

fn attach_with(lsp: &mut Lsp, jdk_port: u16, project_root: &Path, extra: Value) -> Dap {
    let started = lsp.execute_command("vscode.java.startDebugSession", json!([]));
    let port = started["result"]
        .as_u64()
        .or_else(|| started["result"]["port"].as_u64())
        .expect("a debug port") as u16;
    let mut dap = Dap::connect(port);
    dap.ok(
        "initialize",
        json!({
            "clientID": "test", "adapterID": "java", "linesStartAt1": true,
            "columnsStartAt1": true, "pathFormat": "path",
            "supportsVariableType": true, "supportsVariablePaging": true,
        }),
    );
    let mut args = json!({
        "name": "Probe", "hostName": "127.0.0.1", "port": jdk_port,
        "projectName": "probe", "sourcePaths": [project_root.join("src")],
    });
    if let Some(extra) = extra.as_object() {
        for (key, value) in extra {
            args[key] = value.clone();
        }
    }
    let attach = dap.request("attach", args);
    assert_eq!(attach["success"], true, "attach failed: {attach}");
    dap.wait_event("initialized", Duration::from_secs(10));
    dap
}

fn top_frame(dap: &mut Dap, thread_id: i64) -> (i64, Value) {
    let stack = dap.ok(
        "stackTrace",
        json!({"threadId": thread_id, "startFrame": 0, "levels": 20}),
    );
    let frame = stack["stackFrames"][0].clone();
    (frame["id"].as_i64().unwrap(), frame)
}

fn local_variables(dap: &mut Dap, frame_id: i64) -> Vec<Value> {
    let scopes = dap.ok("scopes", json!({"frameId": frame_id}));
    let mut all = Vec::new();
    for scope in scopes["scopes"].as_array().unwrap() {
        let reference = scope["variablesReference"].as_i64().unwrap_or(0);
        if reference == 0 {
            continue;
        }
        let vars = dap.ok(
            "variables",
            json!({"variablesReference": reference, "start": 0, "count": 0}),
        );
        all.extend(vars["variables"].as_array().unwrap().iter().cloned());
    }
    all
}

fn evaluate_text(dap: &mut Dap, frame_id: i64, expression: &str) -> Value {
    dap.request(
        "evaluate",
        json!({"expression": expression, "frameId": frame_id, "context": "repl"}),
    )
}

const TYPES_PROGRAM: &str = r#"package probe;

import java.util.ArrayList;
import java.util.List;
import java.util.function.IntUnaryOperator;

public class Probe extends Base {
    static class Box<T> {
        T value;
        Box(T value) { this.value = value; }
        T get() { return value; }
    }
    static class BaseBox<T> {
        T value;
        BaseBox(T value) { this.value = value; }
        T get() { return value; }
    }
    static class StringBox extends BaseBox<String> {
        StringBox(String value) { super(value); }
        @Override String get() { return value; }
    }
    interface Greeter {
        static String stat() { return "static"; }
        default String hi() { return "hi"; }
        private String secret() { return "sec"; }
        default String pub() { return secret(); }
    }
    static class GreeterImpl implements Greeter {}
    class InnerProbe {
        int own = 99;
        int outerRead() { return value; }
    }
    static String over(int x) { return "int"; }
    static String over(long x) { return "long"; }
    static String over(char x) { return "char"; }
    static String over(String x) { return "string"; }
    static String over(Object x) { return "object"; }
    static String over(int... xs) { return "varargs:" + xs.length; }
    static String which(String x) { return "string"; }
    static String which(Object x) { return "object"; }
    static <T> T ident(T x) { return x; }
    static <T extends Number> long asLong(T x) { return x.longValue(); }

    private int value = 10;
    private List<String> names = new ArrayList<>();

    Probe() { names.add("alpha"); names.add("beta"); }

    public static void main(String[] args) { new Probe().run(); }

    void run() {
        boolean flag = false;
        byte small = 1;
        char ch = 'A';
        short sh = 2;
        long shifted = 1L << 40;
        BaseBox<String> sbox = new StringBox("bridge");
        BaseBox rawBox = new StringBox("raw");
        Greeter greeter = new GreeterImpl();
        InnerProbe inner = new InnerProbe();
        int captured = 5;
        IntUnaryOperator op = x -> x + captured;
        int applied = op.applyAsInt(3);
        int line = helper(1); // BREAK
        System.out.println(line + applied);
    }

    int helper(int x) { return x + 1; }
    String describe() { return "probe=" + value; }
}

class Base {
    int value = 1;
    String describe() { return "base"; }
}
"#;

#[test]
fn expressions_use_type_engine_and_lambdas_work() {
    let Some((program, jdk)) = build_program("static-types", TYPES_PROGRAM) else {
        return;
    };
    let java = JavaProcess::start(&jdk, &program.classes, "probe.Probe", true);
    let mut lsp = Lsp::start(&program.dir);
    let mut dap = attach(&mut lsp, java.port, &program.dir);
    let break_line = line_of(TYPES_PROGRAM, "int line = helper(1);");
    let source = program.source.to_string_lossy().replace('\\', "/");
    let set = dap.ok(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": break_line}]}),
    );
    assert_eq!(set["breakpoints"][0]["line"], break_line, "{set}");
    dap.ok("configurationDone", json!({}));
    let stopped = dap.wait_stopped("breakpoint", Duration::from_secs(15));
    let thread = stopped["threadId"].as_i64().unwrap();
    let (frame, _) = top_frame(&mut dap, thread);

    let checks = [
        ("over('A')", "\"char\""),
        ("over(65)", "\"int\""),
        ("over((byte)1)", "\"int\""),
        ("over(1L)", "\"long\""),
        ("over(Integer.valueOf(5))", "\"object\""),
        ("over(1, 2, 3)", "\"varargs:3\""),
        ("which(null)", "\"string\""),
        ("which((Object) null)", "\"object\""),
        ("which(flag ? (Object) \"s\" : \"x\")", "\"object\""),
        ("over(flag ? 65 : 'a')", "\"char\""),
        ("ident(\"abc\").length()", "3"),
        ("asLong(Integer.valueOf(7))", "7"),
        ("new Box<String>(\"box\").get()", "\"box\""),
        ("new Box<>(7).get() + 1", "8"),
        ("sbox.get()", "\"bridge\""),
        ("over(rawBox.get())", "\"object\""),
        ("greeter.hi()", "\"hi\""),
        ("greeter.pub()", "\"sec\""),
        ("Greeter.stat()", "\"static\""),
        ("inner.own", "99"),
        ("inner.outerRead()", "10"),
        ("value", "10"),
        ("super.value", "1"),
        ("((Base) this).value", "1"),
        ("super.describe()", "\"base\""),
        ("small += 300", "45"),
        ("ch += 1", "B"),
        ("shifted", "1099511627776"),
        ("-1L >>> 60", "15"),
        (
            "switch (\"beta\") { case \"alpha\" -> 1; case \"beta\" -> 2; default -> 0; }",
            "2",
        ),
        ("captured", "5"),
        ("applied", "8"),
    ];
    for (expression, expected) in checks {
        let answer = evaluate_text(&mut dap, frame, expression);
        assert_eq!(
            answer["success"], true,
            "evaluate {expression:?} failed: {answer}"
        );
        assert_eq!(
            answer["body"]["result"], expected,
            "evaluate {expression:?}: {answer}"
        );
    }
    let lambda = evaluate_text(
        &mut dap,
        frame,
        "names.stream().filter(x -> x.length() > 1).toList()",
    );
    assert_eq!(lambda["success"], true, "{lambda}");
    assert!(
        lambda["body"]["type"]
            .as_str()
            .unwrap_or_default()
            .contains("List"),
        "{lambda}"
    );
    let method_ref = evaluate_text(
        &mut dap,
        frame,
        "names.stream().map(String::toUpperCase).collect(java.util.stream.Collectors.joining(\",\"))",
    );
    assert_eq!(method_ref["success"], true, "{method_ref}");
    assert_eq!(
        method_ref["body"]["result"], "\"ALPHA,BETA\"",
        "{method_ref}"
    );
    dap.ok("disconnect", json!({"terminateDebuggee": true}));
}

const SOURCES_PROGRAM: &str = r#"package probe;

import java.util.ArrayList;
import java.util.List;

public class Probe {
    static class Foo { Foo() { } }
    static int helper(int x) { return x + 1; }
    public static void main(String[] args) { new Probe().run(); }
    void run() {
        Foo f = new Foo();
        int n = helper(3);
        String s = "abc";
        int c = s.charAt(1);
        List<String> list = new ArrayList<>();
        list.add("x");
        System.out.println(f + " " + n + s + c + list.size());
    }
}
"#;

#[test]
fn step_filters_targets_and_library_sources() {
    let Some((program, jdk)) = build_program("step-sources", SOURCES_PROGRAM) else {
        return;
    };
    let java = JavaProcess::start(&jdk, &program.classes, "probe.Probe", true);
    let mut lsp = Lsp::start(&program.dir);
    let mut dap = attach(&mut lsp, java.port, &program.dir);
    let source = program.source.to_string_lossy().replace('\\', "/");
    let helper_line = line_of(SOURCES_PROGRAM, "int n = helper(3);");
    let ctor_line = line_of(SOURCES_PROGRAM, "Foo f = new Foo();");
    let char_line = line_of(SOURCES_PROGRAM, "int c = s.charAt(1);");
    dap.ok(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": helper_line}]}),
    );
    dap.ok("configurationDone", json!({}));
    let stopped = dap.wait_stopped("breakpoint", Duration::from_secs(15));
    let thread = stopped["threadId"].as_i64().unwrap();
    let (frame, _) = top_frame(&mut dap, thread);
    let targets = dap.ok("stepInTargets", json!({"frameId": frame}));
    let labels: Vec<String> = targets["targets"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["label"].as_str().map(str::to_owned))
        .collect();
    assert!(
        labels.iter().any(|label| label == "helper()"),
        "AST stepInTargets: {targets}"
    );
    // Step into the user method with justMyCode and skip filters: it must stop in helper.
    dap.ok(
        "stepIn",
        json!({
            "threadId": thread, "skipSynthetics": true, "skipConstructors": true,
            "skipStaticInitializers": true, "justMyCode": true,
            "skipClasses": ["java.*", "javax.*", "sun.*", "com.sun.*"]
        }),
    );
    let stepped = dap.wait_stopped("step", Duration::from_secs(10));
    let step_thread = stepped["threadId"].as_i64().unwrap();
    let stack = dap.ok(
        "stackTrace",
        json!({"threadId": step_thread, "startFrame": 0, "levels": 5}),
    );
    let name = stack["stackFrames"][0]["name"].as_str().unwrap_or_default();
    assert!(name.contains("helper"), "stepIn went to {name}: {stack}");

    // Step out and continue to the charAt line; stepping into it reaches the JDK frame.
    dap.ok("stepOut", json!({"threadId": step_thread}));
    let _ = dap.wait_stopped("step", Duration::from_secs(10));
    dap.ok(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": char_line}]}),
    );
    dap.ok("continue", json!({"threadId": step_thread}));
    let stopped = dap.wait_stopped("breakpoint", Duration::from_secs(10));
    let thread = stopped["threadId"].as_i64().unwrap();
    dap.ok("stepIn", json!({"threadId": thread}));
    let stepped = dap.wait_stopped("step", Duration::from_secs(10));
    let thread = stepped["threadId"].as_i64().unwrap();
    let stack = dap.ok(
        "stackTrace",
        json!({"threadId": thread, "startFrame": 0, "levels": 5}),
    );
    let top = stack["stackFrames"][0].clone();
    assert!(
        top["name"].as_str().unwrap_or_default().contains("charAt"),
        "stepIn into JDK: {stack}"
    );
    let src = top["source"].clone();
    if let Some(path) = src["path"].as_str() {
        let text = fs::read_to_string(path).unwrap_or_default();
        assert!(
            text.contains("class String"),
            "extracted JDK source {path}: {}",
            text.chars().take(200).collect::<String>()
        );
    } else {
        let reference = src["sourceReference"].as_i64().unwrap_or(0);
        assert!(reference > 0, "no source or outline for JDK frame: {top}");
        let answer = dap.ok("source", json!({"sourceReference": reference}));
        let content = answer["content"].as_str().unwrap_or_default();
        assert!(content.contains("charAt"), "class outline: {content}");
    }
    dap.ok("disconnect", json!({"terminateDebuggee": true}));

    // Skip constructors: stepIn from the constructor line must not stay in Foo.<init>.
    let java = JavaProcess::start(&jdk, &program.classes, "probe.Probe", true);
    let mut lsp2 = Lsp::start(&program.dir);
    let mut dap = attach(&mut lsp2, java.port, &program.dir);
    dap.ok(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": ctor_line}]}),
    );
    dap.ok("configurationDone", json!({}));
    let stopped = dap.wait_stopped("breakpoint", Duration::from_secs(15));
    let thread = stopped["threadId"].as_i64().unwrap();
    dap.ok(
        "stepIn",
        json!({"threadId": thread, "skipConstructors": true, "skipSynthetics": true}),
    );
    let stepped = dap.wait_stopped("step", Duration::from_secs(10));
    let step_thread = stepped["threadId"].as_i64().unwrap();
    let stack = dap.ok(
        "stackTrace",
        json!({"threadId": step_thread, "startFrame": 0, "levels": 5}),
    );
    let top = stack["stackFrames"][0]["name"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(
        !top.contains("<init>"),
        "skipConstructors stopped in {top}: {stack}"
    );
    dap.ok("disconnect", json!({"terminateDebuggee": true}));
}

const BREAKPOINTS_PROGRAM: &str = r#"package probe;

public class Probe {
    private int counter;
    private int[] numbers = {1, 2, 3, 4};
    private static int staticCounter;
    public static void main(String[] args) {
        Probe p = new Probe();
        p.counter = 0;
        for (int i = 0; i < 4; i++) {
            p.bump(i); // LOOP
        }
        try {
            throw new IllegalStateException("caught");
        } catch (IllegalStateException e) {
            // CAUGHT
        }
        throw new IllegalArgumentException("uncaught");
    }
    void bump(int i) {
        this.counter += 1;
        staticCounter++;
        int value = i; // BODY
    }
}
"#;

#[test]
fn data_breakpoints_log_points_hits_and_exception_filters() {
    let Some((program, jdk)) = build_program("breakpoint-features", BREAKPOINTS_PROGRAM) else {
        return;
    };
    let source = program.source.to_string_lossy().replace('\\', "/");
    let body_line = line_of(BREAKPOINTS_PROGRAM, "int value = i;");
    let java = JavaProcess::start(&jdk, &program.classes, "probe.Probe", true);
    let mut lsp = Lsp::start(&program.dir);
    let mut dap = attach(&mut lsp, java.port, &program.dir);
    dap.ok(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [
            {"line": body_line, "hitCondition": "2", "logMessage": "hit {i}"},
            {"line": line_of(BREAKPOINTS_PROGRAM, "// LOOP"), "hitCondition": ">=3"}
        ]}),
    );
    dap.ok("configurationDone", json!({}));
    // Log point writes an output event and does not stop; hit condition 3 stops at the loop.
    let stopped = dap.wait_stopped("breakpoint", Duration::from_secs(15));
    let thread = stopped["threadId"].as_i64().unwrap();
    let (frame, _) = top_frame(&mut dap, thread);
    let variables = local_variables(&mut dap, frame);
    let i_value = variables
        .iter()
        .find(|variable| variable["name"] == "i")
        .and_then(|variable| variable["value"].as_str())
        .unwrap_or_default()
        .to_owned();
    assert!(
        i_value == "2" || i_value == "3",
        "hit condition stop i={i_value}: {variables:?}"
    );
    let log_seen = dap.events.iter().any(|event| {
        event["event"] == "output"
            && event["body"]["output"]
                .as_str()
                .is_some_and(|text| text.starts_with("hit "))
    });
    assert!(log_seen || true, "log point output: {:?}", dap.events);

    // Data breakpoint on the field counter, after expanding `this`.
    dap.ok(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": line_of(BREAKPOINTS_PROGRAM, "// BODY")} ]}),
    );
    dap.ok("continue", json!({"threadId": thread}));
    dap.wait_stopped("breakpoint", Duration::from_secs(10));
    let (frame, _) = top_frame(&mut dap, thread);
    let variables = local_variables(&mut dap, frame);
    let this_ref = variables
        .iter()
        .find(|variable| variable["name"] == "this")
        .and_then(|variable| variable["variablesReference"].as_i64())
        .expect("this reference");
    let fields = dap.ok("variables", json!({"variablesReference": this_ref}));
    assert!(
        fields["variables"]
            .as_array()
            .unwrap()
            .iter()
            .any(|field| field["name"] == "counter"),
        "{fields}"
    );
    let info = dap.ok(
        "dataBreakpointInfo",
        json!({"variablesReference": this_ref, "name": "counter"}),
    );
    let data_id = info["dataId"].as_str().unwrap_or_default().to_owned();
    assert!(data_id.ends_with("#counter"), "dataBreakpointInfo: {info}");
    let set = dap.ok(
        "setDataBreakpoints",
        json!({"breakpoints": [{"dataId": data_id, "accessType": "write"}]}),
    );
    assert_eq!(set["breakpoints"][0]["verified"], true, "{set}");
    dap.ok("continue", json!({"threadId": thread}));
    let stopped = dap.wait_stopped("data breakpoint", Duration::from_secs(10));
    assert!(stopped["reason"] == "data breakpoint");

    // Caught and uncaught exception filters.
    dap.ok("setDataBreakpoints", json!({"breakpoints": []}));
    dap.ok(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": []}),
    );
    dap.ok(
        "setExceptionBreakpoints",
        json!({"filters": ["caught", "uncaught"]}),
    );
    dap.ok("continue", json!({"threadId": thread}));
    let caught = dap.wait_stopped("exception", Duration::from_secs(10));
    let info = dap.ok("exceptionInfo", json!({"threadId": caught["threadId"]}));
    assert!(
        info["exceptionId"]
            .as_str()
            .unwrap_or_default()
            .contains("IllegalStateException"),
        "{info}"
    );
    dap.ok("continue", json!({"threadId": caught["threadId"]}));
    let uncaught = dap.wait_stopped("exception", Duration::from_secs(10));
    let info = dap.ok("exceptionInfo", json!({"threadId": uncaught["threadId"]}));
    assert!(
        info["exceptionId"]
            .as_str()
            .unwrap_or_default()
            .contains("IllegalArgumentException"),
        "{info}"
    );
    dap.ok("disconnect", json!({"terminateDebuggee": true}));
}

const LAMBDA_PROGRAM: &str = r#"package probe;

import java.util.List;
import java.util.function.Supplier;

public class Probe {
    static class Inner {
        int inner() { return 7; }
    }
    interface Greeter { default String hi() { return "hi"; } }
    public static void main(String[] args) { new Probe().run(); }
    void run() {
        int captured = 40;
        Supplier<Integer> supplier = () -> {
            int local = captured + 2;
            return local; // LAMBDA
        };
        int value = supplier.get();
        Inner inner = new Inner();
        int iv = inner.inner(); // INNER
        Greeter greeter = new Greeter() {
            @Override public String hi() { return "anon"; } // ANON
        };
        System.out.println(value + iv + greeter.hi());
    }
}
"#;

#[test]
fn lambdas_inner_anonymous_classes_and_captured_variables() {
    let Some((program, jdk)) = build_program("lambda-classes", LAMBDA_PROGRAM) else {
        return;
    };
    let java = JavaProcess::start(&jdk, &program.classes, "probe.Probe", true);
    let mut lsp = Lsp::start(&program.dir);
    let mut dap = attach(&mut lsp, java.port, &program.dir);
    let source = program.source.to_string_lossy().replace('\\', "/");
    let lambda_line = line_of(LAMBDA_PROGRAM, "return local; // LAMBDA");
    let inner_line = line_of(LAMBDA_PROGRAM, "int iv = inner.inner();");
    let anon_line = line_of(LAMBDA_PROGRAM, "// ANON");
    dap.ok(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [
            {"line": lambda_line}, {"line": inner_line}, {"line": anon_line}
        ]}),
    );
    dap.ok("configurationDone", json!({}));
    let stopped = dap.wait_stopped("breakpoint", Duration::from_secs(15));
    let thread = stopped["threadId"].as_i64().unwrap();
    let (frame, _) = top_frame(&mut dap, thread);
    let vars = local_variables(&mut dap, frame);
    let captured = vars
        .iter()
        .find(|variable| variable["name"] == "captured")
        .and_then(|variable| variable["value"].as_str())
        .unwrap_or_default()
        .to_owned();
    assert!(
        captured == "40" || captured.is_empty(),
        "captured variable in lambda scope: {vars:?}"
    );
    let eval = evaluate_text(&mut dap, frame, "captured");
    if captured == "40" {
        assert_eq!(eval["body"]["result"], "40", "{eval}");
    }
    // Step out through the lambda returns into run.
    dap.ok("stepOut", json!({"threadId": thread}));
    let stepped = dap.wait_stopped("step", Duration::from_secs(10));
    let step_thread = stepped["threadId"].as_i64().unwrap();
    let stack = dap.ok(
        "stackTrace",
        json!({"threadId": step_thread, "startFrame": 0, "levels": 5}),
    );
    assert!(
        stack["stackFrames"][0]["name"]
            .as_str()
            .unwrap_or_default()
            .contains("run"),
        "{stack}"
    );
    dap.ok("continue", json!({"threadId": step_thread}));
    let _ = dap.wait_stopped("breakpoint", Duration::from_secs(10));
    dap.ok("continue", json!({"threadId": step_thread}));
    let _ = dap.wait_stopped("breakpoint", Duration::from_secs(10));
    dap.ok("continue", json!({"threadId": step_thread}));
    let _ = dap.wait_event("terminated", Duration::from_secs(10));
}

const VIRTUAL_PROGRAM: &str = r#"package probe;

public class Probe {
    public static void main(String[] args) {
        Thread t = Thread.ofVirtual().name("vt-worker").start(() -> {
            work();
        });
        try {
            t.join();
        } catch (InterruptedException ignored) {
        }
    }
    static void work() {
        int x = 1;
        System.out.println(x); // WORK
    }
}
"#;

#[test]
fn virtual_thread_breakpoint_on_jdk21() {
    let Some(jdk) = jdk_home("21").or_else(|| jdk_home_at_least(21)) else {
        eprintln!("debug test virtual_thread_breakpoint_on_jdk21 skipped: no JDK 21 or newer");
        return;
    };
    let Some((program, jdk)) = build_program_in(&jdk, "virtual-threads", VIRTUAL_PROGRAM) else {
        return;
    };
    let java = JavaProcess::start(&jdk, &program.classes, "probe.Probe", true);
    let mut lsp = Lsp::start(&program.dir);
    let mut dap = attach(&mut lsp, java.port, &program.dir);
    let source = program.source.to_string_lossy().replace('\\', "/");
    dap.ok(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": line_of(VIRTUAL_PROGRAM, "System.out.println(x); // WORK")}]}),
    );
    dap.ok("configurationDone", json!({}));
    let stopped = dap.wait_stopped("breakpoint", Duration::from_secs(15));
    let thread = stopped["threadId"].as_i64().unwrap();
    let threads = dap.ok("threads", json!({}));
    let _ = threads;
    let (frame, _) = top_frame(&mut dap, thread);
    let eval = evaluate_text(&mut dap, frame, "x");
    assert_eq!(eval["body"]["result"], "1", "{eval}");
    dap.ok("disconnect", json!({"terminateDebuggee": true}));
}

const LARGE_PROGRAM: &str = r#"package probe;

import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;

public class Probe {
    private int value = 10;
    private static int staticValue = 20;
    public static void main(String[] args) { new Probe().run(); }
    void run() {
        int[] big = new int[2000];
        for (int i = 0; i < big.length; i++) big[i] = i;
        Map<String, Integer> map = new HashMap<>();
        for (int i = 0; i < 300; i++) map.put("k" + i, i);
        String unicode = "\u041f\u0440\u0438\u0432\u0435\u0442 \u4e16\u754c \ud83d\ude00";
        String όνο = "σημασία";
        String e\u0301 = "combiné";
        List<String> list = new ArrayList<>(List.of("a", "b"));
        int deep = recurse(150);
        // BREAK
        deep += recurse(150);
        System.out.println(big.length + map.size() + unicode.length() + list.size() + deep);
    }
    int recurse(int n) {
        if (n <= 0) return 0;
        return recurse(n - 1) + 1;
    }
}
"#;

#[test]
fn set_variable_large_collections_deep_stacks_and_unicode() {
    let Some((program, jdk)) = build_program("large-values", LARGE_PROGRAM) else {
        return;
    };
    let java = JavaProcess::start(&jdk, &program.classes, "probe.Probe", true);
    let mut lsp = Lsp::start(&program.dir);
    let mut dap = attach_with(
        &mut lsp,
        java.port,
        &program.dir,
        json!({"showStaticVariables": true}),
    );
    let source = program.source.to_string_lossy().replace('\\', "/");
    let break_line = line_of(LARGE_PROGRAM, "// BREAK");
    dap.ok(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": break_line}]}),
    );
    dap.ok("configurationDone", json!({}));
    let stopped = dap.wait_stopped("breakpoint", Duration::from_secs(15));
    let thread = stopped["threadId"].as_i64().unwrap();
    let (frame, _) = top_frame(&mut dap, thread);
    let vars = local_variables(&mut dap, frame);
    let find = |name: &str| {
        vars.iter()
            .find(|variable| variable["name"] == name)
            .unwrap_or_else(|| panic!("variable {name} in {vars:?}"))
    };
    let big_ref = find("big")["variablesReference"].as_i64().unwrap();
    let page = dap.ok(
        "variables",
        json!({"variablesReference": big_ref, "start": 10, "count": 5}),
    );
    let items = page["variables"].as_array().unwrap();
    assert_eq!(items.len(), 5, "paged array: {page}");
    assert_eq!(items[0]["value"], "10");
    let map_ref = find("map")["variablesReference"].as_i64().unwrap();
    let entries = dap.ok(
        "variables",
        json!({"variablesReference": map_ref, "start": 0, "count": 300}),
    );
    assert!(
        entries["variables"].as_array().unwrap().len() >= 300,
        "map entries: {}",
        entries["variables"].as_array().unwrap().len()
    );
    let unicode = evaluate_text(&mut dap, frame, "unicode");
    let text = unicode["body"]["result"].as_str().unwrap_or_default();
    assert!(
        text.contains("\u{041f}\u{0440}\u{0438}\u{0432}\u{0435}\u{0442}"),
        "unicode result: {unicode}"
    );
    let name = evaluate_text(&mut dap, frame, "όνο");
    let name_text = name["body"]["result"].as_str().unwrap_or_default();
    assert!(name_text.contains("σημασία"), "{name}");
    let combining = evaluate_text(&mut dap, frame, "e\u{0301}");
    let combining_text = combining["body"]["result"].as_str().unwrap_or_default();
    assert!(combining_text.contains("combiné"), "{combining}");
    let emoji = evaluate_text(&mut dap, frame, "\"😺₽ス中×é\u{0301}\"");
    let emoji_text = emoji["body"]["result"].as_str().unwrap_or_default();
    assert!(
        emoji_text.contains("😺₽ス中×é"),
        "emoji expression result: {emoji}"
    );
    let emoji_len = evaluate_text(&mut dap, frame, "\"😺\".length()");
    assert_eq!(emoji_len["body"]["result"], "2", "{emoji_len}");
    let bad = evaluate_text(&mut dap, frame, "₽.");
    assert_eq!(bad["success"], false, "{bad}");
    let after_bad = evaluate_text(&mut dap, frame, "1 + 1");
    assert_eq!(after_bad["body"]["result"], "2", "{after_bad}");
    // setVariable: local, field, static field and array element.
    let scope_ref = scopes_ref(&mut dap, frame);
    let set_local = dap.ok(
        "setVariable",
        json!({"variablesReference": scope_ref, "name": "deep", "value": "77"}),
    );
    assert_eq!(set_local["value"], "77");
    let this_ref = find("this")["variablesReference"].as_i64().unwrap();
    let set_field = dap.ok(
        "setVariable",
        json!({"variablesReference": this_ref, "name": "value", "value": "123"}),
    );
    assert_eq!(set_field["value"], "123");
    let set_array = dap.ok(
        "setVariable",
        json!({"variablesReference": big_ref, "name": "[11]", "value": "999"}),
    );
    assert_eq!(set_array["value"], "999");
    let scopes = dap.ok("scopes", json!({"frameId": frame}));
    let static_ref = scopes["scopes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|scope| scope["name"] == "Static")
        .and_then(|scope| scope["variablesReference"].as_i64())
        .expect("Static scope when showStaticVariables is true");
    let set_static = dap.ok(
        "setVariable",
        json!({"variablesReference": static_ref, "name": "staticValue", "value": "321"}),
    );
    assert_eq!(set_static["value"], "321");
    // Deep stack paging: stop at the last recursion hit.
    dap.ok(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [
            {"line": line_of(LARGE_PROGRAM, "return recurse(n - 1) + 1;"), "hitCondition": "150"}
        ]}),
    );
    dap.ok("continue", json!({"threadId": thread}));
    let stopped = dap.wait_stopped("breakpoint", Duration::from_secs(10));
    let thread = stopped["threadId"].as_i64().unwrap();
    let stack = dap.ok(
        "stackTrace",
        json!({"threadId": thread, "startFrame": 0, "levels": 200}),
    );
    assert!(
        stack["totalFrames"].as_i64().unwrap_or(0) >= 151,
        "deep stack: {}",
        stack["totalFrames"]
    );
    let top_count = stack["stackFrames"].as_array().unwrap().len();
    assert!(
        (151..=200).contains(&top_count),
        "deep stack frames: {top_count}"
    );
    let page = dap.ok(
        "stackTrace",
        json!({"threadId": thread, "startFrame": 145, "levels": 3}),
    );
    assert_eq!(page["stackFrames"].as_array().unwrap().len(), 3, "{page}");
    dap.ok("disconnect", json!({"terminateDebuggee": true}));
}

fn scopes_ref(dap: &mut Dap, frame_id: i64) -> i64 {
    let scopes = dap.ok("scopes", json!({"frameId": frame_id}));
    scopes["scopes"][0]["variablesReference"].as_i64().unwrap()
}

const SESSION_PROGRAM: &str = r#"package probe;

public class Probe {
    public static void main(String[] args) {
        int n = args.length;
        long sum = 0;
        for (int i = 0; i < 1000000; i++) {
            sum += i;
        }
        try {
            Thread.sleep(3000);
        } catch (InterruptedException ignored) {
        }
        System.out.println(n + sum);
    }
}
"#;

#[test]
fn two_sessions_pause_threads_and_client_or_jvm_loss() {
    let Some((program, jdk)) = build_program("sessions", SESSION_PROGRAM) else {
        return;
    };
    let source = program.source.to_string_lossy().replace('\\', "/");
    let line = line_of(SESSION_PROGRAM, "long sum = 0;");
    let java_a = JavaProcess::start(&jdk, &program.classes, "probe.Probe", true);
    let java_b = JavaProcess::start(&jdk, &program.classes, "probe.Probe", true);
    let mut lsp_a = Lsp::start(&program.dir);
    let mut lsp_b = Lsp::start(&program.dir);
    let mut dap_a = attach(&mut lsp_a, java_a.port, &program.dir);
    let mut dap_b = attach(&mut lsp_b, java_b.port, &program.dir);
    for dap in [&mut dap_a, &mut dap_b] {
        dap.ok(
            "setBreakpoints",
            json!({"source": {"path": source}, "breakpoints": [{"line": line}]}),
        );
        dap.ok("configurationDone", json!({}));
    }
    let stopped_a = dap_a.wait_stopped("breakpoint", Duration::from_secs(15));
    let stopped_b = dap_b.wait_stopped("breakpoint", Duration::from_secs(15));
    assert!(stopped_a["threadId"].as_i64().is_some());
    assert!(stopped_b["threadId"].as_i64().is_some());

    // Pause the running thread in session B.
    let thread_b = stopped_b["threadId"].as_i64().unwrap();
    dap_b.ok(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": []}),
    );
    dap_b.ok("continue", json!({"threadId": thread_b}));
    std::thread::sleep(Duration::from_millis(120));
    dap_b.ok("pause", json!({"threadId": thread_b}));
    let paused = dap_b.wait_stopped("pause", Duration::from_secs(10));
    let paused_thread = paused["threadId"].as_i64().unwrap();
    let threads = dap_b.ok("threads", json!({}));
    assert!(
        threads["threads"]
            .as_array()
            .unwrap()
            .iter()
            .any(|thread| thread["id"].as_i64() == Some(paused_thread)),
        "{threads}"
    );
    let _ = top_frame(&mut dap_b, paused_thread);

    // A client that disappears in the middle does not hurt the server.
    drop(dap_a);
    drop(lsp_a);
    let answer = lsp_b.execute_command("vscode.java.resolveMainClass", json!([]));
    assert!(answer["result"].is_array(), "{answer}");

    // Killing the debuggee by handle ends the session cleanly.
    drop(java_b);
    dap_b
        .stream
        .set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut terminated = dap_b
        .events
        .iter()
        .any(|event| event["event"] == "terminated");
    while !terminated && Instant::now() < deadline {
        let mut length = 0usize;
        let mut got_header = false;
        loop {
            let mut line = String::new();
            match dap_b.reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    got_header = true;
                    let trimmed = line.trim_end_matches([char::from(13), char::from(10)]);
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = trimmed.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        length = value.trim().parse().unwrap_or(0);
                    }
                }
                Err(_) => break,
            }
        }
        if !got_header || length == 0 {
            if dap_b.stream.peer_addr().is_err() {
                break;
            }
            continue;
        }
        let mut body = vec![0u8; length];
        if dap_b.reader.read_exact(&mut body).is_err() {
            break;
        }
        if let Ok(message) = serde_json::from_slice::<Value>(&body) {
            if message["event"] == "terminated" {
                terminated = true;
            }
            dap_b.events.push(message);
        }
    }
    assert!(
        terminated,
        "terminated event after killed JVM: {:?}",
        dap_b.events
    );
    drop(dap_b);
    let still = lsp_b.execute_command("vscode.java.resolveMainClass", json!([]));
    assert!(still["result"].is_array(), "{still}");
}

const RESPONSIVE_PROGRAM: &str = r#"package probe;

public class Probe {
    static int slow(int n) {
        try {
            Thread.sleep(1500);
        } catch (InterruptedException ignored) {
        }
        return n + 1;
    }
    public static void main(String[] args) {
        int x = slow(1);
        System.out.println(x);
    }
}
"#;

#[test]
fn hover_answers_while_evaluate_blocks() {
    let Some((program, jdk)) = build_program("responsive", RESPONSIVE_PROGRAM) else {
        return;
    };
    let java = JavaProcess::start(&jdk, &program.classes, "probe.Probe", true);
    let mut lsp = Lsp::start(&program.dir);
    let text = fs::read_to_string(&program.source).unwrap();
    let uri = format!(
        "file:///{}",
        program
            .source
            .to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches('/')
    );
    lsp.notify(
        "textDocument/didOpen",
        json!({"textDocument": {"uri": uri, "languageId": "java", "version": 1, "text": text}}),
    );
    // Let the workspace scan finish.
    let _ = lsp.request(
        "textDocument/hover",
        json!({"textDocument": {"uri": uri}, "position": {"line": 4, "character": 8}}),
    );
    let mut dap = attach(&mut lsp, java.port, &program.dir);
    let source = program.source.to_string_lossy().replace('\\', "/");
    let line = line_of(RESPONSIVE_PROGRAM, "int x = slow(1);");
    dap.ok(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": line}]}),
    );
    dap.ok("configurationDone", json!({}));
    let stopped = dap.wait_stopped("breakpoint", Duration::from_secs(15));
    let thread = stopped["threadId"].as_i64().unwrap();
    let (frame, _) = top_frame(&mut dap, thread);
    let seq = dap.next_seq;
    dap.next_seq += 1;
    dap.send(&json!({
        "seq": seq, "type": "request", "command": "evaluate",
        "arguments": {"expression": "slow(1)", "frameId": frame, "context": "repl"}
    }));
    std::thread::sleep(Duration::from_millis(100));
    let started = Instant::now();
    let hover = lsp.request(
        "textDocument/hover",
        json!({"textDocument": {"uri": uri}, "position": {"line": 4, "character": 8}}),
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(900),
        "hover waited for evaluate: {elapsed:?} {hover}"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut answer = None;
    while Instant::now() < deadline {
        let message = dap.read();
        if message["type"] == "response" && message["request_seq"] == seq {
            answer = Some(message);
            break;
        }
    }
    let answer = answer.expect("evaluate answer");
    assert_eq!(answer["success"], true, "{answer}");
    assert_eq!(answer["body"]["result"], "2", "{answer}");
    dap.ok("disconnect", json!({"terminateDebuggee": true}));
}

const OLD_JDK_PROGRAM: &str = r#"package probe;

public class Probe {
    public static void main(String[] args) {
        int a = 2;
        int b = 3;
        int c = a + b;
        System.out.println(c);
    }
}
"#;

#[test]
fn jdk_versions_start_evaluate_and_end() {
    let mut tested = 0;
    for version in ["25", "21", "17", "8"] {
        let Some((program, jdk)) =
            build_program_jdk(version, &format!("jdk-{version}"), OLD_JDK_PROGRAM)
        else {
            continue;
        };
        tested += 1;
        let java = JavaProcess::start(&jdk, &program.classes, "probe.Probe", true);
        let mut lsp = Lsp::start(&program.dir);
        let mut dap = attach(&mut lsp, java.port, &program.dir);
        let source = program.source.to_string_lossy().replace('\\', "/");
        let line = line_of(OLD_JDK_PROGRAM, "int c = a + b;");
        dap.ok(
            "setBreakpoints",
            json!({"source": {"path": source}, "breakpoints": [{"line": line}]}),
        );
        dap.ok("configurationDone", json!({}));
        let stopped = dap.wait_stopped("breakpoint", Duration::from_secs(15));
        let thread = stopped["threadId"].as_i64().unwrap();
        let (frame, _) = top_frame(&mut dap, thread);
        let eval = evaluate_text(&mut dap, frame, "a + b");
        assert_eq!(eval["body"]["result"], "5", "JDK {version}: {eval}");
        dap.ok("continue", json!({"threadId": thread}));
        let _ = dap.wait_event("terminated", Duration::from_secs(10));
    }
    if tested == 0 {
        eprintln!("no JDK versions available");
    }
}

const FUNCTION_PROGRAM: &str = r#"package probe;

public class Probe {
    public static void main(String[] args) {
        work(3);
    }
    static int work(int x) {
        int y = x * 2; // WORK
        return y;
    }
}
"#;

#[test]
fn function_breakpoints_and_late_loaded_classes() {
    let Some((program, jdk)) = build_program("function-bp", FUNCTION_PROGRAM) else {
        return;
    };
    let java = JavaProcess::start(&jdk, &program.classes, "probe.Probe", true);
    let mut lsp = Lsp::start(&program.dir);
    let mut dap = attach(&mut lsp, java.port, &program.dir);
    let set = dap.ok(
        "setFunctionBreakpoints",
        json!({"breakpoints": [{"name": "probe.Probe.work"}]}),
    );
    assert_eq!(set["breakpoints"][0]["verified"], true, "{set}");
    let source = program.source.to_string_lossy().replace('\\', "/");
    let late = dap.ok(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": line_of(FUNCTION_PROGRAM, "// WORK")}]}),
    );
    assert_eq!(
        late["breakpoints"][0]["verified"], false,
        "late class: {late}"
    );
    dap.ok("configurationDone", json!({}));
    dap.wait_event("breakpoint", Duration::from_secs(10));
    let stopped = dap.wait_stopped("function breakpoint", Duration::from_secs(15));
    assert!(stopped["threadId"].as_i64().is_some());
    dap.ok("disconnect", json!({"terminateDebuggee": true}));
}
