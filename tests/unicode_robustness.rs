//! Unicode robustness, malformed frames, panic containment and dispatcher tests.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

fn project_dir(name: &str) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("unicode-tests")
        .join(name);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn path_to_uri(path: &Path) -> String {
    format!(
        "file:///{}",
        path.to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches('/')
    )
}

struct Client {
    child: Child,
    stdin: ChildStdin,
    reader: BufReader<ChildStdout>,
    next_id: i64,
    stderr: Arc<Mutex<String>>,
}

impl Client {
    fn start(root: &Path, envs: &[(&str, &str)]) -> Self {
        let exe = env!("CARGO_BIN_EXE_arro-jls");
        let mut command = Command::new(exe);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in envs {
            command.env(key, value);
        }
        let mut child = command.spawn().expect("arro-jls starts");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr_pipe = child.stderr.take().unwrap();
        let stderr = Arc::new(Mutex::new(String::new()));
        let sink = Arc::clone(&stderr);
        thread::spawn(move || {
            let mut reader = BufReader::new(stderr_pipe);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                sink.lock().unwrap().push_str(&line);
                line.clear();
            }
        });
        let mut client = Self {
            child,
            stdin,
            reader: BufReader::new(stdout),
            next_id: 1,
            stderr,
        };
        let init = client.request(
            "initialize",
            json!({
                "rootUri": path_to_uri(root),
                "capabilities": {},
                "initializationOptions": {"backgroundDiagnostics": true}
            }),
        );
        assert!(init.get("result").is_some(), "initialize: {init}");
        client.notify("initialized", json!({}));
        client
    }

    fn send(&mut self, message: &Value) {
        self.send_raw(&serde_json::to_vec(message).unwrap());
    }

    fn send_raw(&mut self, body: &[u8]) {
        write!(self.stdin, "Content-Length: {}\r\n\r\n", body.len()).unwrap();
        self.stdin.write_all(body).unwrap();
        self.stdin.flush().unwrap();
    }

    fn read(&mut self) -> Option<Value> {
        let mut length = 0usize;
        loop {
            let mut line = String::new();
            let read = self.reader.read_line(&mut line).ok()?;
            if read == 0 {
                return None;
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((name, value)) = trimmed.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse().ok()?;
            }
        }
        let mut body = vec![0u8; length];
        self.reader.read_exact(&mut body).ok()?;
        serde_json::from_slice(&body).ok()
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
            let message = self.read().expect("server closed before response");
            if message.get("id").and_then(Value::as_i64) == Some(id) {
                return message;
            }
        }
    }

    fn wait_diagnostics(&mut self, uri: &str, version: i64) {
        loop {
            let message = self.read().expect("server closed before diagnostics");
            if message.get("method")
                == Some(&Value::String("textDocument/publishDiagnostics".into()))
                && message["params"]["uri"] == uri
                && message["params"]["version"].as_i64() == Some(version)
            {
                return;
            }
        }
    }

    fn stderr_text(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    fn finish(mut self) {
        let _ = self.request("shutdown", Value::Null);
        self.notify("exit", Value::Null);
        let _ = self.child.wait();
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn caret_after(text: &str, marker: &str) -> Value {
    for (line_index, line) in text.split('\n').enumerate() {
        let line = line.trim_end_matches('\r');
        if let Some(byte) = line.find(marker) {
            let prefix = &line[..byte + marker.len()];
            return json!({
                "line": line_index,
                "character": prefix.encode_utf16().count(),
            });
        }
    }
    panic!("marker {marker:?} not found");
}

const UNICODE_TEXT: &str = "package demo;\r\nimport java.util.*;\r\n/** Doc ω ₽ ス 中 😺 × é e\u{0301} */\r\nclass A {\r\n  String όνο = \"😺₽\";\r\n  String 名前 = \"ス中\";\r\n  String e\u{0301} = \"é\";\r\n  // comment ₽. 😺. ス.\r\n  String f(String x\u{0301}) {\r\n    όνο.\r\n    名前.\r\n    e\u{0301}.\r\n    return όνο + 名前 + e\u{0301} + x\u{0301} + \"😺\".toString().₽;\r\n  }\r\n}\r\n";

#[test]
fn unicode_requests_images_surrogates_and_crlf_are_safe() {
    let root = project_dir("unicode-requests");
    let file = root.join("A.java");
    let text = UNICODE_TEXT;
    std::fs::write(&file, text).unwrap();
    let mut client = Client::start(&root, &[]);
    let uri = path_to_uri(&file);
    client.notify(
        "textDocument/didOpen",
        json!({"textDocument": {"uri": uri, "languageId": "java", "version": 1, "text": text}}),
    );
    client.wait_diagnostics(&uri, 1);

    for marker in ["    όνο.", "    名前.", "    e\u{0301}."] {
        let pos = caret_after(text, marker);
        let response = client.request(
            "textDocument/completion",
            json!({"textDocument": {"uri": uri}, "position": pos}),
        );
        assert!(response.get("error").is_none(), "{marker}: {response}");
        let labels: Vec<&str> = response["result"]["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item["label"].as_str())
            .collect();
        assert!(
            labels
                .iter()
                .any(|label| *label == "trim" || *label == "length"),
            "{marker} did not complete String members: {labels:?}"
        );
    }
    for marker in ["₽.", "😺.", "ス."] {
        let pos = caret_after(text, marker);
        let response = client.request(
            "textDocument/completion",
            json!({"textDocument": {"uri": uri}, "position": pos}),
        );
        assert!(response.get("error").is_none(), "{marker}: {response}");
    }

    let emoji_line = text
        .split('\n')
        .position(|line| line.contains("😺"))
        .unwrap() as u32;
    let emoji_column = text
        .split('\n')
        .nth(emoji_line as usize)
        .unwrap()
        .find("😺")
        .unwrap();
    let emoji_char = text.split('\n').nth(emoji_line as usize).unwrap()[..emoji_column]
        .encode_utf16()
        .count() as u32;
    let positions = vec![
        json!({"line": 0, "character": 0}),
        json!({"line": 2, "character": 20}),
        json!({"line": emoji_line, "character": emoji_char + 1}),
        json!({"line": 8, "character": 17}),
        json!({"line": 9999, "character": 9999}),
        json!({"line": 8, "character": 9999}),
    ];
    let methods: Vec<(&str, Value)> = vec![
        ("textDocument/hover", json!({})),
        ("textDocument/definition", json!({})),
        (
            "textDocument/references",
            json!({"context": {"includeDeclaration": true}}),
        ),
        ("textDocument/prepareRename", json!({})),
        ("textDocument/rename", json!({"newName": "νέο😺"})),
        ("textDocument/documentSymbol", json!({})),
        ("textDocument/completion", json!({})),
        ("textDocument/signatureHelp", json!({})),
        ("textDocument/codeAction", json!({})),
        (
            "textDocument/selectionRange",
            json!({"positions": [{"line": 0, "character": 0}]}),
        ),
        (
            "textDocument/inlayHint",
            json!({"range": {"start": {"line": 0, "character": 0}, "end": {"line": 10, "character": 20}}}),
        ),
        ("textDocument/documentLink", json!({})),
        ("textDocument/codeLens", json!({})),
        ("textDocument/documentHighlight", json!({})),
        (
            "textDocument/formatting",
            json!({"options": {"tabSize": 4, "insertSpaces": true}}),
        ),
        (
            "textDocument/rangeFormatting",
            json!({
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 10, "character": 20}},
                "options": {"tabSize": 4, "insertSpaces": true}
            }),
        ),
        ("textDocument/foldingRange", json!({})),
        ("textDocument/prepareTypeHierarchy", json!({})),
        ("textDocument/implementation", json!({})),
        ("textDocument/typeDefinition", json!({})),
        ("textDocument/semanticTokens/full", json!({})),
        (
            "textDocument/semanticTokens/full/delta",
            json!({"previousResultId": "1"}),
        ),
        (
            "textDocument/semanticTokens/range",
            json!({"range": {"start": {"line": 0, "character": 0}, "end": {"line": 10, "character": 20}}}),
        ),
        ("textDocument/prepareCallHierarchy", json!({})),
        (
            "textDocument/willRenameFiles",
            json!({"files": [{"oldUri": "file:///A.java", "newUri": "file:///B.java"}]}),
        ),
        ("typeHierarchy/supertypes", json!({})),
        ("typeHierarchy/subtypes", json!({})),
        ("callHierarchy/incomingCalls", json!({})),
        ("callHierarchy/outgoingCalls", json!({})),
        (
            "workspace/executeCommand",
            json!({"command": "java.buildWorkspace", "arguments": []}),
        ),
        ("java/classFileContents", json!({})),
        ("java/findLinks", json!({})),
        ("java/buildWorkspace", json!({})),
        ("java/listOverridableMethods", json!({})),
        ("java/addOverridableMethods", json!({})),
        ("java/checkConstructorsStatus", json!({})),
        ("java/generateConstructors", json!({})),
        ("java/resolveUnimplementedAccessors", json!({})),
        ("java/generateAccessors", json!({})),
        ("java/checkHashCodeEqualsStatus", json!({})),
        ("java/generateHashCodeEquals", json!({})),
        ("java/checkToStringStatus", json!({})),
        ("java/generateToString", json!({})),
        ("java/checkDelegateMethodsStatus", json!({})),
        ("java/generateDelegateMethods", json!({})),
        ("java/inferSelection", json!({})),
        ("java/getRefactorEdit", json!({})),
        ("java/checkExtractInterfaceStatus", json!({})),
        ("java/getChangeSignatureInfo", json!({})),
        ("java/getMoveDestinations", json!({})),
        ("java/move", json!({})),
        ("java/project.resolveSourceAttachment", json!({})),
        ("java/project.updateSourceAttachment", json!({})),
        ("workspace/symbol", json!({"query": "😺"})),
        (
            "completionItem/resolve",
            json!({"label": "trim", "data": {"uri": uri}}),
        ),
        (
            "textDocument/onTypeFormatting",
            json!({"ch": ";", "options": {"tabSize": 4, "insertSpaces": true}}),
        ),
    ];
    for (method, extra) in &methods {
        for position in &positions {
            let mut params = json!({"textDocument": {"uri": uri}, "position": position});
            if let (Some(target), Some(extra_object)) = (params.as_object_mut(), extra.as_object())
            {
                for (key, value) in extra_object {
                    target.insert(key.clone(), value.clone());
                }
            }
            if let Some(object) = params.as_object_mut() {
                match *method {
                    "textDocument/codeAction" => {
                        object.insert("range".into(), json!({"start": position, "end": position}));
                        object.insert("context".into(), json!({"diagnostics": []}));
                    }
                    "textDocument/selectionRange" => {
                        object.insert("positions".into(), json!([position]));
                    }
                    "typeHierarchy/supertypes"
                    | "typeHierarchy/subtypes"
                    | "callHierarchy/incomingCalls"
                    | "callHierarchy/outgoingCalls" => {
                        object.insert(
                            "item".into(),
                            json!({
                                "name": "A",
                                "kind": 5,
                                "uri": uri,
                                "range": {"start": position, "end": position},
                                "selectionRange": {"start": position, "end": position},
                                "data": {"uri": uri}
                            }),
                        );
                    }
                    "textDocument/willRenameFiles" => {
                        object.insert("files".into(), json!([{"oldUri": uri, "newUri": uri}]));
                    }
                    _ => {}
                }
            }
            let response = client.request(method, params);
            if let Some(error) = response.get("error") {
                assert_ne!(
                    error["code"].as_i64(),
                    Some(-32603),
                    "internal error for {method} at {position}: {response}"
                );
                assert_ne!(
                    error["code"].as_i64(),
                    Some(-32601),
                    "unsupported method {method}: {response}"
                );
            }
        }
    }

    // A lone surrogate escape is not valid JSON; the reader skips one frame
    // and the following valid request must still be answered.
    let malformed = br#"{"jsonrpc":"2.0","id":999,"method":"textDocument/didOpen","params":{"textDocument":{"uri":"file:///x.java","languageId":"java","version":1,"text":"\ud83d"}}}"#;
    client.send_raw(malformed);
    let response = client.request("workspace/symbol", json!({"query": "A"}));
    assert_eq!(response["id"], client.next_id - 1);
    assert!(response.get("result").is_some(), "{response}");

    // CRLF and edits whose positions are inside a surrogate pair remain safe.
    let updated = text.replace("    όνο.\r\n", "    // __EDIT__\r\n    όνο.\r\n");
    client.notify(
        "textDocument/didChange",
        json!({
            "textDocument": {"uri": uri, "version": 2},
            "contentChanges": [{"text": updated}]
        }),
    );
    client.wait_diagnostics(&uri, 2);
    let inside = json!({"line": emoji_line, "character": emoji_char + 1});
    client.notify(
        "textDocument/didChange",
        json!({
            "textDocument": {"uri": uri, "version": 3},
            "contentChanges": [{
                "range": {"start": inside, "end": inside},
                "text": "x"
            }]
        }),
    );
    client.wait_diagnostics(&uri, 3);
    let response = client.request(
        "textDocument/hover",
        json!({
            "textDocument": {"uri": uri},
            "position": {"line": 0, "character": 0}
        }),
    );
    assert!(response.get("result").is_some(), "{response}");
    client.finish();
}

#[test]
fn panics_in_requests_notifications_and_document_updates_are_contained() {
    let root = project_dir("panic-requests");
    let file = root.join("B.java");
    let mut client = Client::start(&root, &[("ARRO_JLS_TEST_PANIC", "1")]);
    let uri = path_to_uri(&file);
    let text = "class B {\n  String όνο = \"x\";\n  void f() { όνο. }\n}\n";
    client.notify(
        "textDocument/didOpen",
        json!({"textDocument": {"uri": uri, "languageId": "java", "version": 1, "text": text}}),
    );
    client.wait_diagnostics(&uri, 1);

    let response = client.request("$/__arroTestPanic", json!({}));
    assert_eq!(response["error"]["code"], -32603, "{response}");
    assert_eq!(response["error"]["message"], "internal error", "{response}");

    client.notify("$/__arroTestPanic", json!({}));
    let response = client.request(
        "textDocument/hover",
        json!({"textDocument": {"uri": uri}, "position": {"line": 1, "character": 9}}),
    );
    assert!(response.get("error").is_none(), "{response}");

    let updated =
        "// __ARRO_TEST_PANIC__\nclass B {\n  String όνο = \"x\";\n  void f() { όνο. }\n}\n";
    client.notify(
        "textDocument/didChange",
        json!({
            "textDocument": {"uri": uri, "version": 2},
            "contentChanges": [{"text": updated}]
        }),
    );
    let pos = caret_after(updated, "όνο.");
    let response = client.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uri}, "position": pos}),
    );
    assert!(response.get("error").is_none(), "{response}");
    let labels: Vec<&str> = response["result"]["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["label"].as_str())
        .collect();
    assert!(
        labels
            .iter()
            .any(|label| *label == "trim" || *label == "length"),
        "document was not re-analysed from its text after panic: {labels:?}"
    );
    assert!(client.child.try_wait().unwrap().is_none());
    let stderr = client.stderr_text();
    assert!(
        stderr.matches("arro-jls: panic in").count() >= 3,
        "expected logged panics, got: {stderr}"
    );
    for line in stderr.lines().filter(|line| line.contains("panic in")) {
        assert!(line.starts_with("arro-jls: panic in"), "{line}");
    }
    client.finish();
}

#[test]
fn background_worker_panics_are_contained() {
    let root = project_dir("panic-background");
    let marker = root.join("__ARRO_TEST_PANIC__.java");
    std::fs::write(&marker, "class Marker { int value; }\n").unwrap();
    let mut client = Client::start(&root, &[("ARRO_JLS_TEST_PANIC", "1")]);
    let mut found = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if client.stderr_text().contains("test background panic") {
            found = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        found,
        "background panic was not logged: {}",
        client.stderr_text()
    );
    let response = client.request("workspace/symbol", json!({"query": "Marker"}));
    assert!(response.get("error").is_none(), "{response}");

    let uri = path_to_uri(&marker);
    let text = std::fs::read_to_string(&marker).unwrap();
    client.notify(
        "textDocument/didOpen",
        json!({"textDocument": {"uri": uri, "languageId": "java", "version": 1, "text": text}}),
    );
    client.wait_diagnostics(&uri, 1);
    let updated = "class Marker { int value; int other; }\n";
    client.notify(
        "textDocument/didChange",
        json!({
            "textDocument": {"uri": uri, "version": 2},
            "contentChanges": [{"text": updated}]
        }),
    );
    client.wait_diagnostics(&uri, 2);
    thread::sleep(Duration::from_millis(600));
    let response = client.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": 30}}),
    );
    assert!(response.get("error").is_none(), "{response}");
    assert!(client.child.try_wait().unwrap().is_none());
    assert!(
        client.stderr_text().contains("test open diagnostics panic")
            || client.stderr_text().contains("test verify panic")
    );
    client.finish();
}

fn dap_send(stream: &mut TcpStream, message: &Value) {
    let body = serde_json::to_vec(message).unwrap();
    write!(stream, "Content-Length: {}\r\n\r\n", body.len()).unwrap();
    stream.write_all(&body).unwrap();
    stream.flush().unwrap();
}

fn dap_read(stream: &mut TcpStream) -> Value {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0);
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
    reader.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

#[test]
fn panic_in_debug_adapter_returns_internal_error() {
    let root = project_dir("panic-debug");
    let mut client = Client::start(&root, &[("ARRO_JLS_TEST_PANIC", "1")]);
    let response = client.request(
        "workspace/executeCommand",
        json!({"command": "vscode.java.startDebugSession", "arguments": []}),
    );
    let port = response["result"].as_u64().expect("debug port") as u16;
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    dap_send(
        &mut stream,
        &json!({"seq": 1, "type": "request", "command": "__arroTestPanic"}),
    );
    let error_response = dap_read(&mut stream);
    assert_eq!(error_response["success"], false, "{error_response}");
    assert_eq!(
        error_response["message"], "internal error",
        "{error_response}"
    );
    dap_send(
        &mut stream,
        &json!({"seq": 2, "type": "request", "command": "initialize", "arguments": {}}),
    );
    let ok_response = dap_read(&mut stream);
    assert_eq!(ok_response["success"], true, "{ok_response}");
    assert!(client.child.try_wait().unwrap().is_none());
    client.finish();
}
