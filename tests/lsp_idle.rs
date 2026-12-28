//! An idle server must sleep in a blocking receive and consume no CPU time.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct Client {
    child: Child,
    stdin: ChildStdin,
    reader: BufReader<ChildStdout>,
    next_id: i64,
    diagnostics: Option<Value>,
}

impl Client {
    fn start() -> Self {
        let exe = env!("CARGO_BIN_EXE_arro-jls");
        let mut child = Command::new(exe)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let reader = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            reader,
            next_id: 1,
            diagnostics: None,
        }
    }

    fn recv(&mut self) -> Value {
        let mut length = 0usize;
        loop {
            let mut line = String::new();
            self.reader.read_line(&mut line).unwrap();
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

    fn send(&mut self, message: &Value) {
        let body = serde_json::to_vec(message).unwrap();
        write!(self.stdin, "Content-Length: {}\r\n\r\n", body.len()).unwrap();
        self.stdin.write_all(&body).unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let message = self.recv();
            if message.get("method")
                == Some(&Value::String("textDocument/publishDiagnostics".into()))
            {
                self.diagnostics = Some(message);
                continue;
            }
            if message.get("id").and_then(Value::as_i64) == Some(id) {
                return message["result"].clone();
            }
        }
    }
}

#[cfg(windows)]
fn process_cpu_time(child: &Child) -> Option<Duration> {
    use std::os::windows::io::AsRawHandle;
    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    unsafe extern "system" {
        fn GetProcessTimes(
            process: *mut std::ffi::c_void,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
    }
    let mut creation = FileTime { low: 0, high: 0 };
    let mut exit = FileTime { low: 0, high: 0 };
    let mut kernel = FileTime { low: 0, high: 0 };
    let mut user = FileTime { low: 0, high: 0 };
    let handle = child.as_raw_handle();
    let ok = unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) };
    if ok == 0 {
        return None;
    }
    let ticks = |t: &FileTime| ((t.high as u64) << 32) | t.low as u64;
    Some(Duration::from_nanos((ticks(&kernel) + ticks(&user)) * 100))
}

#[cfg(target_os = "linux")]
fn process_cpu_time(child: &Child) -> Option<Duration> {
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", child.id())).ok()?;
    let after = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = after.split_whitespace().collect();
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some(Duration::from_secs_f64((utime + stime) as f64 / 100.0))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn process_cpu_time(child: &Child) -> Option<Duration> {
    let output = Command::new("ps")
        .args(["-o", "cputime=", "-p", &child.id().to_string()])
        .output()
        .ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    let text = text.trim();
    let mut parts = text.split(':').rev();
    let seconds: f64 = parts.next()?.parse().ok()?;
    let minutes: f64 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
    let hours: f64 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
    Some(Duration::from_secs_f64(
        hours * 3600.0 + minutes * 60.0 + seconds,
    ))
}

#[test]
fn idle_server_consumes_no_cpu_time() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let project = root.join("target").join("lsp-idle-project");
    let _ = std::fs::remove_dir_all(&project);
    std::fs::create_dir_all(project.join("src/demo")).unwrap();
    std::fs::write(
        project.join("src/demo/Main.java"),
        "package demo;\nclass Main { int value() { return 1; } }\n",
    )
    .unwrap();
    let root_uri = format!(
        "file:///{}",
        project
            .to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches('/')
    );
    let mut client = Client::start();
    let init = client.request(
        "initialize",
        json!({"rootUri": root_uri, "capabilities": {}}),
    );
    assert!(init["capabilities"]["definitionProvider"].as_bool() == Some(true));
    client.send(&json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}));
    let file = project.join("src/demo/Main.java");
    let uri = format!(
        "file:///{}",
        file.to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches('/')
    );
    let text = std::fs::read_to_string(&file).unwrap();
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {"textDocument": {"uri": uri, "languageId": "java", "version": 1, "text": text}}
    }));
    let deadline = Instant::now() + Duration::from_secs(5);
    while client.diagnostics.is_none() && Instant::now() < deadline {
        let message = client.recv();
        if message.get("method") == Some(&Value::String("textDocument/publishDiagnostics".into())) {
            client.diagnostics = Some(message);
        }
    }
    assert!(client.diagnostics.is_some(), "no diagnostics for open file");
    // Let the workspace scan and background diagnostics settle.
    std::thread::sleep(Duration::from_millis(800));
    let before = process_cpu_time(&client.child).expect("CPU time is available");
    std::thread::sleep(Duration::from_secs(3));
    let after = process_cpu_time(&client.child).expect("CPU time is available");
    let used = after.saturating_sub(before);
    assert!(
        used < Duration::from_millis(50),
        "idle server used {used:?} of CPU time in 3 seconds"
    );
    let shutdown = client.request("shutdown", Value::Null);
    assert!(shutdown.is_null());
    client.send(&json!({"jsonrpc": "2.0", "method": "exit", "params": null}));
    let status = client.child.wait().unwrap();
    assert!(status.success(), "{status:?}");
}
