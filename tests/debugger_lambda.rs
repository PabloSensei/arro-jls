//! End-to-end tests for lambdas and method references in debugger expressions.
//! Each expression is compared with the value the same expression produces in a
//! program compiled by javac.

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
            "startDebugSession is advertised: {init}"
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
            .set_read_timeout(Some(Duration::from_secs(30)))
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
        let deadline = Instant::now() + Duration::from_secs(60);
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

fn has_java(path: &Path) -> bool {
    path.join("bin/java.exe").is_file() || path.join("bin/java").is_file()
}

fn java_exe(jdk: &Path) -> PathBuf {
    jdk.join("bin")
        .join(if cfg!(windows) { "java.exe" } else { "java" })
}

fn javac_exe(jdk: &Path) -> PathBuf {
    jdk.join("bin")
        .join(if cfg!(windows) { "javac.exe" } else { "javac" })
}

fn jdk_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(home) = std::env::var("JAVA_HOME") {
        out.push(PathBuf::from(home));
    }
    if let Ok(corpus) = std::env::var("IDE_CORPUS")
        && let Ok(entries) = fs::read_dir(PathBuf::from(&corpus).join("jdk"))
    {
        for entry in entries.flatten() {
            out.push(entry.path());
        }
    }
    // A folder of JDKs for the versions that are not installed.
    if let Ok(folder) = std::env::var("ARRO_JLS_TEST_JDKS")
        && let Ok(entries) = fs::read_dir(folder)
    {
        for entry in entries.flatten() {
            out.push(entry.path());
        }
    }
    for root in [
        "C:/Program Files/Amazon Corretto",
        "C:/Program Files/Java",
        "C:/Program Files/Eclipse Adoptium",
    ] {
        if let Ok(entries) = fs::read_dir(root) {
            for entry in entries.flatten() {
                out.push(entry.path());
            }
        }
    }
    out
}

fn find_jdk(version: Option<u32>) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = jdk_candidates()
        .into_iter()
        .filter(|path| has_java(path) && javac_exe(path).is_file())
        .collect();
    candidates.sort_by_key(|path| jdk_version(path).unwrap_or(u32::MAX));
    if let Some(version) = version {
        for path in candidates {
            if jdk_version(&path) == Some(version) {
                return Some(path);
            }
        }
        None
    } else {
        for path in candidates {
            if let Some(major) = jdk_version(&path)
                && major >= 25
            {
                return Some(path);
            }
        }
        None
    }
}

struct Program {
    dir: PathBuf,
    classes: PathBuf,
    source: PathBuf,
}

fn build_program_in(
    jdk: &Path,
    name: &str,
    source: &str,
    extra_sources: &[(&str, &str)],
) -> Program {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("debugger-lambda")
        .join(name);
    let _ = fs::remove_dir_all(&dir);
    let sources = dir.join("src/probe");
    fs::create_dir_all(&sources).unwrap();
    let source_path = sources.join("Probe.java");
    fs::write(&source_path, source).unwrap();
    let classes = dir.join("classes");
    fs::create_dir_all(&classes).unwrap();
    let mut args: Vec<String> = vec![
        "-g".to_owned(),
        "-d".to_owned(),
        classes.display().to_string(),
    ];
    args.push(source_path.display().to_string());
    for (path, text) in extra_sources {
        let p = dir.join("src").join(path);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, text).unwrap();
        args.push(p.display().to_string());
    }
    let output = Command::new(javac_exe(jdk))
        .args(&args)
        .output()
        .expect("javac runs");
    assert!(
        output.status.success(),
        "javac failed: {}\n{}",
        String::from_utf8_lossy(&output.stderr),
        source
    );
    Program {
        dir,
        classes,
        source: source_path,
    }
}

struct JavaProcess {
    child: Child,
    port: u16,
}

impl JavaProcess {
    fn start(jdk: &Path, classes: &Path, class: &str, suspend: bool) -> Self {
        Self::start_with(jdk, classes, class, suspend, &[])
    }

    fn start_with(
        jdk: &Path,
        classes: &Path,
        class: &str,
        suspend: bool,
        extra: &[String],
    ) -> Self {
        let suspend = if suspend { 'y' } else { 'n' };
        let mut command = Command::new(java_exe(jdk));
        command
            .arg(format!(
                "-agentlib:jdwp=transport=dt_socket,server=y,suspend={suspend},address=127.0.0.1:0"
            ))
            .args(extra)
            .arg("-cp")
            .arg(classes)
            .arg(class)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("java starts");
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

fn line_of(source: &str, needle: &str) -> i64 {
    source
        .lines()
        .position(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("line containing {needle:?}")) as i64
        + 1
}

fn top_frame(dap: &mut Dap, thread_id: i64) -> (i64, Value) {
    let stack = dap.ok(
        "stackTrace",
        json!({"threadId": thread_id, "startFrame": 0, "levels": 3}),
    );
    let frame = stack["stackFrames"][0].clone();
    (frame["id"].as_i64().unwrap(), frame)
}

fn evaluate_text(dap: &mut Dap, frame_id: i64, expression: &str) -> Value {
    dap.request(
        "evaluate",
        json!({"expression": expression, "frameId": frame_id, "context": "repl"}),
    )
}

const JAVA8_EXPRESSIONS: &[&str] = &[
    "((IntUnaryOperator) x -> x + n).applyAsInt(3)",
    "((IntUnaryOperator) x -> { int y = x * 2; return y + n; }).applyAsInt(5)",
    "((IntBinaryOperator) (a, b) -> a * b + n).applyAsInt(3, 5)",
    "((LongUnaryOperator) x -> x + n).applyAsLong(10L)",
    "(long) ((DoubleBinaryOperator) (a, b) -> a + b * 2.0).applyAsDouble(1.5, 2.5)",
    "((IntPredicate) x -> x > n).test(5)",
    "((IntPredicate) x -> x > n).test(3)",
    "((BooleanSupplier) () -> n % 2 == 0).getAsBoolean()",
    "((Supplier<String>) () -> greeting + \"-\" + n).get()",
    "((Function<Integer, Integer>) x -> x * x).apply(6).intValue()",
    "((BiFunction<String, Integer, String>) (s, i) -> s + i).apply(\"v\", 9)",
    "((Supplier<String>) () -> { StringBuilder sb = new StringBuilder(); for (char c : greeting.toCharArray()) sb.append(Character.toUpperCase(c)); return sb.toString(); }).get()",
    "((IntUnaryOperator) x -> { int s = 0; for (int i = 1; i <= x; i++) { if (i % 2 == 0) continue; s += i; } return s; }).applyAsInt(6)",
    "((IntUnaryOperator) x -> { int s = 0; int i = 0; while (i < x) { s += i; i++; } return s; }).applyAsInt(5)",
    "((IntUnaryOperator) x -> { int s = 0; int i = 0; do { s += i; i++; } while (i < x); return s; }).applyAsInt(4)",
    "((IntUnaryOperator) x -> { int s = 0; for (int i = 0; i < x; i++) { if (i == 3) break; s += i; } return s; }).applyAsInt(6)",
    "((IntUnaryOperator) x -> { int s = 0; for (int v : nums) { if (v > x) continue; s += v; } return s; }).applyAsInt(3)",
    "((Function<Integer, String>) x -> { if (x < 0) return \"neg\"; else if (x == 0) return \"zero\"; return \"pos\"; }).apply(0)",
    "((Function<Integer, String>) x -> { if (x < 0) return \"neg\"; else if (x == 0) return \"zero\"; return \"pos\"; }).apply(-2)",
    "((IntUnaryOperator) x -> { int a = x + 1; { int b = a * 2; a = b - 3; } return a; }).applyAsInt(4)",
    "((Function<Integer, Function<Integer, Integer>>) a -> b -> a + b).apply(2).apply(5).intValue()",
    "((Function<Integer, IntUnaryOperator>) a -> x -> x * a).apply(3).applyAsInt(4)",
    "((Function<Integer, IntUnaryOperator>) a -> x -> x + a + n).apply(5).applyAsInt(2)",
    "((IntSupplier) () -> n + base).getAsInt()",
    "((IntSupplier) () -> this.base + n).getAsInt()",
    "((IntUnaryOperator) x -> secretAdd(x)).applyAsInt(5)",
    "((IntUnaryOperator) x -> Probe.staticSecret(x)).applyAsInt(4)",
    "((IntUnaryOperator) x -> { base += x; return base; }).applyAsInt(2)",
    "((Function<String, String>) s -> this.describe(n)).apply(\"ignored\")",
    "((IntUnaryOperator) this::secretAdd).applyAsInt(7)",
    "((IntUnaryOperator) Probe::staticSecret).applyAsInt(3)",
    "((Function<String, String>) Probe::helper).apply(\"x\")",
    "((Function<String, String>) greeting::concat).apply(\"!\")",
    "((Function<String, String>) String::toUpperCase).apply(\"abc\")",
    "((ToIntFunction<String>) String::length).applyAsInt(\"hello\")",
    "((ToIntFunction<Pet>) Pet::getAge).applyAsInt(pets.get(0))",
    "((Function<Pet, String>) Pet::getName).apply(pets.get(1))",
    "((BiFunction<String, Integer, Pet>) Pet::new).apply(\"z\", 9).toString()",
    "((IntFunction<int[]>) int[]::new).apply(3).length",
    "((ToIntFunction<String>) Integer::parseInt).applyAsInt(\"123\")",
    "((Function<Integer, String>) String::valueOf).apply(42)",
    "names.stream().filter(s -> s.length() > 4).count()",
    "names.stream().filter(s -> s.contains(\"a\")).map(String::toUpperCase).collect(Collectors.joining(\",\"))",
    "names.stream().map(String::length).reduce(0, (a, b) -> a + b).intValue()",
    "pets.stream().filter(p -> p.getAge() > 3).map(Pet::getName).collect(Collectors.joining(\",\"))",
    "pets.stream().mapToInt(Pet::getAge).sum()",
    "pets.stream().sorted(Comparator.comparing(Pet::getName)).map(Pet::getName).collect(Collectors.joining(\",\"))",
    "pets.stream().sorted(Comparator.comparingInt(Pet::getAge).reversed()).map(Pet::getName).collect(Collectors.joining(\",\"))",
    "names.stream().map(s -> s.substring(0, 1)).collect(Collectors.joining()).length()",
    "names.stream().flatMap(s -> Arrays.stream(s.split(\"\"))).count()",
    "names.stream().noneMatch(s -> s.isEmpty())",
    "names.stream().allMatch(s -> s.length() >= 4)",
    "names.stream().anyMatch(s -> s.equals(\"gamma\"))",
    "names.stream().distinct().sorted().collect(Collectors.toList()).toString()",
    "names.stream().collect(Collectors.groupingBy(String::length, Collectors.counting())).get(4).longValue()",
    "pets.stream().collect(Collectors.toMap(Pet::getName, Pet::getAge)).get(\"mia\").intValue()",
    "pets.stream().max(Comparator.comparingInt(Pet::getAge)).map(Pet::getName).orElse(\"none\")",
    "pets.stream().min(Comparator.comparing(Pet::getName)).map(Pet::getAge).orElse(-1).intValue()",
    "names.stream().filter(s -> { return s.length() > 4; }).count()",
    "Optional.of(\"abc\").map(String::toUpperCase).orElse(\"\")",
    "Optional.<String>empty().map(s -> s + \"!\").orElse(\"none\")",
    "Optional.of(5).filter(x -> x > 3).map(x -> x * n).orElse(-1).intValue()",
    "Optional.ofNullable(names).flatMap(l -> l.stream().findFirst()).orElse(\"none\")",
    "scores.computeIfAbsent(\"c\", k -> k.length() + n).intValue()",
    "scores.computeIfAbsent(\"a\", k -> 99).intValue()",
    "scores.merge(\"a\", 4, (oldV, newV) -> oldV + newV).intValue()",
    "scores.getOrDefault(\"zz\", -1).intValue()",
    "scores.computeIfAbsent(\"d\", k -> 7).intValue()",
    "scores.get(\"d\").intValue()",
    "Probe.map2(\"a\", 1, \"b\", 2).entrySet().stream().filter(e -> e.getValue() > 1).map(e -> e.getKey()).findFirst().orElse(\"\")",
    "((IntUnaryOperator) x -> x + 1).applyAsInt(41)",
    "((LongUnaryOperator) x -> x * n + 1L).applyAsLong(5L)",
    "((IntUnaryOperator) x -> x << 2).applyAsInt(3)",
    "((IntUnaryOperator) x -> -x >>> 28).applyAsInt(-1)",
    "((IntUnaryOperator) x -> ~x).applyAsInt(5)",
    "((IntUnaryOperator) x -> (x & 6) | 1).applyAsInt(5)",
    "((IntUnaryOperator) x -> x ^ 3).applyAsInt(6)",
    "((IntUnaryOperator) x -> (int)(x + 1L)).applyAsInt(8)",
    "((IntUnaryOperator) x -> (byte)(x + 300)).applyAsInt(1)",
    "((IntUnaryOperator) x -> x > 2 ? x * 2 : x * 3).applyAsInt(1)",
    "((IntUnaryOperator) x -> x > 2 ? x * 2 : x * 3).applyAsInt(4)",
    "((IntUnaryOperator) x -> x++ + ++x).applyAsInt(2)",
    "((IntUnaryOperator) x -> { int y = x; y *= 3; y -= 2; y /= 2; return y; }).applyAsInt(5)",
    "((IntUnaryOperator) x -> byteVal + sh + ch + x).applyAsInt(1)",
    "((Predicate<Integer>) x -> x == 3).test(3)",
    "((Predicate<Integer>) x -> x == x).test(1000)",
    "((BiPredicate<Integer, Integer>) (a, c) -> a.equals(c)).test(1000, 1000)",
    "((Function<Object, String>) o -> o instanceof String ? ((String) o).toUpperCase() : \"no\").apply(\"ab\")",
    "((Function<Object, String>) o -> o instanceof String ? ((String) o).toUpperCase() : \"no\").apply(5)",
    "((Function<String, String>) s -> s + \":\" + n + ':' + ch).apply(\"v\")",
    "((IntUnaryOperator) i -> nums[i] * 2).applyAsInt(2)",
    "((IntUnaryOperator) x -> { int[] a = new int[x]; for (int i = 0; i < x; i++) a[i] = i + 1; int s = 0; for (int v : a) s += v; return s; }).applyAsInt(4)",
    "((Supplier<Pet>) () -> new Pet(\"new\", 9)).get().toString()",
    "((Supplier<int[]>) () -> new int[]{1, 2, 3}).get().length",
    "((Function<Integer, int[]>) x -> new int[x + 1]).apply(2).length",
    "((Supplier<Probe>) () -> new Probe()).get().base",
    "((Function<Object, String>) o -> (String) o).apply(\"cast\")",
    "((IntUnaryOperator) x -> { if (x < 0) throw new IllegalStateException(\"neg\"); return x; }).applyAsInt(-1)",
    "((IntUnaryOperator) x -> fail(x)).applyAsInt(0)",
    "((IntUnaryOperator) x -> secretFail(x)).applyAsInt(0)",
    "((IntUnaryOperator) this::secretFail).applyAsInt(0)",
    "((IntUnaryOperator) x -> sum(x, x + 1, x + 2)).applyAsInt(3)",
    "((Supplier<Integer>) () -> sum()).get().intValue()",
    "((Function<Integer, Integer>) x -> sum(new int[]{x, x})).apply(4).intValue()",
    "((Function<String, String>) s -> Probe.ident(s)).apply(\"g\")",
    "names.stream().map(Probe::ident).filter(s -> s.length() > 4).count()",
    "((Function<Integer, Integer>) x -> Probe.<Integer>ident(x + 1)).apply(1).intValue()",
    "((Function<String, Function<String, String>>) s -> String::toUpperCase).apply(\"ignored\").apply(\"abc\")",
    "((Supplier<IntUnaryOperator>) () -> x -> x * n).get().applyAsInt(3)",
    "((Function<Integer, Function<Integer, Integer>>) a -> { Function<Integer, Integer> f = b -> a + b; return f; }).apply(4).apply(6).intValue()",
    "((Function<List<String>, Integer>) l -> l.size()).apply(names).intValue()",
    "((Supplier<Function<String, String>>) () -> greeting::concat).get().apply(\"?\")",
    "((Supplier<Integer>) () -> Probe.ident(5)).get().intValue()",
    "Map.Entry.<String, Integer>comparingByValue().compare(Probe.<String, Integer>entry(\"a\", 1), Probe.<String, Integer>entry(\"b\", 2))",
    "Map.Entry.<String, Integer>comparingByKey().compare(Probe.<String, Integer>entry(\"a\", 1), Probe.<String, Integer>entry(\"b\", 2))",
    "Probe.map2(\"a\", 1, \"b\", 2).entrySet().stream().sorted(Map.Entry.comparingByValue()).map(Map.Entry::getKey).collect(Collectors.joining(\",\"))",
    "Probe.map2(\"a\", 1, \"b\", 2).entrySet().stream().map(Map.Entry::getValue).mapToInt(Integer::intValue).sum()",
    "java.util.Map.Entry.<String, Integer>comparingByKey().compare(Probe.<String, Integer>entry(\"a\", 1), Probe.<String, Integer>entry(\"b\", 2))",
    "((Supplier<String>) () -> Probe.Boxes.Item.label()).get()",
    "((Supplier<String>) () -> Probe.SubBoxes.Item.label()).get()",
    "((Function<String, String>) Probe.Boxes.Item::echo).apply(\"x\")",
    "((Supplier<String>) () -> probe.Probe.Boxes.Item.label()).get()",
    "((IntUnaryOperator) x -> { int[] a = {1, 2, 3}; return a[1] + x; }).applyAsInt(4)",
    "((IntUnaryOperator) x -> { String[] a = {\"a\", \"bc\"}; return a[1].length() + x; }).applyAsInt(1)",
    "((IntUnaryOperator) x -> { char[] a = {'x', 'y'}; return a[1] + x; }).applyAsInt(0)",
    "((IntUnaryOperator) x -> { boolean[] a = {true, false}; return (a[0] ? 1 : 0) + x; }).applyAsInt(2)",
    "((IntUnaryOperator) x -> { byte[] a = {1, 2, 127}; return a[2] + x; }).applyAsInt(0)",
    "((IntUnaryOperator) x -> { short[] a = {1, 2, 32767}; return a[2] + x; }).applyAsInt(0)",
    "((IntUnaryOperator) x -> { long[] a = {1L, 2L}; return (int) a[1] + x; }).applyAsInt(0)",
    "((IntUnaryOperator) x -> { float[] a = {1.5f, 2.5f}; return (a[1] > 2.0f ? 1 : 0) + x; }).applyAsInt(0)",
    "((IntUnaryOperator) x -> { double[] a = {1.5, 2.5}; return (int) a[1] + x; }).applyAsInt(0)",
    "((IntUnaryOperator) x -> { int[][] m = {{1, 2}, {3, 4}}; return m[1][0] + x; }).applyAsInt(0)",
    "((IntUnaryOperator) x -> { String[][] s = {{\"a\"}, {\"bc\"}}; return s[1][0].length() + x; }).applyAsInt(0)",
    "((IntUnaryOperator) x -> { int[] a = new int[]{4, 5, 6}; return a.length + x; }).applyAsInt(0)",
    "((IntUnaryOperator) x -> { int a[] = {7, 8}; return a[1] + x; }).applyAsInt(0)",
    "((IntUnaryOperator) x -> { Pet[] a = {pets.get(0), pets.get(1)}; return a.length + x; }).applyAsInt(0)",
    "((IntUnaryOperator) x -> { Map.Entry[] a = {Probe.entry(\"a\", 1)}; return a.length + x; }).applyAsInt(0)",
    "1.0",
    "0.1 + 0.2",
    "1.0 / 3.0",
    "1e7",
    "1e-4",
    "1.0E21",
    "Double.MIN_VALUE",
    "Double.MAX_VALUE",
    "0.0",
    "-0.0",
    "Double.NaN",
    "Double.POSITIVE_INFINITY",
    "Double.NEGATIVE_INFINITY",
    "(float)(1.0 / 3.0)",
    "0.1f + 0.2f",
    "Float.MIN_VALUE",
    "Float.MAX_VALUE",
    "-0.0f",
    "Float.NaN",
    "Float.POSITIVE_INFINITY",
    "((IntUnaryOperator) x -> { switch (x) { case 1: return 10; case 2: return 20; default: return 30; } }).applyAsInt(2)",
    "((IntUnaryOperator) x -> { int r = 0; switch (x) { case 1: r += 1; case 2: r += 2; break; default: r = 9; } return r; }).applyAsInt(1)",
    "((ToIntFunction<String>) s -> { int r; switch (s) { case \"a\": r = 1; break; case \"b\": r = 2; break; default: r = 3; } return r; }).applyAsInt(\"zz\")",
    "((Function<Color, String>) c -> { switch (c) { case RED: return \"r\"; case GREEN: return \"g\"; default: return \"b\"; } }).apply(Color.GREEN)",
    "((IntUnaryOperator) x -> { try { return 10 / x; } catch (ArithmeticException e) { return -1; } }).applyAsInt(0)",
    "((IntUnaryOperator) x -> { int r = 0; try { r = x; } finally { r += 1; } return r; }).applyAsInt(5)",
    "((IntUnaryOperator) x -> { try { return x; } finally { if (x > 0) return x + 10; } }).applyAsInt(2)",
    "((IntUnaryOperator) x -> { try { return x; } finally { if (x > 0) return x + 10; } }).applyAsInt(-1)",
    "((IntUnaryOperator) x -> { try { if (x < 0) throw new IllegalStateException(\"e\"); return 3; } catch (IllegalStateException e) { return 4; } finally { finallyRan++; } }).applyAsInt(-1)",
    "finallyRan",
    "((IntUnaryOperator) z -> { int s = 0; for (int i = 0; i < z; i++) { try { if (i == 2) break; s += i; } finally { s += 10; } } return s; }).applyAsInt(5)",
    "((IntUnaryOperator) z -> { int s = 0; for (int i = 0; i < z; i++) { try { if (i == 1) continue; s += i; } finally { s += 10; } } return s; }).applyAsInt(3)",
    "((IntUnaryOperator) x -> { try { throw new IllegalStateException(\"a\"); } finally { return 7; } }).applyAsInt(0)",
    "((IntUnaryOperator) x -> { try { throw new IllegalStateException(\"a\"); } finally { int y = 1; } }).applyAsInt(0)",
    "((IntUnaryOperator) x -> { try { return 10 / x; } catch (ArithmeticException | NullPointerException e) { return 99; } }).applyAsInt(0)",
    "((IntUnaryOperator) x -> { int y = x; try { return y; } finally { y = 99; } }).applyAsInt(5)",
    "((Supplier<String>) () -> { StringBuilder t = new StringBuilder(); try { try { t.append(\"a\"); } finally { t.append(\"b\"); } } finally { t.append(\"c\"); } return t.toString(); }).get()",
    "((IntUnaryOperator) x -> { int s = 0; outer: for (int i = 0; i < x; i++) { for (int j = 0; j < x; j++) { if (i == 1 && j == 1) break outer; s++; } } return s; }).applyAsInt(5)",
    "((IntUnaryOperator) x -> { int s = 0; outer: for (int i = 0; i < 3; i++) { for (int j = 0; j < 3; j++) { if (j == 1) continue outer; s++; } } return s + x; }).applyAsInt(0)",
    "((IntUnaryOperator) x -> { int s = 0; block: { if (x > 0) break block; s = 5; } return s + 1; }).applyAsInt(1)",
    "((IntUnaryOperator) x -> { long[] a = {10L, 20L, 30L}; return (int) a[x]; }).applyAsInt(2)",
    "((IntUnaryOperator) x -> { int[][][] a = {{{1}, {2, 3}}}; return a[0][0][0] + a[0][1][1] + x; }).applyAsInt(4)",
    "((Supplier<Object[]>) () -> new String[]{\"a\", \"b\"}).get().length",
    "((Function<Integer, Integer>) x -> { int[] a = new int[]{x, x + 1, x + 2}; return a[0] + a[2]; }).apply(3).intValue()",
    "((IntUnaryOperator) x -> { int a = 1, b = 2; return a + b + x; }).applyAsInt(3)",
    "((IntUnaryOperator) x -> { int r = 0; for (;;) { r += x; if (r > 10) break; } return r; }).applyAsInt(4)",
    "((IntUnaryOperator) x -> { int r = 0; int i = 0; do { i++; if (i == 2) continue; r += i; } while (i < 4); return r + x; }).applyAsInt(1)",
    "((IntUnaryOperator) x -> { int s = 0; outer: for (int i = 0; i < 2; i++) { for (int j = 0; j < 3; j++) { if (j == 1) continue outer; s += i * 10 + j; } } return s + x; }).applyAsInt(2)",
    "((IntUnaryOperator) x -> { int r = 0; switch (x) { case 1: case 2: r = 7; break; default: r = 8; } return r; }).applyAsInt(2)",
    "((IntUnaryOperator) x -> { int r = 0; switch (x) { default: r = 5; break; case 1: r = 6; break; case 2: r = 7; break; } return r; }).applyAsInt(9)",
    "((Function<Color, String>) c -> { String r; switch (c) { case RED: case GREEN: r = \"rg\"; break; default: r = \"b\"; } return r; }).apply(Color.RED)",
    "((ToIntFunction<String>) s -> { int r = 0; switch (s) { case \"a\": r = 1; default: r += 10; } return r; }).applyAsInt(\"a\")",
    "((IntUnaryOperator) x -> { int s = 0; try { s = 10 / x; } catch (ArithmeticException e) { s = -1; } return s; }).applyAsInt(2)",
    "((IntUnaryOperator) x -> { int s = 0; try { s = 10 / x; } catch (ArithmeticException e) { s = -1; } return s; }).applyAsInt(0)",
    "((IntUnaryOperator) x -> { try { throw new IllegalArgumentException(\"bad \" + x); } catch (IllegalArgumentException e) { return e.getMessage().length(); } }).applyAsInt(12)",
    "((IntUnaryOperator) x -> { try { return 1; } finally { throw new IllegalStateException(\"fin\"); } }).applyAsInt(0)",
    "((IntUnaryOperator) x -> { int r = 0; for (int i = 0; i < 3; i++) { try { if (i == 1) continue; r += i; } finally { r += 10; } } return r; }).applyAsInt(0)",
    "((IntUnaryOperator) x -> { int r = 0; outer: for (int i = 0; i < 3; i++) { try { if (i == 1) break outer; r += i; } finally { r += 5; } } return r; }).applyAsInt(0)",
    "((IntUnaryOperator) x -> { int y = x; try { try { throw new IllegalStateException(\"a\"); } finally { y += 2; } } catch (IllegalStateException e) { return y; } }).applyAsInt(3)",
    "((Supplier<String>) () -> { StringBuilder t = new StringBuilder(); try { try { t.append(\"1\"); } finally { t.append(\"2\"); } } catch (RuntimeException e) { t.append(\"x\"); } finally { t.append(\"3\"); } return t.toString(); }).get()",
    "((IntUnaryOperator) x -> { try { return 10 / x; } catch (RuntimeException e) { return 99; } }).applyAsInt(0)",
    "((IntUnaryOperator) x -> !(x > 2) ? 1 : 0).applyAsInt(1)",
    "((IntUnaryOperator) x -> ((x > 0) & (x < 5)) ? 1 : 0).applyAsInt(3)",
    "((IntUnaryOperator) x -> ((x > 0) | (x < -5)) ? 1 : 0).applyAsInt(-2)",
    "((IntUnaryOperator) x -> ((x > 0) ^ (x < 5)) ? 1 : 0).applyAsInt(3)",
    "((IntUnaryOperator) x -> x % 3).applyAsInt(-7)",
    "((LongUnaryOperator) x -> x >>> 60).applyAsLong(-1L)",
    "((IntUnaryOperator) x -> { char c = (char) (x + 65); return c + 1; }).applyAsInt(1)",
    "((DoublePredicate) d -> d == d).test(Double.NaN)",
    "((DoublePredicate) d -> d < 1.0).test(Double.NaN)",
    "((DoublePredicate) d -> d >= 1.0).test(Double.NaN)",
    "((Predicate<Object>) o -> o instanceof String[]).test(new String[]{\"a\"})",
    "((Predicate<Object>) o -> o instanceof List).test(names)",
    "((Supplier<String>) () -> String.class.getName()).get()",
    "((Supplier<String>) () -> int[].class.getName()).get()",
    "((Function<Object, List<String>>) o -> (List<String>) o).apply(names).size()",
    "((IntUnaryOperator) x -> { int[][] a = new int[2][3]; return a.length + a[0].length + x; }).applyAsInt(1)",
    "((IntUnaryOperator) x -> { int[][] a = new int[2][]; return (a[0] == null ? 1 : 0) + x; }).applyAsInt(2)",
    "((IntUnaryOperator) x -> { int[] a = {x, x + 1, x + 2}; return a[2] - a[0]; }).applyAsInt(5)",
    "((IntBinaryOperator) (a, b) -> max(a, b) + n).applyAsInt(3, 9)",
    "((IntUnaryOperator) x -> { int s = 0; int v = x; while (v > 0) { s += v; v--; } return s; }).applyAsInt(4)",
    "((IntUnaryOperator) x -> { int r = 0; for (int i = 0; i < x; i++) { if (i == 2) continue; r += i; } return r; }).applyAsInt(5)",
    "((IntUnaryOperator) x -> { ; return x + 1; }).applyAsInt(5)",
    "Probe.runConsumer(s -> { if (s.isEmpty()) return; }, \"x\")",
    "((IntUnaryOperator) x -> { int y = x; { int z = y + 1; y = z * 2; } return y; }).applyAsInt(3)",
    "((IntUnaryOperator) x -> { int z = x; int s = 0; outer: do { s += z; z--; if (z == 0) break outer; } while (z > 0); return s; }).applyAsInt(3)",
    "((IntUnaryOperator) x -> { switch (x) { case 1: { int y = 5; return y; } default: return 0; } }).applyAsInt(1)",
    "((IntUnaryOperator) x -> { int s = 0; switch (x) { case 1: s += 1; case 2: s += 2; break; default: s = -1; } return s; }).applyAsInt(2)",
    "((IntUnaryOperator) x -> { int s = 0; switch (x) { case 1: s += 1; case 2: s += 2; default: s += 4; } return s; }).applyAsInt(1)",
    "((IntUnaryOperator) x -> { int[][] m = {{1, 2}, {3, 4}}; int s = 0; for (int[] row : m) { for (int v : row) s += v; } return s + x; }).applyAsInt(1)",
    "((Supplier<String>) () -> { String s = \"abc\"; return s.substring(1, 2) + s.charAt(0); }).get()",
    "((IntUnaryOperator) x -> { int r = x; r <<= 2; r >>= 1; r |= 1; r &= 15; r ^= 3; return r; }).applyAsInt(5)",
    "((IntUnaryOperator) x -> { int[] a = {1, 2, 3}; a[1] = x; a[1] += 2; return a[0] + a[1]; }).applyAsInt(4)",
    "((IntUnaryOperator) x -> x++ + x++).applyAsInt(2)",
    "((IntUnaryOperator) x -> ++x + x--).applyAsInt(2)",
    "((IntUnaryOperator) x -> { return x > 2 ? (x > 4 ? 10 : 20) : 30; }).applyAsInt(3)",
    "((Function<String, String>) s -> s == null ? \"null\" : s.toUpperCase()).apply(null)",
    "((IntUnaryOperator) x -> { Integer v = x; return v + 1; }).applyAsInt(5)",
    "((IntUnaryOperator) x -> { Integer a = 1000; Integer b2 = 1000; return (a == b2 ? 1 : 0) + x; }).applyAsInt(0)",
    "((IntUnaryOperator) x -> { Integer a = 1000; return (a == 1000 ? 1 : 0) + x; }).applyAsInt(0)",
    "((IntUnaryOperator) x -> { int y = x; y -= 10; return y; }).applyAsInt(3)",
    "((Function<Object, String>) o -> String.valueOf(o)).apply(12)",
    "((IntUnaryOperator) x -> { String s = \"v\" + x + true + 'c' + 1.5; return s.length(); }).applyAsInt(2)",
    "((IntUnaryOperator) x -> { String s = null; s += \"a\"; return s.length() + x; }).applyAsInt(1)",
    "((IntUnaryOperator) x -> { int[] a = null; return a == null ? x : 0; }).applyAsInt(5)",
    "((IntUnaryOperator) x -> { String s = x == 1 ? \"a\" : x == 2 ? \"bb\" : \"ccc\"; return s.length(); }).applyAsInt(2)",
    "((ToIntFunction<Object>) o -> ((String) o).length()).applyAsInt(\"hello\")",
    "((IntUnaryOperator) x -> { try { return Integer.parseInt(\"\" + x); } catch (NumberFormatException e) { return -1; } }).applyAsInt(42)",
    "((IntUnaryOperator) x -> { try { return Integer.parseInt(\"bad\" + x); } catch (NumberFormatException e) { return -1; } }).applyAsInt(1)",
    "((IntUnaryOperator) x -> inherited + x).applyAsInt(1)",
    "((IntUnaryOperator) x -> super.inherited + x).applyAsInt(1)",
    "((Function<String, String>) Probe.SubBoxes.Item::echo).apply(\"h\")",
    "((DoubleSupplier) () -> { double[] d = {1, 2.5, 'a'}; return d[2]; }).getAsDouble()",
    "((DoubleSupplier) () -> { double[] d = {1, 2.5, ch}; return d[0] + d[1] + d[2]; }).getAsDouble()",
    "((LongSupplier) () -> { long[] l = {1, n, ch, byteVal, sh, big}; return l[0] + l[1] + l[2] + l[3] + l[4] + l[5]; }).getAsLong()",
    "((DoubleSupplier) () -> { float[] f = {1, ch, n, byteVal, sh, big, 2.5f}; return f[0] + f[2] + f[5] + f[6]; }).getAsDouble()",
    "((DoubleSupplier) () -> { double[][] d = {{1, 2.5, 'a'}, {n, big, 3.5f}}; return d[0][2] + d[1][0] + d[1][1] + d[1][2]; }).getAsDouble()",
    "((LongSupplier) () -> { long[][] l = {{1, n, ch}, {byteVal, sh, big}}; return l[0][2] + l[1][0] + l[1][2]; }).getAsLong()",
    "((DoubleSupplier) () -> (new double[]{1, 'a', n})[1]).getAsDouble()",
    "((LongSupplier) () -> { long[][] l = new long[][]{{1, ch}, {n, byteVal}}; return l[0][1] + l[1][0] + l[1][1]; }).getAsLong()",
    "((IntSupplier) () -> { int[] a = {byteVal, sh, ch, n}; return a[0] + a[1] + a[2] + a[3]; }).getAsInt()",
    "((IntSupplier) () -> { Byte b = 1; Short s = 2; Character c = 65; Object o = 1; return b + s + c + (Integer) o; }).getAsInt()",
    "((Supplier<String>) () -> { Object o = 1; Long x = 1L + n; Double d = 1.0 + 'a'; Character c = 65; Byte b = 1; Short s = 2; return o.getClass().getSimpleName() + \":\" + x + \":\" + d + \":\" + c + \":\" + b + \":\" + s; }).get()",
    "((LongSupplier) () -> { Long x = 1L + n; return x; }).getAsLong()",
    "((IntSupplier) () -> { Object o = 'a'; return o.hashCode(); }).getAsInt()",
    "((IntSupplier) () -> { Number num = 1; return num.intValue(); }).getAsInt()",
    "((IntSupplier) () -> { this.base = 'A'; int r = this.base; this.base = 10; return r; }).getAsInt()",
    "((IntSupplier) () -> { Sub s = new Sub(); s.field = 'A'; return s.field; }).getAsInt()",
    "((IntSupplier) () -> { Sub.staticField = 'B'; int r = Sub.staticField; Sub.staticField = 11; return r; }).getAsInt()",
    "((IntSupplier) () -> { Sub s = new Sub(); s.field += 'a'; return s.field; }).getAsInt()",
    "((Supplier<String>) () -> { float f = 1; f += 2.5; return \"\" + f; }).get()",
    "((IntSupplier) () -> { byte b = 1; b += 2; return b; }).getAsInt()",
    "((DoubleSupplier) () -> { double d = 1; d += 'a'; return d; }).getAsDouble()",
    "((IntSupplier) () -> { int i = 1; i += big; return i; }).getAsInt()",
    "((IntSupplier) () -> { byte b = 120; b += 10; return b; }).getAsInt()",
    "((DoubleSupplier) () -> { double[] d = new double[2]; d[0] = 'a'; d[1] = n; return d[0] + d[1]; }).getAsDouble()",
    "((Supplier<String>) () -> { Object[] objects = {1, 2.5, 'a', true, 1L, 2.0f, (byte) 1, (short) 1}; return objects[0].getClass().getSimpleName() + \":\" + objects[1].getClass().getSimpleName() + \":\" + objects[2].getClass().getSimpleName() + \":\" + objects[3].getClass().getSimpleName() + \":\" + objects[4].getClass().getSimpleName() + \":\" + objects[5].getClass().getSimpleName() + \":\" + objects[6].getClass().getSimpleName() + \":\" + objects[7].getClass().getSimpleName(); }).get()",
    "((IntSupplier) () -> { Byte[] bytes = {1, 2, (byte) 3}; Character[] chars = {65, 'a'}; return bytes[0] + bytes[1] + bytes[2] + chars[0] + chars[1]; }).getAsInt()",
    "((IntUnaryOperator) x -> byteVal).applyAsInt(0)",
    "((LongSupplier) () -> ch).getAsLong()",
    "((Supplier<Character>) () -> 65).get().charValue()",
    "((Supplier<Byte>) () -> 1).get().byteValue()",
    "((LongSupplier) () -> Math.max(1, big)).getAsLong()",
    "((DoubleSupplier) () -> Math.sqrt(n)).getAsDouble()",
    "((Supplier<String>) () -> String.format(\"%d:%s\", 1, 'a')).get()",
    "((Supplier<String>) () -> Probe.ident(1).getClass().getSimpleName()).get()",
    "((Supplier<String>) () -> new String(new char[]{'a', ch})).get()",
    "((DoubleSupplier) () -> { boolean f = n > 0; double v = f ? 1 : 2.5; return v; }).getAsDouble()",
    "((Supplier<String>) () -> { Object o = n > 0 ? 1 : \"s\"; return o.toString(); }).get()",
    "((DoubleSupplier) () -> { double v; switch (n) { case 4: v = 1; break; default: v = 2.5; } return v; }).getAsDouble()",
    "((Supplier<String>) () -> { Object v; switch (n) { case 4: v = 1; break; default: v = \"s\"; } return v.toString(); }).get()",
    "((IntSupplier) () -> new StringBuilder(\"abcdef\").length()).getAsInt()",
    "((Supplier<Character>) () -> new StringBuilder(\"abc\").charAt(1)).get().charValue()",
    "((Supplier<String>) () -> new StringBuilder(\"abcdef\").substring(2, 4)).get()",
    "((Supplier<String>) () -> { StringBuilder b = new StringBuilder(\"abc\"); b.setCharAt(1, 'Z'); return b.toString(); }).get()",
    "((IntSupplier) () -> new StringBuffer(\"hello\").length()).getAsInt()",
    "((Function<StringBuilder, Integer>) StringBuilder::length).apply(new StringBuilder(\"abc\")).intValue()",
    "((ToIntFunction<StringBuilder>) StringBuilder::length).applyAsInt(new StringBuilder(\"abcd\"))",
    "((BiFunction<StringBuilder, Integer, Character>) StringBuilder::charAt).apply(new StringBuilder(\"xyz\"), 2).charValue()",
    "((IntSupplier) () -> new Sub().value()).getAsInt()",
    "((Function<Sub, Integer>) Sub::value).apply(new Sub()).intValue()",
    "((ToIntFunction<Sub>) Sub::value).applyAsInt(new Sub())",
    "((IntSupplier) () -> Sub.staticValue()).getAsInt()",
    "((IntSupplier) Sub::staticValue).getAsInt()",
    "((Function<Integer, Integer>) new Sub()::add).apply(5).intValue()",
    "((BiFunction<Sub, Integer, Integer>) Sub::add).apply(new Sub(), 5).intValue()",
    "((Supplier<String>) () -> { Sub s = new Sub(); return \"\" + s.field + \":\" + s.value() + \":\" + Sub.staticField + \":\" + Sub.staticValue(); }).get()",
    "((IntSupplier) () -> { Byte b = 1; b++; return b; }).getAsInt()",
    "((IntSupplier) () -> { Short s = 2; s++; return s; }).getAsInt()",
    "((IntSupplier) () -> { Character c = 'a'; c++; return c; }).getAsInt()",
    "((LongSupplier) () -> { Long l = 1L; l += 2; return l; }).getAsLong()",
    "((IntSupplier) () -> { Integer i = 1; i += 2; return i; }).getAsInt()",
    "((DoubleSupplier) () -> { Double d = 1.0; d += 2; return d; }).getAsDouble()",
    "((Supplier<String>) () -> { Object o = n > 0 ? 1 : 2.0; return o.getClass().getSimpleName() + \":\" + o; }).get()",
    "((Supplier<String>) () -> { Boolean z = true; Object o = false; return z + \":\" + o.getClass().getSimpleName(); }).get()",
];

const MODERN17_EXPRESSIONS: &[&str] = &[
    "((IntUnaryOperator) x -> { var y = x + n; y += 2; return y; }).applyAsInt(2)",
    "pets.stream().map(Pet::getName).sorted().toList().toString()",
    "((Function<String, Integer>) s -> List.of(s, s).size()).apply(\"a\").intValue()",
    "((IntUnaryOperator) x -> { int r = 0; switch (x) { case 1 -> r = 5; case 2 -> r = 6; default -> r = 7; } return r; }).applyAsInt(2)",
    "((IntUnaryOperator) x -> switch (x) { case 1 -> 10; case 2 -> 20; default -> 30; }).applyAsInt(2)",
    "((IntUnaryOperator) x -> switch (x) { case 1: yield 4; case 2: yield 5; default: yield 6; }).applyAsInt(2)",
    "((IntUnaryOperator) x -> switch (x) { case 1: case 2: yield 7; default: yield 8; }).applyAsInt(2)",
    "((ToIntFunction<String>) s -> switch (s) { case \"a\" -> 1; case \"b\" -> 2; default -> 3; }).applyAsInt(\"b\")",
    "((Function<Color, String>) c -> switch (c) { case RED -> \"r\"; case GREEN -> \"g\"; case BLUE -> \"b\"; }).apply(Color.BLUE)",
    "((ToIntFunction<Object>) o -> o instanceof String s ? s.length() : -1).applyAsInt(\"abc\")",
    "((ToIntFunction<Object>) o -> o instanceof String s && s.length() > 2 ? s.length() : 0).applyAsInt(\"abcd\")",
    "((Function<Object, String>) o -> o instanceof Integer i ? \"i\" + i : \"o\").apply(5)",
    "((ToIntFunction<Object>) o -> o instanceof String s ? s.length() : o instanceof Integer i ? i : 0).applyAsInt(7)",
    "((Supplier<Integer>) () -> Map.of(\"a\", 1, \"b\", 2).size()).get().intValue()",
    "((IntUnaryOperator) x -> { int r = 0; switch (x) { case 1 -> { r = 5; } default -> r = 6; } return r; }).applyAsInt(1)",
    "((IntUnaryOperator) x -> { switch (x) { case 1 -> { return 5; } default -> { return 6; } } }).applyAsInt(1)",
    "((IntUnaryOperator) x -> switch (x) { case 1 -> switch (x + 1) { case 2 -> 10; default -> 0; }; default -> 20; }).applyAsInt(1)",
    "((IntUnaryOperator) x -> switch (x) { case 1 -> { int y = x * 2; yield y + 1; } default -> { yield 0; } }).applyAsInt(1)",
    "((IntUnaryOperator) x -> { try { return switch (x) { case 0 -> throw new IllegalStateException(\"z\"); default -> 5; }; } catch (IllegalStateException e) { return -1; } }).applyAsInt(0)",
    "((ToIntFunction<String>) s -> switch (s) { case \"a\": case \"b\": yield 7; default: yield 9; }).applyAsInt(\"b\")",
    "((Function<Color, Integer>) c -> switch (c) { case RED -> 1; case GREEN -> 2; case BLUE -> 3; }).apply(Color.GREEN).intValue()",
    "((ToIntFunction<String>) s -> switch (s) { case \"a\" -> 1; default -> { int v = s.length(); yield v + 1; } }).applyAsInt(\"xyz\")",
    "((Function<Integer, Integer>) x -> switch (x) { case 1, 2, 3 -> 10; default -> 20; }).apply(2).intValue()",
    "((ToIntFunction<Object>) o -> { Object v = o; if (v instanceof String s && !s.isEmpty()) return s.length(); return -1; }).applyAsInt(\"abc\")",
    "((Function<Object, String>) o -> o instanceof Integer i ? \"I\" + i : o instanceof String s ? \"S\" + s : \"O\").apply(\"a\")",
    "((Function<Object, String>) o -> { if (o instanceof String s) { return s + s.length(); } else if (o instanceof Integer i) { return \"i\" + i; } return \"none\"; }).apply(42)",
    "pets.stream().map(p -> p).filter(p -> ((Object) p.getName()) instanceof String s && s.length() > 2).count()",
    "((Function<String, Integer>) s -> List.of(s).size()).apply(\"a\").intValue()",
    "((Supplier<Integer>) () -> pets.stream().map(Pet::getName).toList().size()).get().intValue()",
    "((ToIntFunction<Object>) o -> { if (o instanceof String s) { return s.length(); } return -1; }).applyAsInt(\"xy\")",
    "((ToIntFunction<Object>) o -> { if (!(o instanceof String s)) { return -1; } return s.length(); }).applyAsInt(\"xyz\")",
    "((DoubleSupplier) () -> { double v = switch (n) { case 4 -> 1; default -> 2.5; }; return v; }).getAsDouble()",
    "((LongSupplier) () -> { long v = switch (n) { case 4 -> 1; default -> big; }; return v; }).getAsLong()",
    "((Supplier<String>) () -> { Object v = switch (n) { case 4 -> 1; default -> \"s\"; }; return v.toString(); }).get()",
];

const MODERN21_EXPRESSIONS: &[&str] = &[
    "((ToIntFunction<String>) s -> switch (s) { case \"a\" -> 1; case null, default -> -5; }).applyAsInt(null)",
    "((ToIntFunction<String>) s -> switch (s) { case null -> -1; default -> 2; }).applyAsInt(\"x\")",
    "((ToIntFunction<String>) s -> switch (s) { case null -> -1; case \"a\" -> 1; default -> 0; }).applyAsInt(null)",
];

const EXTRA_SOURCES: &[(&str, &str)] = &[(
    "hidden/Sub.java",
    r#"package hidden;
class HiddenBase {
    public int field = 7;
    public static int staticField = 11;
    public int value() { return field + 1; }
    public int add(int x) { return field + x; }
    public static int staticValue() { return 9; }
}
public class Sub extends HiddenBase {}
"#,
)];

fn probe_source(expressions: &[&str], print_lines: bool) -> String {
    let mut prints = String::new();
    if print_lines {
        for (index, expression) in expressions.iter().enumerate() {
            prints.push_str(&format!(
                "        try {{ System.out.println(\"{index}\\t\" + String.valueOf({expression})); }} catch (Throwable t) {{ System.out.println(\"{index}\\t!\" + t.getClass().getName() + \": \" + t.getMessage()); }}\n"
            ));
        }
    }
    format!(
        r#"package probe;

import java.util.*;
import java.util.function.*;
import java.util.stream.*;
import static java.lang.Math.max;
import hidden.Sub;

public class Probe extends Base {{
    private int base = 10;
    private int finallyRan = 0;
    private String tag = "T";
    static int staticBase = 3;
    enum Color {{ RED, GREEN, BLUE }}
    static class Boxes {{
        static class Item {{
            static String label() {{ return "item"; }}
            static String echo(String s) {{ return "E:" + s; }}
        }}
    }}
    static class SubBoxes extends Boxes {{}}
    static <K, V> Map.Entry<K, V> entry(K k, V v) {{ return new AbstractMap.SimpleEntry<>(k, v); }}
    static <K, V> Map<K, V> map2(K k1, V v1, K k2, V v2) {{
        Map<K, V> m = new HashMap<>();
        m.put(k1, v1);
        m.put(k2, v2);
        return m;
    }}
    static String runConsumer(Consumer<String> c, String s) {{
        c.accept(s);
        return "ok";
    }}
    private static int staticSecret(int x) {{ return x * 2 + 1; }}
    private int secretAdd(int x) {{ return base + x; }}
    static String helper(String s) {{ return "H:" + s; }}
    static int sum(int... xs) {{ int t = 0; for (int x : xs) t += x; return t; }}
    static <T> T ident(T x) {{ return x; }}
    static int fail(int x) {{ if (x == 0) throw new IllegalArgumentException("zero"); return x; }}
    private int secretFail(int x) {{ if (x == 0) throw new IllegalStateException("secret"); return x; }}
    static class Pet {{
        private final String name;
        private final int age;
        Pet(String name, int age) {{ this.name = name; this.age = age; }}
        String getName() {{ return name; }}
        int getAge() {{ return age; }}
        public String toString() {{ return name + ":" + age; }}
    }}
    public static void main(String[] args) {{ new Probe().run(); }}
    String describe(int x) {{ return tag + x; }}
    void run() {{
        int n = 4;
        long big = 100L;
        byte byteVal = 2;
        short sh = 3;
        char ch = 'A';
        String greeting = "hi";
        List<Pet> pets = new ArrayList<>();
        pets.add(new Pet("rex", 5));
        pets.add(new Pet("mia", 2));
        pets.add(new Pet("bo", 7));
        Map<String, Integer> scores = new HashMap<>();
        scores.put("a", 1);
        scores.put("b", 2);
        int[] nums = {{1, 2, 3, 4, 5}};
        List<String> names = new ArrayList<>(Arrays.asList("alpha", "beta", "gamma"));
        IntUnaryOperator stored = x -> x + n;
        int marker = 0; // BREAK
{prints}    }}
}}

class Base {{
    protected int inherited = 7;
    int baseMethod() {{ return 3; }}
}}
"#
    )
}

fn run_expected(jdk: &Path, program: &Program) -> Vec<String> {
    let output = Command::new(java_exe(jdk))
        .arg("-cp")
        .arg(&program.classes)
        .arg("probe.Probe")
        .output()
        .expect("expected program runs");
    assert!(
        output.status.success(),
        "expected program failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_owned)
        .collect()
}

fn normalize_debugger_result(result: &str) -> String {
    if result.starts_with('"') && result.ends_with('"') && result.len() >= 2 {
        result[1..result.len() - 1].to_owned()
    } else {
        result.to_owned()
    }
}

fn verify_expressions(jdk: &Path, name: &str, expressions: &[&str]) {
    let source = probe_source(expressions, false);
    let expected_source = probe_source(expressions, true);
    let program = build_program_in(jdk, &format!("{name}-debug"), &source, EXTRA_SOURCES);
    let expected_program = build_program_in(
        jdk,
        &format!("{name}-expected"),
        &expected_source,
        EXTRA_SOURCES,
    );
    let expected = run_expected(jdk, &expected_program);
    assert_eq!(expected.len(), expressions.len(), "expected output lines");
    let java = JavaProcess::start(jdk, &program.classes, "probe.Probe", true);
    let mut lsp = Lsp::start(&program.dir);
    let mut dap = attach(&mut lsp, java.port, &program.dir);
    let break_line = line_of(&source, "// BREAK");
    let source_path = program.source.to_string_lossy().replace('\\', "/");
    let set = dap.ok(
        "setBreakpoints",
        json!({"source": {"path": source_path}, "breakpoints": [{"line": break_line}]}),
    );
    assert_eq!(set["breakpoints"][0]["line"], break_line, "{set}");
    dap.ok("configurationDone", json!({}));
    let stopped = dap.wait_stopped("breakpoint", Duration::from_secs(30));
    let thread = stopped["threadId"].as_i64().unwrap();
    let (frame, _) = top_frame(&mut dap, thread);
    let mut failures = Vec::new();
    for (index, expression) in expressions.iter().enumerate() {
        let answer = evaluate_text(&mut dap, frame, expression);
        let expected_line = &expected[index];
        let expected_value = expected_line
            .split_once('\t')
            .map(|(_, value)| value.to_owned())
            .unwrap_or_default();
        if answer["success"] == true {
            let result = answer["body"]["result"].as_str().unwrap_or_default();
            let normalized = normalize_debugger_result(result);
            if expected_value.starts_with('!') {
                failures.push(format!(
                    "#{index} {expression}\n  expected error {expected_value}\n  got success {normalized:?}"
                ));
            } else if normalized != expected_value {
                failures.push(format!(
                    "#{index} {expression}\n  expected {expected_value:?}\n  got {normalized:?} ({answer})"
                ));
            }
        } else {
            let message = answer["message"].as_str().unwrap_or_default();
            if expected_value.starts_with('!') {
                let expected_message = expected_value.trim_start_matches('!');
                if message != expected_message {
                    failures.push(format!(
                        "#{index} {expression}\n  expected error {expected_message:?}\n  got error {message:?}"
                    ));
                }
            } else {
                failures.push(format!(
                    "#{index} {expression}\n  expected {expected_value:?}\n  got error {message:?}"
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} expressions diverged on {}:\n{}",
        failures.len(),
        expressions.len(),
        name,
        failures.join("\n")
    );
    dap.ok("disconnect", json!({"terminateDebuggee": true}));
}

#[test]
fn lambda_expressions_match_compiled_java() {
    let Some(jdk) = find_jdk(None) else {
        eprintln!("lambda debugger tests skipped: no JDK");
        return;
    };
    let mut all: Vec<&str> = JAVA8_EXPRESSIONS.to_vec();
    all.extend_from_slice(MODERN17_EXPRESSIONS);
    all.extend_from_slice(MODERN21_EXPRESSIONS);
    verify_expressions(&jdk, "expressions", &all);
}

#[test]
fn lambda_expressions_match_on_java_8_17_21_and_25() {
    let mut available: Vec<(u32, PathBuf)> = Vec::new();
    for version in [8u32, 17, 21, 25] {
        if let Some(jdk) = find_jdk(Some(version)) {
            available.push((version, jdk));
        } else {
            eprintln!("JDK {version} not available, skipped");
        }
    }
    if available.is_empty() {
        eprintln!("no JDK versions available");
        return;
    }
    std::thread::scope(|scope| {
        let handles: Vec<_> = available
            .into_iter()
            .map(|(version, jdk)| {
                scope.spawn(move || {
                    let mut list: Vec<&str> = JAVA8_EXPRESSIONS.to_vec();
                    if version >= 17 {
                        list.extend_from_slice(MODERN17_EXPRESSIONS);
                    }
                    if version >= 21 {
                        list.extend_from_slice(MODERN21_EXPRESSIONS);
                    }
                    verify_expressions(&jdk, &format!("jdk-{version}"), &list);
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("JDK expression matrix panicked");
        }
    });
}

const CONDITION_PROGRAM: &str = r#"package probe;

import java.util.function.IntUnaryOperator;

public class Probe {
    public static void main(String[] args) { new Probe().run(); }
    void run() {
        int total = 0;
        for (int i = 0; i < 4; i++) {
            int logged = i; // LOG
            int checked = i; // COND
            total += checked;
        }
        for (int j = 0; j < 100; j++) {
            int hot = j; // HOT
        }
        System.out.println(total);
    }
}
"#;

#[test]
fn breakpoint_conditions_and_log_messages_use_lambdas() {
    let Some(jdk) = find_jdk(None) else {
        eprintln!("lambda condition test skipped: no JDK");
        return;
    };
    let program = build_program_in(&jdk, "conditions", CONDITION_PROGRAM, &[]);
    let java = JavaProcess::start(&jdk, &program.classes, "probe.Probe", true);
    let mut lsp = Lsp::start(&program.dir);
    let mut dap = attach(&mut lsp, java.port, &program.dir);
    let source = program.source.to_string_lossy().replace('\\', "/");
    let log_line = line_of(CONDITION_PROGRAM, "// LOG");
    let cond_line = line_of(CONDITION_PROGRAM, "// COND");
    let hot_line = line_of(CONDITION_PROGRAM, "// HOT");
    dap.ok(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [
            {
                "line": log_line,
                "logMessage": "triple={((IntUnaryOperator) (x -> x * 3)).applyAsInt(i)}"
            },
            {
                "line": cond_line,
                "condition": "((IntUnaryOperator) (x -> x * 2)).applyAsInt(i) == 6"
            }
        ]}),
    );
    dap.ok("configurationDone", json!({}));
    let stopped = dap.wait_stopped("breakpoint", Duration::from_secs(30));
    let thread = stopped["threadId"].as_i64().unwrap();
    let (frame, _) = top_frame(&mut dap, thread);
    let vars = dap.ok("scopes", json!({"frameId": frame}));
    let mut all = Vec::new();
    for scope in vars["scopes"].as_array().unwrap() {
        let reference = scope["variablesReference"].as_i64().unwrap_or(0);
        if reference == 0 {
            continue;
        }
        let values = dap.ok(
            "variables",
            json!({"variablesReference": reference, "start": 0, "count": 0}),
        );
        all.extend(values["variables"].as_array().unwrap().iter().cloned());
    }
    let i_value = all
        .iter()
        .find(|variable| variable["name"] == "i")
        .and_then(|variable| variable["value"].as_str())
        .unwrap_or_default()
        .to_owned();
    assert_eq!(
        i_value, "3",
        "condition breakpoint stopped at i={i_value}: {all:?}"
    );
    let outputs: Vec<String> = dap
        .events
        .iter()
        .filter(|event| event["event"] == "output")
        .filter_map(|event| event["body"]["output"].as_str().map(str::to_owned))
        .collect();
    for expected in ["triple=0", "triple=3", "triple=6", "triple=9"] {
        assert!(
            outputs.iter().any(|text| text.contains(expected)),
            "missing {expected} in log outputs {outputs:?}"
        );
    }
    // A hot loop with the same lambda condition: the generated class is cached
    // and reused for every hit.
    dap.ok(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [
            {
                "line": hot_line,
                "condition": "((IntUnaryOperator) (x -> x + 1)).applyAsInt(j) == 97"
            }
        ]}),
    );
    dap.ok("continue", json!({"threadId": thread}));
    let stopped = dap.wait_stopped("breakpoint", Duration::from_secs(30));
    let thread = stopped["threadId"].as_i64().unwrap();
    let (frame, _) = top_frame(&mut dap, thread);
    let eval = evaluate_text(&mut dap, frame, "j");
    assert_eq!(eval["success"], true, "{eval}");
    assert_eq!(eval["body"]["result"], "96", "{eval}");
    // Evaluate the same watch expression repeatedly: the cached class is reused.
    for _ in 0..25 {
        let answer = evaluate_text(
            &mut dap,
            frame,
            "((IntUnaryOperator) x -> x + j).applyAsInt(1)",
        );
        assert_eq!(answer["success"], true, "{answer}");
        assert_eq!(answer["body"]["result"], "97", "{answer}");
    }
    // Unsupported constructs produce a message naming the construct.
    let unsupported = evaluate_text(
        &mut dap,
        frame,
        "((Function<Integer, Integer>) x -> switch (x) { default -> 1; }).apply(1)",
    );
    assert_eq!(unsupported["success"], false, "{unsupported}");
    assert!(
        unsupported["message"]
            .as_str()
            .unwrap_or_default()
            .contains("switch"),
        "{unsupported}"
    );
    dap.ok("disconnect", json!({"terminateDebuggee": true}));
}

const MODULE_PROGRAM: &str = r#"package probe;

import java.util.*;
import java.util.function.*;
import java.util.stream.*;

public class Probe {
    private int base = 10;
    private int twice(int x) { return x * 2; }
    public static void main(String[] args) { new Probe().run(); }
    void run() {
        int n = 3;
        List<String> names = new ArrayList<>(Arrays.asList("alpha", "beta", "gamma"));
        int marker = 0; // BREAK
        System.out.println(names.size() + n);
    }
}
"#;

fn build_module_program(jdk: &Path, name: &str, source: &str) -> Program {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("debugger-lambda")
        .join(name);
    let _ = fs::remove_dir_all(&dir);
    let src = dir.join("src");
    fs::create_dir_all(src.join("probe")).unwrap();
    fs::write(
        src.join("module-info.java"),
        "module probe { exports probe; }\n",
    )
    .unwrap();
    let source_path = src.join("probe/Probe.java");
    fs::write(&source_path, source).unwrap();
    let classes = dir.join("classes");
    fs::create_dir_all(&classes).unwrap();
    let output = Command::new(javac_exe(jdk))
        .args([
            "-g",
            "-d",
            &classes.display().to_string(),
            &src.join("module-info.java").display().to_string(),
            &source_path.display().to_string(),
        ])
        .output()
        .expect("javac runs");
    assert!(
        output.status.success(),
        "module javac failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Program {
        dir,
        classes,
        source: source_path,
    }
}

fn start_module_jvm(jdk: &Path, classes: &Path, module_main: &str) -> JavaProcess {
    let mut child = Command::new(java_exe(jdk))
        .arg("-agentlib:jdwp=transport=dt_socket,server=y,suspend=y,address=127.0.0.1:0")
        .arg("--module-path")
        .arg(classes)
        .arg("-m")
        .arg(module_main)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("java module starts");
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
    std::thread::spawn(move || {
        let mut sink = Vec::new();
        let _ = reader.read_to_end(&mut sink);
    });
    std::thread::spawn(move || {
        let mut sink = Vec::new();
        let mut stderr = stderr;
        let _ = stderr.read_to_end(&mut sink);
    });
    JavaProcess { child, port }
}

#[test]
fn lambdas_work_in_a_named_module() {
    let mut tested = 0;
    for version in [25u32, 17] {
        let Some(jdk) = find_jdk(Some(version)) else {
            continue;
        };
        tested += 1;
        let program = build_module_program(&jdk, &format!("module-{version}"), MODULE_PROGRAM);
        let java = start_module_jvm(&jdk, &program.classes, "probe/probe.Probe");
        let mut lsp = Lsp::start(&program.dir);
        let mut dap = attach(&mut lsp, java.port, &program.dir);
        let source = program.source.to_string_lossy().replace('\\', "/");
        let break_line = line_of(MODULE_PROGRAM, "// BREAK");
        dap.ok(
            "setBreakpoints",
            json!({"source": {"path": source}, "breakpoints": [{"line": break_line}]}),
        );
        dap.ok("configurationDone", json!({}));
        let stopped = dap.wait_stopped("breakpoint", Duration::from_secs(20));
        let thread = stopped["threadId"].as_i64().unwrap();
        let (frame, _) = top_frame(&mut dap, thread);
        let checks = [
            ("((IntUnaryOperator) x -> x + n + base).applyAsInt(4)", "17"),
            ("((IntUnaryOperator) this::twice).applyAsInt(5)", "10"),
            (
                "names.stream().filter(s -> s.length() > 4).map(String::toUpperCase).collect(Collectors.joining(\",\"))",
                "\"ALPHA,GAMMA\"",
            ),
        ];
        for (expression, expected) in checks {
            let answer = evaluate_text(&mut dap, frame, expression);
            assert_eq!(
                answer["success"], true,
                "module JDK {version} expression {expression}: {answer}"
            );
            let result =
                normalize_debugger_result(answer["body"]["result"].as_str().unwrap_or_default());
            assert_eq!(
                result,
                expected.trim_matches('"'),
                "module JDK {version} expression {expression}: {answer}"
            );
        }
        dap.ok("disconnect", json!({"terminateDebuggee": true}));
    }
    if tested == 0 {
        eprintln!("no JDK for module test");
    }
}

const PRIVATE_NESTED_PROGRAM: &str = r#"package probe;

import java.util.function.*;

public class Probe {
    private static class Inner {
        private int value = 5;
        private int secret(int x) { return value + x; }
        int work() {
            int k = 3;
            int marker = 0; // BREAK
            return value + k + marker;
        }
    }
    public static void main(String[] args) { new Inner().work(); }
}
"#;

#[test]
fn lambdas_inside_a_private_nested_class_access_private_members() {
    let Some(jdk) = find_jdk(None) else {
        eprintln!("private nested lambda test skipped: no JDK");
        return;
    };
    let program = build_program_in(&jdk, "private-nested", PRIVATE_NESTED_PROGRAM, &[]);
    let java = JavaProcess::start(&jdk, &program.classes, "probe.Probe", true);
    let mut lsp = Lsp::start(&program.dir);
    let mut dap = attach(&mut lsp, java.port, &program.dir);
    let source = program.source.to_string_lossy().replace('\\', "/");
    let break_line = line_of(PRIVATE_NESTED_PROGRAM, "// BREAK");
    dap.ok(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": break_line}]}),
    );
    dap.ok("configurationDone", json!({}));
    let stopped = dap.wait_stopped("breakpoint", Duration::from_secs(20));
    let thread = stopped["threadId"].as_i64().unwrap();
    let (frame, _) = top_frame(&mut dap, thread);
    let checks = [
        ("((IntUnaryOperator) x -> x + k).applyAsInt(4)", "7"),
        ("((IntSupplier) () -> value).getAsInt()", "5"),
        ("((IntUnaryOperator) x -> secret(x)).applyAsInt(2)", "7"),
        ("((IntUnaryOperator) this::secret).applyAsInt(2)", "7"),
        (
            "((IntUnaryOperator) x -> { value += x; return value; }).applyAsInt(1)",
            "6",
        ),
        ("value", "6"),
        (
            "((IntSupplier) () -> new Inner().secret(1)).getAsInt()",
            "6",
        ),
    ];
    for (expression, expected) in checks {
        let answer = evaluate_text(&mut dap, frame, expression);
        assert_eq!(
            answer["success"], true,
            "private nested expression {expression}: {answer}"
        );
        assert_eq!(
            answer["body"]["result"], expected,
            "private nested expression {expression}: {answer}"
        );
    }
    dap.ok("disconnect", json!({"terminateDebuggee": true}));
}

const FLOAT_PROGRAM: &str = r#"package probe;

public class Probe {
    private double fieldDouble = 1.0 / 3.0;
    private float fieldFloat = 0.1f + 0.2f;
    public static void main(String[] args) { new Probe().run(); }
    void run() {
        double localDouble = 0.1 + 0.2;
        float localFloat = 1.0f / 3.0f;
        double negZero = -0.0;
        double tiny = Double.MIN_VALUE;
        double huge = Double.MAX_VALUE;
        double nan = Double.NaN;
        double inf = Double.POSITIVE_INFINITY;
        float fmin = Float.MIN_VALUE;
        float fmax = Float.MAX_VALUE;
        int marker = 0; // BREAK
        for (int i = 0; i < 2; i++) {
            int logged = i; // LOG
        }
{expected}
    }
}
"#;

fn float_probe_source(expressions: &[&str], expected: bool) -> String {
    let mut lines = String::new();
    if expected {
        for (index, expression) in expressions.iter().enumerate() {
            lines.push_str(&format!(
                "        System.out.println(\"{index}\\t\" + String.valueOf({expression}));\n"
            ));
        }
        lines.push_str(
            "        System.out.println(\"log \" + localDouble + \" \" + localFloat + \" \" + negZero);\n",
        );
        lines.push_str(
            "        System.out.println(\"log \" + localDouble + \" \" + localFloat + \" \" + negZero);\n",
        );
        lines.push_str(
            "        System.out.println(\"hex \" + Double.toHexString(localDouble) + \" \" + Float.toHexString(localFloat) + \" \" + Double.toHexString(negZero));\n",
        );
    }
    FLOAT_PROGRAM.replace("{expected}", &lines)
}

#[test]
fn float_values_use_java_formatting_in_evaluate_variables_and_logs() {
    let Some(jdk) = find_jdk(None) else {
        eprintln!("float debugger test skipped: no JDK");
        return;
    };
    let expressions = [
        "localDouble",
        "localFloat",
        "negZero",
        "tiny",
        "huge",
        "nan",
        "inf",
        "fmin",
        "fmax",
        "fieldDouble",
        "fieldFloat",
        "1.0 / 3.0",
        "0.1f + 0.2f",
        "1e7",
        "1e-4",
        "-0.0",
        "Double.MIN_VALUE",
        "Double.MAX_VALUE",
        "Float.MIN_VALUE",
        "Float.MAX_VALUE",
        "0.1 + 0.2",
        "((double) 1.0f / 3.0f)",
        "Double.NaN",
        "Float.POSITIVE_INFINITY",
    ];
    let source = float_probe_source(&expressions, false);
    let expected_source = float_probe_source(&expressions, true);
    let program = build_program_in(&jdk, "float-format", &source, &[]);
    let expected_program = build_program_in(&jdk, "float-format-expected", &expected_source, &[]);
    let expected_output = run_expected(&jdk, &expected_program);
    let expected_values: Vec<String> = expected_output
        .iter()
        .take(expressions.len())
        .map(|line| {
            line.split_once('\t')
                .map(|(_, v)| v.to_owned())
                .unwrap_or_default()
        })
        .collect();
    let expected_hex: String = expected_output
        .iter()
        .find_map(|line| line.strip_prefix("hex ").map(str::to_owned))
        .unwrap_or_default();
    let java = JavaProcess::start(&jdk, &program.classes, "probe.Probe", true);
    let mut lsp = Lsp::start(&program.dir);
    let mut dap = attach(&mut lsp, java.port, &program.dir);
    let source_path = program.source.to_string_lossy().replace('\\', "/");
    let break_line = line_of(&source, "// BREAK");
    dap.ok(
        "setBreakpoints",
        json!({"source": {"path": source_path}, "breakpoints": [{"line": break_line}]}),
    );
    dap.ok("configurationDone", json!({}));
    let stopped = dap.wait_stopped("breakpoint", Duration::from_secs(20));
    let thread = stopped["threadId"].as_i64().unwrap();
    let (frame, _) = top_frame(&mut dap, thread);
    for (index, expression) in expressions.iter().enumerate() {
        let answer = evaluate_text(&mut dap, frame, expression);
        assert_eq!(answer["success"], true, "{expression}: {answer}");
        let result =
            normalize_debugger_result(answer["body"]["result"].as_str().unwrap_or_default());
        assert_eq!(result, expected_values[index], "{expression}: {answer}");
    }
    // Variables: local and field float/double values use Java formatting.
    let scopes = dap.ok("scopes", json!({"frameId": frame}));
    let local_reference = scopes["scopes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|scope| scope["name"] == "Local")
        .and_then(|scope| scope["variablesReference"].as_i64())
        .unwrap();
    let vars = dap.ok(
        "variables",
        json!({"variablesReference": local_reference, "start": 0, "count": 0}),
    );
    let find_value = |vars: &Value, name: &str| -> String {
        vars["variables"]
            .as_array()
            .unwrap()
            .iter()
            .find(|variable| variable["name"] == name)
            .and_then(|variable| variable["value"].as_str())
            .unwrap_or_default()
            .to_owned()
    };
    assert_eq!(find_value(&vars, "localDouble"), expected_values[0]);
    assert_eq!(find_value(&vars, "localFloat"), expected_values[1]);
    assert_eq!(find_value(&vars, "negZero"), expected_values[2]);
    let hex_vars = dap.ok(
        "variables",
        json!({"variablesReference": local_reference, "start": 0, "count": 0, "format": {"hex": true}}),
    );
    let expected_hex_parts: Vec<&str> = expected_hex.split(' ').collect();
    assert_eq!(find_value(&hex_vars, "localDouble"), expected_hex_parts[0]);
    assert_eq!(find_value(&hex_vars, "localFloat"), expected_hex_parts[1]);
    assert_eq!(find_value(&hex_vars, "negZero"), expected_hex_parts[2]);
    // Default variables are decimal again after the one-off hex request.
    let vars_again = dap.ok(
        "variables",
        json!({"variablesReference": local_reference, "start": 0, "count": 0}),
    );
    assert_eq!(find_value(&vars_again, "localDouble"), expected_values[0]);
    let hex_eval = dap.ok(
        "evaluate",
        json!({"expression": "localDouble", "frameId": frame, "context": "repl", "format": {"hex": true}}),
    );
    assert_eq!(hex_eval["result"], expected_hex_parts[0], "{hex_eval}");
    // Fields of this as well.
    let this_eval = evaluate_text(&mut dap, frame, "this");
    let this_ref = this_eval["body"]["variablesReference"].as_i64().unwrap();
    let fields = dap.ok(
        "variables",
        json!({"variablesReference": this_ref, "start": 0, "count": 0}),
    );
    assert_eq!(find_value(&fields, "fieldDouble"), expected_values[9]);
    assert_eq!(find_value(&fields, "fieldFloat"), expected_values[10]);
    // Switch the breakpoint into a log point and compare its output.
    let log_line = line_of(&source, "// LOG");
    dap.ok(
        "setBreakpoints",
        json!({"source": {"path": source_path}, "breakpoints": [
            {"line": log_line, "logMessage": "log {localDouble} {localFloat} {negZero}"}
        ]}),
    );
    dap.ok("continue", json!({"threadId": thread}));
    let _ = dap.wait_event("terminated", Duration::from_secs(20));
    let log_outputs: Vec<String> = dap
        .events
        .iter()
        .filter(|event| event["event"] == "output")
        .filter_map(|event| {
            event["body"]["output"]
                .as_str()
                .map(|text| text.trim_end_matches('\n').to_owned())
        })
        .filter(|text| text.starts_with("log "))
        .collect();
    let expected_log = expected_output
        .iter()
        .find(|line| line.starts_with("log "))
        .cloned()
        .unwrap_or_default();
    assert_eq!(log_outputs.len(), 2, "log outputs: {log_outputs:?}");
    assert!(
        log_outputs.iter().all(|line| line == &expected_log),
        "{log_outputs:?} vs {expected_log:?}"
    );
}

const UNSUPPORTED_PROGRAM: &str = r#"package probe;

import java.util.*;
import java.util.function.*;

public class Probe extends Base {
    public static void main(String[] args) { new Probe().run(); }
    void run() {
        int marker = 0; // BREAK
        System.out.println(marker);
    }
}

class Base {
    int baseMethod() { return 3; }
}
"#;

#[test]
fn unsupported_lambda_constructs_give_clear_messages() {
    let Some(jdk) = find_jdk(None) else {
        eprintln!("unsupported construct test skipped: no JDK");
        return;
    };
    let program = build_program_in(&jdk, "unsupported-lambda", UNSUPPORTED_PROGRAM, &[]);
    let java = JavaProcess::start(&jdk, &program.classes, "probe.Probe", true);
    let mut lsp = Lsp::start(&program.dir);
    let mut dap = attach(&mut lsp, java.port, &program.dir);
    let source_path = program.source.to_string_lossy().replace('\\', "/");
    let break_line = line_of(UNSUPPORTED_PROGRAM, "// BREAK");
    dap.ok(
        "setBreakpoints",
        json!({"source": {"path": source_path}, "breakpoints": [{"line": break_line}]}),
    );
    dap.ok("configurationDone", json!({}));
    let stopped = dap.wait_stopped("breakpoint", Duration::from_secs(20));
    let thread = stopped["threadId"].as_i64().unwrap();
    let (frame, _) = top_frame(&mut dap, thread);
    let checks = [
        (
            "((IntUnaryOperator) x -> { synchronized (new Object()) { return x; } }).applyAsInt(1)",
            "synchronized",
        ),
        (
            "((IntUnaryOperator) x -> { assert x > 0; return x; }).applyAsInt(1)",
            "assert",
        ),
        (
            "((Supplier<String>) () -> { class Local {} return \"x\"; }).get()",
            "local classes",
        ),
        (
            "((Supplier<String>) () -> new Object() { public String toString() { return \"a\"; } }.toString()).get()",
            "anonymous classes",
        ),
        (
            "((IntUnaryOperator) x -> { try (AutoCloseable c = null) { return x; } catch (Exception e) { return 0; } }).applyAsInt(1)",
            "try-with-resources",
        ),
        (
            "((IntUnaryOperator) x -> super.baseMethod() + x).applyAsInt(1)",
            "super",
        ),
        (
            "((IntUnaryOperator) super::baseMethod).applyAsInt(1)",
            "super",
        ),
        (
            "((Function<Object, Integer>) o -> switch (o) { case String s -> 1; default -> 0; }).apply(\"a\")",
            "pattern switch",
        ),
    ];
    for (expression, expected_word) in checks {
        let answer = evaluate_text(&mut dap, frame, expression);
        assert_eq!(answer["success"], false, "{expression}: {answer}");
        let message = answer["message"].as_str().unwrap_or_default();
        assert!(
            message.to_ascii_lowercase().contains(expected_word),
            "{expression}: expected {expected_word:?} in {message:?}"
        );
        for bad in [
            "underflow",
            "Bad local variable",
            "ClassFormatError",
            "VerifyError",
            "internal error",
        ] {
            assert!(
                !message.contains(bad),
                "{expression}: internal error message {message:?}"
            );
        }
    }
    dap.ok("disconnect", json!({"terminateDebuggee": true}));
}

const EVAL_CONVERSION_PROGRAM: &str = r#"package probe;

import hidden.Sub;

public class Probe {
    private int base = 10;
    private long big = 100L;
    public static void main(String[] args) { new Probe().run(); }
    void run() {
        int n = 4;
        char ch = 'A';
        boolean flag = true;
        int marker = 0; // BREAK
        System.out.println(marker);
    }
}
"#;

#[test]
fn evaluate_statements_use_java_assignment_conversions() {
    let Some(jdk) = find_jdk(None) else {
        eprintln!("evaluation conversion test skipped: no JDK");
        return;
    };
    let program = build_program_in(
        &jdk,
        "eval-conversions",
        EVAL_CONVERSION_PROGRAM,
        EXTRA_SOURCES,
    );
    let java = JavaProcess::start(&jdk, &program.classes, "probe.Probe", true);
    let mut lsp = Lsp::start(&program.dir);
    let mut dap = attach(&mut lsp, java.port, &program.dir);
    let source_path = program.source.to_string_lossy().replace('\\', "/");
    let break_line = line_of(EVAL_CONVERSION_PROGRAM, "// BREAK");
    dap.ok(
        "setBreakpoints",
        json!({"source": {"path": source_path}, "breakpoints": [{"line": break_line}]}),
    );
    dap.ok("configurationDone", json!({}));
    let stopped = dap.wait_stopped("breakpoint", Duration::from_secs(20));
    let thread = stopped["threadId"].as_i64().unwrap();
    let (frame, _) = top_frame(&mut dap, thread);
    let cases = [
        ("double[] d = {1, 2.5, 'a'}; d[2];", "97.0"),
        ("long[] l = {1, n, ch}; l[0] + l[1] + l[2];", "70"),
        ("float[] f = {1, ch, n, 2.5f}; f[0] + f[2] + f[3];", "7.5"),
        (
            "double[][] d = {{1, 2.5}, {n, 3.5f}}; d[1][0] + d[0][1];",
            "6.5",
        ),
        (
            "long[][] l = {{1, n}, {ch, big}}; l[0][1] + l[1][1];",
            "104",
        ),
        (
            "double[] d = new double[2]; d[0] = 'a'; d[1] = n; d[0] + d[1];",
            "101.0",
        ),
        ("(new double[]{1, 'a', n})[1]", "97.0"),
        ("new String(new char[]{'a', ch})", "aA"),
        ("Byte b = 1; b + 0;", "1"),
        ("Character c = 65; c + 0;", "65"),
        ("Object o = 1; o.toString();", "1"),
        ("Object o = 1; o.hashCode();", "1"),
        ("Long x = 1L + n; x + 1;", "6"),
        ("Double d = 1.0 + 'a'; d + 0.5;", "98.5"),
        ("Number num = 1; num.intValue();", "1"),
        ("char c = 1; c += 'a'; c;", "b"),
        ("byte b = 120; b += 10; b;", "-126"),
        ("short s = 1; s += 300; s;", "301"),
        ("int i = 1; i += big; i;", "101"),
        ("float f = 1; f += 2.5; f;", "3.5"),
        ("double d = 1; d += 'a'; d;", "98.0"),
        ("this.base = 'A'; this.base;", "65"),
        ("base = 10; base;", "10"),
        (
            "Object[] objs = {1, \"x\"}; objs[0] + \":\" + objs[1];",
            "1:x",
        ),
        ("Byte[] bs = {1, (byte) 2}; bs[0] + bs[1];", "3"),
        ("Character[] cs = {65, 'a'}; cs[0] + cs[1];", "162"),
        ("boolean f = flag; double v = f ? 1 : 2.5; v;", "1.0"),
        (
            "Object o = flag ? 1 : 2.0; o.getClass().getSimpleName() + \":\" + o;",
            "Double:1.0",
        ),
        (
            "Object o = switch (n) { case 4 -> 1; default -> 2.0; }; o.getClass().getSimpleName() + \":\" + o;",
            "Double:1.0",
        ),
        ("Byte b = 1; b++; b + 0;", "2"),
        ("Integer i = 1; i += 2; i + 0;", "3"),
        ("Double d = 1.0; d += 2; d + 0;", "3.0"),
        ("new Sub().value()", "8"),
        ("Sub s = new Sub(); s.field = 'A'; s.field;", "65"),
        ("Sub.staticField = 20; Sub.staticField;", "20"),
        ("Sub.staticField = 11; Sub.staticField;", "11"),
        ("flag ? 1 : 2.5", "1.0"),
        ("flag ? 'a' : 3.5", "97.0"),
        ("(flag ? 1 : \"s\").toString()", "1"),
        ("Math.max(1, big)", "100"),
        ("Math.sqrt(n)", "2.0"),
        ("String.format(\"%d:%s\", 1, 'a')", "1:a"),
        ("new StringBuilder(\"abcdef\").length()", "6"),
        ("new StringBuilder(\"abc\").charAt(1)", "b"),
    ];
    let mut failures = Vec::new();
    for (expression, expected) in cases {
        let answer = evaluate_text(&mut dap, frame, expression);
        if answer["success"] != true {
            failures.push(format!(
                "{expression}\n  expected {expected:?}\n  got error {:?}",
                answer["message"]
            ));
            continue;
        }
        let result =
            normalize_debugger_result(answer["body"]["result"].as_str().unwrap_or_default());
        if result != expected {
            failures.push(format!(
                "{expression}\n  expected {expected:?}\n  got {result:?} ({answer})"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} evaluations diverged:\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n")
    );
    dap.ok("disconnect", json!({"terminateDebuggee": true}));
}
