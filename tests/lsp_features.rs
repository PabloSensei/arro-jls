//! Feature-level stdio tests: diagnostics, scoped navigation, hover types,
//! completion (prefix and members) and workspace resolution.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};

struct Client {
    child: Child,
    stdin: ChildStdin,
    reader: BufReader<ChildStdout>,
    next_id: i64,
}

impl Client {
    fn start() -> Self {
        Self::start_with_env(&[])
    }

    fn start_with_env(env: &[(&str, &str)]) -> Self {
        let exe = env!("CARGO_BIN_EXE_arro-jls");
        let mut command = Command::new(exe);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        for (key, value) in env {
            command.env(key, value);
        }
        let mut child = command.spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let reader = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            reader,
            next_id: 1,
        }
    }

    fn send(&mut self, message: &Value) {
        let body = serde_json::to_vec(message).unwrap();
        write!(self.stdin, "Content-Length: {}\r\n\r\n", body.len()).unwrap();
        self.stdin.write_all(&body).unwrap();
        self.stdin.flush().unwrap();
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

    fn notify(&mut self, method: &str, params: Value) {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    fn request_collect(&mut self, method: &str, params: Value) -> (Value, Vec<Value>) {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let mut notifications = Vec::new();
        loop {
            let message = self.recv();
            if message.get("id").and_then(Value::as_i64) == Some(id) {
                assert!(message.get("error").is_none(), "{message}");
                return (message["result"].clone(), notifications);
            }
            notifications.push(message);
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let message = self.recv();
            if message.get("id").and_then(Value::as_i64) == Some(id) {
                assert!(message.get("error").is_none(), "{message}");
                return message["result"].clone();
            }
        }
    }

    fn initialize(&mut self, root: &Path) {
        let result = self.request(
            "initialize",
            json!({
                "rootUri": file_uri(root),
                "capabilities": {
                    "textDocument": {"documentSymbol": {"hierarchicalDocumentSymbolSupport": true}}
                }
            }),
        );
        assert_eq!(result["capabilities"]["definitionProvider"], true);
        assert_eq!(result["capabilities"]["referencesProvider"], true);
        self.notify("initialized", json!({}));
        self.wait_index_ready();
    }

    /// Blocks until the server has installed the workspace index. Diagnostics
    /// published before this point only contain checks that need no project
    /// index, so tests comparing full diagnostics wait for this state first.
    fn wait_index_ready(&mut self) {
        let _ = self.request("workspace/symbol", json!({"query": "__index_ready__"}));
    }

    /// Reads notifications until the diagnostics publication that matches `version`
    /// (or the close publication without one) arrives. A workspace scan that lands
    /// during a request republishes the diagnostics of open documents in between.
    fn recv_diagnostics(&mut self, uri: &str, version: Option<i64>) -> Value {
        loop {
            let notification = self.recv();
            assert_eq!(notification["method"], "textDocument/publishDiagnostics");
            if notification["params"]["uri"] != uri {
                continue;
            }
            let published_version = notification["params"]
                .get("version")
                .and_then(Value::as_i64);
            if published_version == version {
                if version.is_some() {
                    assert!(
                        notification["params"].get("version").is_some(),
                        "open publication without version: {notification}"
                    );
                }
                return filter_reported_diagnostics(notification["params"]["diagnostics"].clone());
            }
        }
    }

    fn open(&mut self, uri: &str, text: &str) -> Value {
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument": {"uri": uri, "languageId": "java", "version": 1, "text": text}}),
        );
        self.recv_diagnostics(uri, Some(1))
    }

    fn change(&mut self, uri: &str, version: i64, text: &str) -> Value {
        self.notify(
            "textDocument/didChange",
            json!({
                "textDocument": {"uri": uri, "version": version},
                "contentChanges": [{"text": text}]
            }),
        );
        self.recv_diagnostics(uri, Some(version))
    }

    fn close_document(&mut self, uri: &str) {
        self.notify(
            "textDocument/didClose",
            json!({"textDocument": {"uri": uri}}),
        );
        let diagnostics = self.recv_diagnostics(uri, None);
        assert_eq!(diagnostics, json!([]));
    }

    fn shutdown(mut self) {
        let result = self.request("shutdown", Value::Null);
        assert!(result.is_null());
        self.notify("exit", Value::Null);
        let status = self.child.wait().unwrap();
        assert!(status.success(), "{status:?}");
    }
}

fn file_uri(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    if text.starts_with('/') {
        format!("file://{text}")
    } else {
        format!("file:///{text}")
    }
}

fn project_dir(name: &str) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("lsp-features")
        .join(name);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn explicit_modular_jdk_available() -> bool {
    for key in [
        "ARRO_JLS_JDK_HOME",
        "JAVA_HOME",
        "IDE_JAVA_HOME",
        "JDK_HOME",
    ] {
        let Ok(home) = std::env::var(key) else {
            continue;
        };
        if home.is_empty() {
            continue;
        }
        let path = PathBuf::from(home);
        if path.join("lib/modules").is_file()
            || path.join("jre/lib/modules").is_file()
            || path.join("jmods").is_dir()
        {
            return true;
        }
    }
    false
}

/// A fake JDK root that stops JDK discovery at this candidate, so tests of
/// the embedded builtin index are not affected by an installed ambient JDK.
fn builtin_only_jdk(root: &Path) -> String {
    let jdk = root.join("builtin-only-jdk");
    std::fs::create_dir_all(jdk.join("lib")).unwrap();
    std::fs::write(jdk.join("lib/modules"), b"not a jimage").unwrap();
    jdk.to_string_lossy().into_owned()
}

fn filter_reported_diagnostics(mut diagnostics: Value) -> Value {
    if let Some(items) = diagnostics.as_array_mut() {
        items.retain(|item| {
            !matches!(
                item.get("code").and_then(Value::as_str),
                Some("unused-variable" | "unused-private-member" | "deprecated" | "unchecked")
            )
        });
    }
    diagnostics
}

fn read_lsp_message(reader: &mut impl BufRead) -> Option<Value> {
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line).ok()?;
        if read == 0 {
            return None;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if length == 0 {
                continue;
            }
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().ok()?;
        }
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

/// A client whose stdout is drained on a worker thread, so a test can send a
/// burst of notifications while the server publishes diagnostics.
struct AsyncClient {
    child: Child,
    stdin: ChildStdin,
    messages: std::sync::mpsc::Receiver<Value>,
    next_id: i64,
}

impl AsyncClient {
    fn start() -> Self {
        let exe = env!("CARGO_BIN_EXE_arro-jls");
        let mut child = Command::new(exe)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let (tx, messages) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            while let Some(message) = read_lsp_message(&mut reader) {
                if tx.send(message).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin,
            messages,
            next_id: 1,
        }
    }

    fn notify(&mut self, method: &str, params: Value) {
        let message = json!({"jsonrpc": "2.0", "method": method, "params": params});
        let body = serde_json::to_vec(&message).unwrap();
        write!(self.stdin, "Content-Length: {}\r\n\r\n", body.len()).unwrap();
        self.stdin.write_all(&body).unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> (Value, Vec<Value>) {
        let id = self.next_id;
        self.next_id += 1;
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let body = serde_json::to_vec(&message).unwrap();
        write!(self.stdin, "Content-Length: {}\r\n\r\n", body.len()).unwrap();
        self.stdin.write_all(&body).unwrap();
        self.stdin.flush().unwrap();
        let mut notifications = Vec::new();
        loop {
            let message = self
                .messages
                .recv_timeout(std::time::Duration::from_secs(30))
                .expect("server stopped responding");
            if message.get("id").and_then(Value::as_i64) == Some(id) {
                assert!(message.get("error").is_none(), "{message}");
                return (message["result"].clone(), notifications);
            }
            notifications.push(message);
        }
    }

    fn recv(&mut self) -> Value {
        self.messages
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("server stopped responding")
    }

    fn shutdown(mut self) {
        let (result, _) = self.request("shutdown", Value::Null);
        assert!(result.is_null());
        self.notify("exit", Value::Null);
        let status = self.child.wait().unwrap();
        assert!(status.success(), "{status:?}");
    }
}

fn position_at_byte(text: &str, byte: usize) -> Value {
    let byte = byte.min(text.len());
    let before = &text[..byte];
    let line = before.bytes().filter(|byte| *byte == b'\n').count();
    let line_start = before.rfind('\n').map_or(0, |index| index + 1);
    let character = before[line_start..].encode_utf16().count();
    json!({"line": line, "character": character})
}

fn position_of(text: &str, needle: &str, occurrence: usize) -> Value {
    // Simple forward scan for the requested occurrence.
    let mut cursor = 0usize;
    let mut found_index = 0usize;
    for index in 0..=occurrence {
        let found = text[cursor..]
            .find(needle)
            .unwrap_or_else(|| panic!("missing occurrence {occurrence} of {needle:?}"));
        found_index = cursor + found;
        if index < occurrence {
            cursor = found_index + needle.len();
        }
    }
    position_at_byte(text, found_index)
}

fn position_after(text: &str, needle: &str, occurrence: usize) -> Value {
    let start = occurrence_byte_via_scan(text, needle, occurrence);
    position_at_byte(text, start + needle.len())
}

fn occurrence_byte_via_scan(text: &str, needle: &str, occurrence: usize) -> usize {
    let mut cursor = 0usize;
    let mut found_index = 0usize;
    for index in 0..=occurrence {
        let found = text[cursor..]
            .find(needle)
            .unwrap_or_else(|| panic!("missing occurrence {occurrence} of {needle:?}"));
        found_index = cursor + found;
        if index < occurrence {
            cursor = found_index + needle.len();
        }
    }
    found_index
}

fn labels(response: &Value) -> Vec<String> {
    response["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["label"].as_str().map(str::to_owned))
        .collect()
}

#[test]
fn diagnostics_publish_and_clear_on_change() {
    let root = project_dir("diagnostics");
    let uri = format!("{}/src/demo/Broken.java", file_uri(&root));
    let broken = "package demo;\npublic class Broken {\n    void f() {\n        String s = \"unterminated;\n}\n";
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&uri, broken);
    let items = diagnostics.as_array().unwrap();
    assert!(items.len() >= 2, "{diagnostics}");
    for item in items {
        assert_eq!(item["severity"], 1);
        assert_eq!(item["source"], "arro-jls");
        assert!(item["range"]["start"]["line"].is_u64());
        assert!(item["range"]["end"]["character"].is_u64());
    }
    let string_diag = items
        .iter()
        .find(|item| {
            item["message"]
                .as_str()
                .unwrap()
                .contains("unterminated string literal")
        })
        .unwrap_or_else(|| panic!("no string diagnostic: {diagnostics}"));
    assert_eq!(
        string_diag["range"]["start"],
        position_of(broken, "\"unterminated", 0)
    );
    let brace_diag = items
        .iter()
        .find(|item| item["message"].as_str().unwrap().contains("unclosed '{'"))
        .unwrap();
    assert_eq!(brace_diag["range"]["start"], position_of(broken, "{", 0));

    let fixed = "package demo;\npublic class Fixed {\n    int value = 1;\n    void f() {}\n}\n";
    let diagnostics = client.change(&uri, 2, fixed);
    assert_eq!(diagnostics, json!([]));

    let symbols = client.request("workspace/symbol", json!({"query": "Fixed"}));
    assert!(
        symbols
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["name"] == "Fixed"),
        "{symbols}"
    );
    let old_symbols = client.request("workspace/symbol", json!({"query": "Broken"}));
    assert!(
        !old_symbols
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["name"] == "Broken"),
        "{old_symbols}"
    );

    let body_error =
        "package demo;\npublic class Fixed {\n    int value = 1;\n    void f() { int x = 1 }\n}\n";
    let diagnostics = client.change(&uri, 3, body_error);
    let missing_semi: Vec<&Value> = diagnostics
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["message"] == "';' expected")
        .collect();
    assert_eq!(missing_semi.len(), 1, "{diagnostics}");
    assert_eq!(
        missing_semi[0]["range"]["start"],
        position_of(body_error, "1 }", 0),
        "{diagnostics}"
    );
    assert_eq!(
        missing_semi[0]["range"]["end"],
        position_after(body_error, "1", 1),
        "{diagnostics}"
    );
    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn scoped_navigation_hover_and_member_completion() {
    let root = project_dir("navigation");
    let source_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let main_text =
        std::fs::read_to_string(source_root.join("fixtures/demo/src/main/java/demo/Main.java"))
            .unwrap();
    let main_dir = root.join("src/demo");
    std::fs::create_dir_all(&main_dir).unwrap();
    let main_path = main_dir.join("Main.java");
    std::fs::write(&main_path, &main_text).unwrap();
    let other_text = "package demo;\n\npublic class Other {\n    private int greeting = 0;\n    void print() {}\n}\n";
    let other_path = main_dir.join("Other.java");
    std::fs::write(&other_path, other_text).unwrap();
    let main_uri = file_uri(&main_path);
    let other_uri = file_uri(&other_path);

    let builtin_jdk = builtin_only_jdk(&root);
    let mut client = Client::start_with_env(&[("ARRO_JLS_JDK_HOME", &builtin_jdk)]);
    client.initialize(&root);
    assert_eq!(client.open(&main_uri, &main_text), json!([]));

    let greeting_usage = position_of(&main_text, "greeting", 1);
    let greeting_decl = position_of(&main_text, "greeting", 0);
    let print_usage = position_at_byte(
        &main_text,
        occurrence_byte_via_scan(&main_text, "app.print", 0) + "app.".len(),
    );
    let print_decl = position_at_byte(
        &main_text,
        occurrence_byte_via_scan(&main_text, "void print", 0) + "void ".len(),
    );

    // Definition of a field usage resolves to the field declaration in this class.
    let definition = client.request(
        "textDocument/definition",
        json!({
            "textDocument": {"uri": main_uri},
            "position": greeting_usage
        }),
    );
    assert_eq!(definition[0]["uri"], main_uri);
    assert_eq!(definition[0]["range"]["start"], greeting_decl);

    let hover = client.request(
        "textDocument/hover",
        json!({
            "textDocument": {"uri": main_uri},
            "position": greeting_usage
        }),
    );
    let hover_value = hover["contents"]["value"].as_str().unwrap();
    assert!(
        hover_value.contains("private final String greeting"),
        "{hover_value}"
    );
    assert!(hover_value.contains("field"), "{hover_value}");

    let hover = client.request(
        "textDocument/hover",
        json!({
            "textDocument": {"uri": main_uri},
            "position": print_usage
        }),
    );
    let hover_value = hover["contents"]["value"].as_str().unwrap();
    assert!(
        hover_value.contains("void print(List<String> names)"),
        "{hover_value}"
    );
    assert!(hover_value.contains("method"), "{hover_value}");

    // Member completion learns `app` is a `Main` from its declaration.
    let after_dot = position_at_byte(
        &main_text,
        occurrence_byte_via_scan(&main_text, "app.print", 0) + "app.".len(),
    );
    let completion = client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": main_uri},
            "position": after_dot
        }),
    );
    let member_labels = labels(&completion);
    assert!(
        member_labels.contains(&"print".to_owned()),
        "{member_labels:?}"
    );
    assert!(
        member_labels.contains(&"greeting".to_owned()),
        "{member_labels:?}"
    );

    let after_prefix = position_at_byte(
        &main_text,
        occurrence_byte_via_scan(&main_text, "app.print", 0) + "app.pr".len(),
    );
    let completion = client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": main_uri},
            "position": after_prefix
        }),
    );
    let member_labels = labels(&completion);
    assert!(
        member_labels.contains(&"print".to_owned()),
        "{member_labels:?}"
    );
    assert!(
        !member_labels.contains(&"greeting".to_owned()),
        "{member_labels:?}"
    );

    // References are limited to the declaring type and honor includeDeclaration.
    let references = client.request(
        "textDocument/references",
        json!({
            "textDocument": {"uri": main_uri},
            "position": greeting_usage,
            "context": {"includeDeclaration": false}
        }),
    );
    let locations = references.as_array().unwrap();
    assert_eq!(locations.len(), 1, "{references}");
    assert_eq!(locations[0]["uri"], main_uri);
    assert_eq!(locations[0]["range"]["start"], greeting_usage);

    let references = client.request(
        "textDocument/references",
        json!({
            "textDocument": {"uri": main_uri},
            "position": greeting_usage,
            "context": {"includeDeclaration": true}
        }),
    );
    let locations = references.as_array().unwrap();
    assert_eq!(locations.len(), 2, "{references}");
    assert!(
        locations.iter().all(|location| location["uri"] == main_uri),
        "{references}"
    );
    assert!(
        !locations
            .iter()
            .any(|location| location["uri"] == other_uri),
        "{references}"
    );

    let references = client.request(
        "textDocument/references",
        json!({
            "textDocument": {"uri": main_uri},
            "position": print_decl,
            "context": {"includeDeclaration": false}
        }),
    );
    let locations = references.as_array().unwrap();
    assert_eq!(locations.len(), 1, "{references}");
    assert_eq!(locations[0]["range"]["start"], print_usage);

    let symbols = client.request(
        "textDocument/documentSymbol",
        json!({"textDocument": {"uri": main_uri}}),
    );
    let main_symbol = symbols
        .as_array()
        .unwrap()
        .iter()
        .find(|symbol| symbol["name"] == "Main")
        .unwrap();
    let children: Vec<&str> = main_symbol["children"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|symbol| symbol["name"].as_str())
        .collect();
    assert_eq!(children, ["greeting", "main", "print"]);
    client.close_document(&main_uri);
    client.shutdown();
}

#[test]
fn workspace_resolution_and_member_completion_follow_imports() {
    let root = project_dir("workspace");
    let source_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let main_text =
        std::fs::read_to_string(source_root.join("fixtures/demo/src/main/java/demo/Main.java"))
            .unwrap();
    let main_dir = root.join("src/demo");
    let app_dir = root.join("src/app");
    std::fs::create_dir_all(&main_dir).unwrap();
    std::fs::create_dir_all(&app_dir).unwrap();
    let main_path = main_dir.join("Main.java");
    std::fs::write(&main_path, &main_text).unwrap();
    std::fs::write(
        main_dir.join("Other.java"),
        "package demo;\npublic class Other {\n    int greeting = 0;\n    void print() {}\n}\n",
    )
    .unwrap();
    let use_text = "package demo;\n\nimport demo.Main;\n\npublic class Use {\n    void go() {\n        Main m = new Main();\n        m.print(null);\n    }\n}\n";
    let use_path = app_dir.join("Use.java");
    std::fs::write(&use_path, use_text).unwrap();
    let main_uri = file_uri(&main_path);
    let use_uri = file_uri(&use_path);

    let mut client = Client::start();
    client.initialize(&root);
    assert_eq!(client.open(&use_uri, use_text), json!([]));

    let definition = client.request(
        "textDocument/definition",
        json!({
            "textDocument": {"uri": use_uri},
            "position": position_of(use_text, "Main", 1)
        }),
    );
    assert_eq!(definition[0]["uri"], main_uri);
    assert_eq!(
        definition[0]["range"]["start"],
        position_of(&main_text, "Main", 0)
    );

    let definition = client.request(
        "textDocument/definition",
        json!({
            "textDocument": {"uri": use_uri},
            "position": position_of(use_text, "print", 0)
        }),
    );
    assert_eq!(definition[0]["uri"], main_uri, "{definition}");
    assert_eq!(
        definition[0]["range"]["start"],
        position_at_byte(
            &main_text,
            occurrence_byte_via_scan(&main_text, "void print", 0) + "void ".len()
        )
    );

    let after_dot = position_at_byte(
        use_text,
        occurrence_byte_via_scan(use_text, "m.print", 0) + "m.".len(),
    );
    let completion = client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": use_uri},
            "position": after_dot
        }),
    );
    let member_labels = labels(&completion);
    assert!(
        member_labels.contains(&"print".to_owned()),
        "package-private member in the same package is accessible: {member_labels:?}"
    );
    assert!(
        !member_labels.contains(&"greeting".to_owned()),
        "private field must not be offered across classes: {member_labels:?}"
    );

    let hover = client.request(
        "textDocument/hover",
        json!({
            "textDocument": {"uri": use_uri},
            "position": position_at_byte(
                use_text,
                occurrence_byte_via_scan(use_text, "m.print", 0) + 1
            )
        }),
    );
    let hover_value = hover["contents"]["value"].as_str().unwrap();
    assert!(hover_value.contains("Main m"), "{hover_value}");
    assert!(hover_value.contains("local variable"), "{hover_value}");

    let symbols = client.request("workspace/symbol", json!({"query": "mai"}));
    assert!(
        symbols
            .as_array()
            .unwrap()
            .iter()
            .any(|symbol| symbol["name"] == "Main"),
        "{symbols}"
    );
    client.close_document(&use_uri);
    client.shutdown();
}

#[test]
fn rename_prepare_and_scope_isolation() {
    let root = project_dir("rename");
    let text = "package demo;\n\npublic class RenameMe {\n    int count = 0;\n    void bump() { count++; }\n}\n\nclass Other {\n    int count = 1;\n    void bump() { count++; }\n}\n";
    let path = root.join("RenameMe.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    assert_eq!(client.open(&uri, text), json!([]));

    let usage = position_of(text, "count", 1);
    let prepared = client.request(
        "textDocument/prepareRename",
        json!({"textDocument": {"uri": uri}, "position": usage}),
    );
    assert_eq!(prepared["placeholder"], "count");
    assert_eq!(prepared["range"]["start"], usage);

    let edit = client.request(
        "textDocument/rename",
        json!({
            "textDocument": {"uri": uri},
            "position": usage,
            "newName": "total"
        }),
    );
    let changes = edit["changes"][&uri].as_array().unwrap();
    assert_eq!(changes.len(), 2, "{edit}");
    let starts: Vec<Value> = changes
        .iter()
        .map(|change| change["range"]["start"].clone())
        .collect();
    assert!(
        starts.contains(&position_of(text, "count", 0)),
        "{starts:?}"
    );
    assert!(
        starts.contains(&position_of(text, "count", 1)),
        "{starts:?}"
    );
    assert!(
        !starts.contains(&position_of(text, "count", 2)),
        "renamed a field in another class: {starts:?}"
    );
    assert!(
        changes.iter().all(|change| change["newText"] == "total"),
        "{edit}"
    );

    let invalid = client.request(
        "textDocument/rename",
        json!({
            "textDocument": {"uri": uri},
            "position": usage,
            "newName": "1bad"
        }),
    );
    assert!(invalid.is_null(), "{invalid}");
    let keyword = client.request(
        "textDocument/rename",
        json!({
            "textDocument": {"uri": uri},
            "position": usage,
            "newName": "class"
        }),
    );
    assert!(keyword.is_null(), "{keyword}");

    let diagnostics = client.change(&uri, 2, "public class Dup {\n    int x;\n    int x;\n}\n");
    assert!(
        diagnostics
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["message"]
                .as_str()
                .unwrap()
                .contains("duplicate field 'x'")),
        "{diagnostics}"
    );
    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn semantic_locals_inherited_members_and_var_types() {
    let root = project_dir("semantics");
    let text = "package demo;\n\nclass Base {\n    protected int value;\n    int baseField;\n}\n\nclass Child extends Base {\n    String own;\n}\n\npublic class Use {\n    int total;\n\n    void go() {\n        var child = new Child();\n        child.value++;\n        child.baseField = total;\n        child.own = \"x\";\n        int x = 1;\n        x++;\n    }\n\n    void second() {\n        int x = 2;\n        x++;\n    }\n}\n";
    let path = root.join("Use.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&uri, text);
    assert_eq!(diagnostics, json!([]));

    // Hover and definition for a local variable inferred via `var`.
    let child_decl_start = occurrence_byte_via_scan(text, "child", 0);
    let child_use_start = occurrence_byte_via_scan(text, "child.value", 0);
    let child_pos = position_at_byte(text, child_use_start + 1);
    let hover = client.request(
        "textDocument/hover",
        json!({"textDocument": {"uri": uri}, "position": child_pos}),
    );
    let hover_value = hover["contents"]["value"].as_str().unwrap();
    assert!(hover_value.contains("Child child"), "{hover_value}");
    assert!(hover_value.contains("local variable"), "{hover_value}");

    let definition = client.request(
        "textDocument/definition",
        json!({"textDocument": {"uri": uri}, "position": child_pos}),
    );
    assert_eq!(
        definition[0]["range"]["start"],
        position_at_byte(text, child_decl_start)
    );

    // Member completion follows inheritance and sees fields from Base.
    let after_dot = position_at_byte(
        text,
        occurrence_byte_via_scan(text, "child.", 0) + "child.".len(),
    );
    let completion = client.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uri}, "position": after_dot}),
    );
    let member_labels = labels(&completion);
    for expected in ["value", "baseField", "own"] {
        assert!(
            member_labels.contains(&expected.to_owned()),
            "missing {expected}: {member_labels:?}"
        );
    }
    let after_prefix = position_at_byte(
        text,
        occurrence_byte_via_scan(text, "child.va", 0) + "child.va".len(),
    );
    let completion = client.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uri}, "position": after_prefix}),
    );
    let member_labels = labels(&completion);
    assert!(
        member_labels.contains(&"value".to_owned()),
        "{member_labels:?}"
    );
    assert!(
        !member_labels.contains(&"own".to_owned()),
        "{member_labels:?}"
    );

    // Definition of an inherited field resolves to the base declaration.
    let value_use = position_at_byte(
        text,
        occurrence_byte_via_scan(text, "child.value", 0) + "child.".len(),
    );
    let definition = client.request(
        "textDocument/definition",
        json!({"textDocument": {"uri": uri}, "position": value_use}),
    );
    assert_eq!(
        definition[0]["range"]["start"],
        position_of(text, "value", 0)
    );
    let hover = client.request(
        "textDocument/hover",
        json!({"textDocument": {"uri": uri}, "position": value_use}),
    );
    let hover_value = hover["contents"]["value"].as_str().unwrap();
    assert!(hover_value.contains("protected int value"), "{hover_value}");

    // References/rename for locals stay inside their own declaration scope.
    let first_x = occurrence_byte_via_scan(text, "        int x = 1;", 0) + "        int ".len();
    let second_x = occurrence_byte_via_scan(text, "        int x = 2;", 0) + "        int ".len();
    let x_use = occurrence_byte_via_scan(text, "x++", 0);
    let hover = client.request(
        "textDocument/hover",
        json!({"textDocument": {"uri": uri}, "position": position_at_byte(text, x_use + 1)}),
    );
    assert!(
        hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("int x"),
        "{hover}"
    );
    let references = client.request(
        "textDocument/references",
        json!({
            "textDocument": {"uri": uri},
            "position": position_at_byte(text, x_use + 1),
            "context": {"includeDeclaration": false}
        }),
    );
    let locations = references.as_array().unwrap();
    assert_eq!(locations.len(), 1, "{references}");
    assert_eq!(
        locations[0]["range"]["start"],
        position_at_byte(text, x_use)
    );

    let edit = client.request(
        "textDocument/rename",
        json!({
            "textDocument": {"uri": uri},
            "position": position_at_byte(text, x_use + 1),
            "newName": "counter"
        }),
    );
    let changes = edit["changes"][&uri].as_array().unwrap();
    assert_eq!(changes.len(), 2, "{edit}");
    let starts: Vec<Value> = changes
        .iter()
        .map(|change| change["range"]["start"].clone())
        .collect();
    assert!(
        starts.contains(&position_at_byte(text, first_x)),
        "{starts:?}"
    );
    assert!(
        starts.contains(&position_at_byte(text, x_use)),
        "{starts:?}"
    );
    assert!(
        !starts.contains(&position_at_byte(text, second_x)),
        "{starts:?}"
    );

    // Completion in scope offers the local variable and its type detail.
    let completion = client.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uri}, "position": position_at_byte(text, x_use + 1)}),
    );
    let items = completion["items"].as_array().unwrap();
    let local_item = items
        .iter()
        .find(|item| item["label"] == "x")
        .unwrap_or_else(|| panic!("no local x in {completion}"));
    assert_eq!(local_item["detail"], "int x");
    assert_eq!(local_item["kind"], 6);

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn jdk_builtins_hover_definition_and_completion() {
    let root = project_dir("builtins");
    let text = "package demo;\nimport java.util.List;\nimport java.util.ArrayList;\n\npublic class Builtins {\n    void run() {\n        List<String> names = new ArrayList<>();\n        int n = names.size();\n        System.out.println(n);\n        String text = \"hello\";\n        int len = text.length();\n    }\n}\n";
    let path = root.join("Builtins.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    assert_eq!(client.open(&uri, text), json!([]));

    // Member completion for a variable of type java.util.List.
    let names_dot = occurrence_byte_via_scan(text, "names.size", 0) + "names.".len();
    let completion = client.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uri}, "position": position_at_byte(text, names_dot)}),
    );
    let member_labels = labels(&completion);
    for expected in ["size", "get", "add", "iterator", "isEmpty"] {
        assert!(
            member_labels.contains(&expected.to_owned()),
            "missing {expected} in {member_labels:?}"
        );
    }

    // Hover and definition for a JDK method.
    let size_pos = position_at_byte(text, names_dot);
    let hover = client.request(
        "textDocument/hover",
        json!({"textDocument": {"uri": uri}, "position": size_pos}),
    );
    let hover_value = hover["contents"]["value"].as_str().unwrap();
    assert!(hover_value.contains("int size()"), "{hover_value}");
    assert!(hover_value.contains("List"), "{hover_value}");
    assert!(hover_value.contains("java.util"), "{hover_value}");
    let definition = client.request(
        "textDocument/definition",
        json!({"textDocument": {"uri": uri}, "position": size_pos}),
    );
    assert!(
        definition.is_null()
            || definition[0]["uri"].as_str().is_some_and(|uri| {
                uri.ends_with(".java")
                    || uri.ends_with(".jmod")
                    || uri.ends_with(".jar")
                    || uri.ends_with("/modules")
                    || uri.starts_with("jdt://")
            }),
        "{definition}"
    );

    // Static fields and chained builtin receivers: System.out.println.
    let system_dot = occurrence_byte_via_scan(text, "System.out", 0) + "System.".len();
    let completion = client.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uri}, "position": position_at_byte(text, system_dot)}),
    );
    let system_labels = labels(&completion);
    assert!(
        system_labels.contains(&"out".to_owned()),
        "{system_labels:?}"
    );
    assert!(
        system_labels.contains(&"currentTimeMillis".to_owned()),
        "{system_labels:?}"
    );

    let out_dot = occurrence_byte_via_scan(text, "System.out.println", 0) + "System.out.".len();
    let completion = client.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uri}, "position": position_at_byte(text, out_dot)}),
    );
    let stream_labels = labels(&completion);
    assert!(
        stream_labels.contains(&"println".to_owned()),
        "{stream_labels:?}"
    );
    assert!(
        stream_labels.contains(&"print".to_owned()),
        "{stream_labels:?}"
    );

    let println_pos = position_at_byte(text, occurrence_byte_via_scan(text, "println", 0) + 1);
    let hover = client.request(
        "textDocument/hover",
        json!({"textDocument": {"uri": uri}, "position": println_pos}),
    );
    let hover_value = hover["contents"]["value"].as_str().unwrap();
    assert!(hover_value.contains("void println(int x)"), "{hover_value}");
    assert!(hover_value.contains("PrintStream"), "{hover_value}");

    // Builtin String members.
    let text_dot = occurrence_byte_via_scan(text, "text.length", 0) + "text.".len();
    let completion = client.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uri}, "position": position_at_byte(text, text_dot)}),
    );
    let string_labels = labels(&completion);
    for expected in ["length", "substring", "equals", "toUpperCase", "contains"] {
        assert!(
            string_labels.contains(&expected.to_owned()),
            "missing {expected}: {string_labels:?}"
        );
    }

    // Builtin type names are offered by prefix completion and hoverable.
    let string_start = occurrence_byte_via_scan(text, "String text", 0);
    let completion = client.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uri}, "position": position_at_byte(text, string_start + 3)}),
    );
    let type_labels = labels(&completion);
    assert!(
        type_labels.contains(&"String".to_owned()),
        "{type_labels:?}"
    );
    assert!(
        type_labels.contains(&"StringBuilder".to_owned()),
        "{type_labels:?}"
    );
    let hover = client.request(
        "textDocument/hover",
        json!({"textDocument": {"uri": uri}, "position": position_at_byte(text, string_start + 2)}),
    );
    let hover_value = hover["contents"]["value"].as_str().unwrap();
    assert!(hover_value.contains("public class String"), "{hover_value}");
    assert!(hover_value.contains("java.lang"), "{hover_value}");

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn static_import_resolution_import_completion_and_diagnostics() {
    let root = project_dir("imports");
    let valid = "package demo;\nimport static java.lang.Math.max;\nimport java.util.*;\n\npublic class MathUse {\n    int run() { return max(1, 2); }\n}\n";
    let path = root.join("MathUse.java");
    std::fs::write(&path, valid).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    assert_eq!(client.open(&uri, valid), json!([]));

    let max_start = occurrence_byte_via_scan(valid, "max(1", 0);
    let hover = client.request(
        "textDocument/hover",
        json!({"textDocument": {"uri": uri}, "position": position_at_byte(valid, max_start + 1)}),
    );
    let hover_value = hover["contents"]["value"].as_str().unwrap();
    assert!(
        hover_value.contains("int max(int a, int b)"),
        "{hover_value}"
    );
    assert!(hover_value.contains("Math"), "{hover_value}");
    assert!(hover_value.contains("java.lang"), "{hover_value}");
    let definition = client.request(
        "textDocument/definition",
        json!({"textDocument": {"uri": uri}, "position": position_at_byte(valid, max_start + 1)}),
    );
    assert!(
        definition.is_null()
            || definition[0]["uri"].as_str().is_some_and(|uri| {
                uri.ends_with(".java")
                    || uri.ends_with(".jmod")
                    || uri.ends_with(".jar")
                    || uri.ends_with("/modules")
                    || uri.starts_with("jdt://")
            }),
        "{definition}"
    );

    let completion = client.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uri}, "position": position_at_byte(valid, max_start + 2)}),
    );
    let static_labels = labels(&completion);
    assert!(
        static_labels.contains(&"max".to_owned()),
        "{static_labels:?}"
    );

    // Import statement completion from the builtin JDK index.
    let partial_import = "package demo;\nimport java.ut";
    let diagnostics = client.change(&uri, 2, partial_import);
    assert!(!diagnostics.as_array().unwrap().is_empty());
    let completion = client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": uri},
            "position": position_at_byte(partial_import, partial_import.len())
        }),
    );
    let import_labels = labels(&completion);
    assert!(
        import_labels.contains(&"java.util.List".to_owned()),
        "{import_labels:?}"
    );
    assert!(
        import_labels.contains(&"java.util.Map".to_owned()),
        "{import_labels:?}"
    );

    let partial_static = "package demo;\nimport static java.lang.Math.m";
    client.change(&uri, 3, partial_static);
    let completion = client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": uri},
            "position": position_at_byte(partial_static, partial_static.len())
        }),
    );
    let static_import_labels = labels(&completion);
    assert!(
        static_import_labels.contains(&"java.lang.Math.max".to_owned()),
        "{static_import_labels:?}"
    );
    assert!(
        static_import_labels.contains(&"java.lang.Math.min".to_owned()),
        "{static_import_labels:?}"
    );

    // Safe semantic diagnostics: duplicate/conflicting imports and locals.
    let duplicate = "import java.util.List;\nimport java.util.List;\nimport java.util.Set;\nimport java.awt.List;\nclass Dup {\n    void f() {\n        int x = 1;\n        int x = 2;\n    }\n}\n";
    let diagnostics = client.change(&uri, 4, duplicate);
    let messages: Vec<&str> = diagnostics
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["message"].as_str())
        .collect();
    assert!(
        messages.contains(&"duplicate import 'java.util.List'"),
        "{messages:?}"
    );
    let duplicate_diagnostic = diagnostics
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["message"] == "duplicate import 'java.util.List'")
        .expect("duplicate import diagnostic");
    assert_eq!(duplicate_diagnostic["severity"], 2);
    assert!(
        messages
            .iter()
            .any(|message| message.starts_with("conflicting import for 'List'")),
        "{messages:?}"
    );
    assert!(
        messages.contains(&"duplicate local variable 'x'"),
        "{messages:?}"
    );
    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn signature_help_for_local_and_builtin_calls() {
    let root = project_dir("signature");
    let text = "package demo;\nimport java.util.List;\nimport java.util.ArrayList;\n\npublic class Sig {\n    void target(int a, String b, List<String> c) {}\n    void run() {\n        target(1, \"x\", new ArrayList<>());\n        List<String> names = new ArrayList<>();\n        String n = names.get(0);\n        System.out.println(n);\n        String text = \"hello\";\n        text.substring(0, 1);\n        Math.max(1, 2);\n    }\n}\n";
    let path = root.join("Sig.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    assert_eq!(client.open(&uri, text), json!([]));

    // Local method: first parameter and then the second after a comma.
    let target_open = occurrence_byte_via_scan(text, "target(1", 0) + "target(".len();
    let help = client.request(
        "textDocument/signatureHelp",
        json!({"textDocument": {"uri": uri}, "position": position_at_byte(text, target_open)}),
    );
    assert_eq!(
        help["signatures"][0]["label"],
        "void target(int a, String b, List<String> c)"
    );
    assert_eq!(help["activeParameter"], 0);
    let params: Vec<&str> = help["signatures"][0]["parameters"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|param| param["label"].as_str())
        .collect();
    assert_eq!(params, ["int a", "String b", "List<String> c"]);

    let second_arg = occurrence_byte_via_scan(text, "target(1, ", 0) + "target(1, ".len();
    let help = client.request(
        "textDocument/signatureHelp",
        json!({"textDocument": {"uri": uri}, "position": position_at_byte(text, second_arg)}),
    );
    assert_eq!(help["activeParameter"], 1);

    // Builtin method on a typed variable.
    let get_open = occurrence_byte_via_scan(text, "names.get(0", 0) + "names.get(".len();
    let help = client.request(
        "textDocument/signatureHelp",
        json!({"textDocument": {"uri": uri}, "position": position_at_byte(text, get_open)}),
    );
    let get_signatures: Vec<&str> = help["signatures"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|sig| sig["label"].as_str())
        .collect();
    assert!(
        get_signatures
            .iter()
            .any(|sig| sig.contains("get(int index)")),
        "{help}"
    );

    // Overload selection: substring has 1-arg and 2-arg overloads.
    let substring_second =
        occurrence_byte_via_scan(text, "text.substring(0, ", 0) + "text.substring(0, ".len();
    let help = client.request(
        "textDocument/signatureHelp",
        json!({"textDocument": {"uri": uri}, "position": position_at_byte(text, substring_second)}),
    );
    let active = help["activeSignature"].as_u64().unwrap() as usize;
    let active_label = help["signatures"][active]["label"].as_str().unwrap();
    assert!(
        active_label.contains("substring(int beginIndex, int endIndex)"),
        "{help}"
    );
    assert_eq!(help["activeParameter"], 1);

    // Static field chain receiver: System.out.println.
    let println_open =
        occurrence_byte_via_scan(text, "System.out.println(", 0) + "System.out.println(".len();
    let help = client.request(
        "textDocument/signatureHelp",
        json!({"textDocument": {"uri": uri}, "position": position_at_byte(text, println_open)}),
    );
    let println_signatures: Vec<&str> = help["signatures"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|sig| sig["label"].as_str())
        .collect();
    assert!(
        println_signatures.contains(&"void println(String x)"),
        "{help}"
    );

    // Builtin static method with overloads.
    let max_open = occurrence_byte_via_scan(text, "Math.max(", 0) + "Math.max(".len();
    let help = client.request(
        "textDocument/signatureHelp",
        json!({"textDocument": {"uri": uri}, "position": position_at_byte(text, max_open)}),
    );
    let max_signatures: Vec<&str> = help["signatures"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|sig| sig["label"].as_str())
        .collect();
    assert!(max_signatures.contains(&"int max(int a, int b)"), "{help}");
    assert!(
        max_signatures.contains(&"double max(double a, double b)"),
        "{help}"
    );

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn code_actions_add_import_organize_and_remove_duplicates() {
    let root = project_dir("code-actions");
    let path = root.join("CodeActions.java");
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);

    let messy = "package demo;\nimport java.util.Set;\nimport java.util.List;\nimport java.util.List;\nimport java.util.ArrayList;\nimport java.awt.List;\n\nclass CodeActions {\n    List<String> names;\n}\n";
    std::fs::write(&path, messy).unwrap();
    let _ = client.open(&uri, messy);

    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}},
            "context": {"diagnostics": [], "only": ["source.organizeImports"]}
        }),
    );
    let organize = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["kind"] == "source.organizeImports")
        .unwrap_or_else(|| panic!("no organize action: {actions}"));
    let edit = &organize["edit"]["changes"][&uri][0];
    assert_eq!(edit["range"]["start"]["line"], 1);
    assert_eq!(
        edit["newText"],
        "import java.awt.List;\nimport java.util.List;"
    );

    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": {"line": 3, "character": 0}, "end": {"line": 3, "character": 0}},
            "context": {"diagnostics": []}
        }),
    );
    let list = actions.as_array().unwrap();
    let duplicate = list
        .iter()
        .find(|action| action["title"] == "Remove duplicate import 'java.util.List'")
        .unwrap_or_else(|| panic!("no duplicate quickfix: {actions}"));
    assert_eq!(
        duplicate["edit"]["changes"][&uri][0]["range"]["start"]["line"],
        3
    );
    assert_eq!(duplicate["edit"]["changes"][&uri][0]["newText"], "");
    let conflicting = list
        .iter()
        .find(|action| action["title"] == "Remove conflicting import 'java.awt.List'")
        .unwrap_or_else(|| panic!("no conflicting quickfix: {actions}"));
    assert_eq!(
        conflicting["edit"]["changes"][&uri][0]["range"]["start"]["line"],
        5
    );

    // Missing builtin import: offer a quick fix at the type name.
    let missing = "package demo;\n\nclass UsesList {\n    List<String> names;\n}\n";
    client.change(&uri, 2, missing);
    let list_pos = occurrence_byte_via_scan(missing, "List<String>", 0) + 1;
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": position_at_byte(missing, list_pos), "end": position_at_byte(missing, list_pos)},
            "context": {"diagnostics": [], "only": ["quickfix"]}
        }),
    );
    let add_import = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["title"] == "Add import 'java.util.List'")
        .unwrap_or_else(|| panic!("no add-import action: {actions}"));
    let edit = &add_import["edit"]["changes"][&uri][0];
    assert!(
        edit["newText"]
            .as_str()
            .unwrap()
            .contains("import java.util.List;"),
        "{edit}"
    );
    assert_eq!(edit["range"]["start"]["line"], 0);
    assert_eq!(edit["range"]["start"]["character"], 13);

    // java.lang types never need an explicit import.
    let string_doc = "class UsesString {\n    String s;\n}\n";
    client.change(&uri, 3, string_doc);
    let string_pos = occurrence_byte_via_scan(string_doc, "String s", 0) + 1;
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": position_at_byte(string_doc, string_pos), "end": position_at_byte(string_doc, string_pos)},
            "context": {"diagnostics": []}
        }),
    );
    assert!(
        !actions.as_array().unwrap().iter().any(|action| {
            action["title"]
                .as_str()
                .unwrap_or("")
                .contains("import 'java.lang.String'")
        }),
        "{actions}"
    );

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn highlights_folding_and_selection_ranges() {
    let root = project_dir("ranges");
    let text = "package demo;\nimport java.util.List;\nimport java.util.Map;\nimport java.util.ArrayList;\n\npublic class Ranges {\n    int greeting = 1;\n    void run() {\n        int local = greeting;\n        local++;\n        if (local > 0) {\n            local--;\n        }\n    }\n}\n";
    let path = root.join("Ranges.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&uri, text);
    assert!(
        !diagnostics
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["severity"] == 1),
        "unexpected error diagnostics: {diagnostics}"
    );

    // Document highlight for a field: declaration and usage in the same file.
    let greeting_usage = position_of(text, "greeting", 1);
    let highlights = client.request(
        "textDocument/documentHighlight",
        json!({"textDocument": {"uri": uri}, "position": greeting_usage}),
    );
    let items = highlights.as_array().unwrap();
    assert_eq!(items.len(), 2, "{highlights}");
    assert!(
        items
            .iter()
            .all(|item| item["range"]["start"]["line"].is_u64())
    );

    // Folding: imports block and brace regions.
    let folds = client.request(
        "textDocument/foldingRange",
        json!({"textDocument": {"uri": uri}}),
    );
    let folds = folds.as_array().unwrap();
    assert!(
        folds.iter().any(|fold| {
            fold["kind"] == "imports" && fold["startLine"] == 1 && fold["endLine"] == 3
        }),
        "{folds:?}"
    );
    assert!(
        folds.iter().any(|fold| {
            fold["kind"] == "region"
                && fold["startLine"].as_u64().unwrap() <= 5
                && fold["endLine"].as_u64().unwrap() >= 13
        }),
        "{folds:?}"
    );

    // Selection range: token -> enclosing constructs -> line -> document.
    let local_use = occurrence_byte_via_scan(text, "local++", 0);
    let selection = client.request(
        "textDocument/selectionRange",
        json!({
            "textDocument": {"uri": uri},
            "positions": [position_at_byte(text, local_use + 1)]
        }),
    );
    let first = &selection[0];
    let mut ranges = Vec::new();
    let mut current = Some(first);
    while let Some(node) = current {
        if node.is_null() {
            break;
        }
        ranges.push(node["range"].clone());
        current = node.get("parent");
    }
    assert!(ranges.len() >= 4, "{selection}");
    assert_eq!(ranges[0]["start"], position_at_byte(text, local_use));
    assert_eq!(
        ranges[0]["end"],
        position_at_byte(text, local_use + "local".len())
    );
    let last = ranges.last().unwrap();
    assert_eq!(last["start"], json!({"line": 0, "character": 0}));
    assert_eq!(last["end"], position_at_byte(text, text.len()));
    for pair in ranges.windows(2) {
        let inner_start = &pair[0]["start"];
        let inner_end = &pair[0]["end"];
        let outer_start = &pair[1]["start"];
        let outer_end = &pair[1]["end"];
        let inner_line = inner_start["line"].as_u64().unwrap();
        let outer_line = outer_start["line"].as_u64().unwrap();
        let inner_char = inner_start["character"].as_u64().unwrap();
        let outer_char = outer_start["character"].as_u64().unwrap();
        assert!(
            outer_line < inner_line || (outer_line == inner_line && outer_char <= inner_char),
            "parent does not contain start: {pair:?}"
        );
        let inner_end_line = inner_end["line"].as_u64().unwrap();
        let outer_end_line = outer_end["line"].as_u64().unwrap();
        let inner_end_char = inner_end["character"].as_u64().unwrap();
        let outer_end_char = outer_end["character"].as_u64().unwrap();
        assert!(
            outer_end_line > inner_end_line
                || (outer_end_line == inner_end_line && outer_end_char >= inner_end_char),
            "parent does not contain end: {pair:?}"
        );
    }

    // Multiple positions are processed independently.
    let second_pos = position_of(text, "greeting", 1);
    let selection = client.request(
        "textDocument/selectionRange",
        json!({
            "textDocument": {"uri": uri},
            "positions": [position_at_byte(text, local_use + 1), second_pos]
        }),
    );
    assert_eq!(selection.as_array().unwrap().len(), 2);

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn hierarchy_implementation_type_definition_and_semantic_tokens() {
    let root = project_dir("hierarchy");
    let text = "package demo;\n\ninterface Greeter {\n    void greet();\n}\n\nclass Base implements Greeter {\n    public void greet() {}\n}\n\nclass Child extends Base {\n}\n\nclass Use {\n    void run() {\n        Child child = new Child();\n        child.greet();\n    }\n}\n";
    let path = root.join("Hierarchy.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    assert_eq!(client.open(&uri, text), json!([]));

    let prepared = client.request(
        "textDocument/prepareTypeHierarchy",
        json!({
            "textDocument": {"uri": uri},
            "position": position_of(text, "Base", 0)
        }),
    );
    let base_item = prepared[0].clone();
    assert_eq!(base_item["name"], "Base");
    assert_eq!(base_item["kind"], 5);

    let supertypes = client.request("typeHierarchy/supertypes", json!({"item": base_item}));
    let names: Vec<&str> = supertypes
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["name"].as_str())
        .collect();
    assert_eq!(names, ["Greeter"], "{supertypes}");

    let subtypes = client.request("typeHierarchy/subtypes", json!({"item": base_item}));
    let names: Vec<&str> = subtypes
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["name"].as_str())
        .collect();
    assert_eq!(names, ["Child"], "{subtypes}");

    let implementations = client.request(
        "textDocument/implementation",
        json!({
            "textDocument": {"uri": uri},
            "position": position_of(text, "Greeter", 0)
        }),
    );
    let impl_names: Vec<u64> = implementations
        .as_array()
        .unwrap()
        .iter()
        .map(|location| location["range"]["start"]["line"].as_u64().unwrap())
        .collect();
    assert_eq!(impl_names.len(), 2, "{implementations}");

    let child_usage = occurrence_byte_via_scan(text, "child.greet", 0) + 1;
    let type_definition = client.request(
        "textDocument/typeDefinition",
        json!({
            "textDocument": {"uri": uri},
            "position": position_at_byte(text, child_usage)
        }),
    );
    assert_eq!(
        type_definition[0]["range"]["start"],
        position_of(text, "Child", 0),
        "{type_definition}"
    );

    let tokens = client.request(
        "textDocument/semanticTokens/full",
        json!({"textDocument": {"uri": uri}}),
    );
    let data: Vec<u64> = tokens["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_u64().unwrap())
        .collect();
    assert!(!data.is_empty());
    assert_eq!(data.len() % 5, 0, "{data:?}");
    let mut decoded = Vec::new();
    let mut line = 0u64;
    let mut character = 0u64;
    for chunk in data.chunks(5) {
        line += chunk[0];
        character = if chunk[0] == 0 {
            character + chunk[1]
        } else {
            chunk[1]
        };
        decoded.push((line, character, chunk[2], chunk[3]));
    }
    let greeter_pos = position_of(text, "Greeter", 0);
    assert!(
        decoded.iter().any(|(l, c, _, typ)| {
            *l == greeter_pos["line"].as_u64().unwrap()
                && *c == greeter_pos["character"].as_u64().unwrap()
                && *typ == 4
        }),
        "{decoded:?}"
    );
    let child_pos = occurrence_byte_via_scan(text, "child.greet", 0);
    let child_lsp = position_at_byte(text, child_pos);
    assert!(
        decoded.iter().any(|(l, c, _, typ)| {
            *l == child_lsp["line"].as_u64().unwrap()
                && *c == child_lsp["character"].as_u64().unwrap()
                && *typ == 8
        }),
        "{decoded:?}"
    );
    let class_pos = position_of(text, "class", 0);
    assert!(
        decoded.iter().any(|(l, c, _, typ)| {
            *l == class_pos["line"].as_u64().unwrap()
                && *c == class_pos["character"].as_u64().unwrap()
                && *typ == 15
        }),
        "{decoded:?}"
    );

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn call_hierarchy_incoming_and_outgoing() {
    let root = project_dir("call-hierarchy");
    let calls_text = "package demo;\npublic class Calls {\n    void callee(int x) {}\n    void target() {\n        callee(1);\n        helper();\n    }\n    void helper() {}\n    void caller() {\n        target();\n        callee(2);\n    }\n}\n";
    let calls_path = root.join("Calls.java");
    std::fs::write(&calls_path, calls_text).unwrap();
    let external_text = "package demo;\npublic class External {\n    void ext() {\n        new Calls().target();\n    }\n}\n";
    let external_path = root.join("External.java");
    std::fs::write(&external_path, external_text).unwrap();
    let uri = file_uri(&calls_path);
    let external_uri = file_uri(&external_path);
    let mut client = Client::start();
    client.initialize(&root);
    assert_eq!(client.open(&uri, calls_text), json!([]));

    let prepared = client.request(
        "textDocument/prepareCallHierarchy",
        json!({
            "textDocument": {"uri": uri},
            "position": position_of(calls_text, "target", 0)
        }),
    );
    let target_item = prepared[0].clone();
    assert_eq!(target_item["name"], "target");
    assert_eq!(target_item["kind"], 6);
    assert_eq!(target_item["data"]["owner"], "Calls");

    let outgoing = client.request("callHierarchy/outgoingCalls", json!({"item": target_item}));
    let outgoing_items = outgoing.as_array().unwrap();
    let to_names: Vec<&str> = outgoing_items
        .iter()
        .filter_map(|entry| entry["to"]["name"].as_str())
        .collect();
    assert!(to_names.contains(&"callee"), "{outgoing}");
    assert!(to_names.contains(&"helper"), "{outgoing}");
    assert!(
        outgoing_items
            .iter()
            .all(|entry| { !entry["fromRanges"].as_array().unwrap().is_empty() })
    );

    let incoming = client.request("callHierarchy/incomingCalls", json!({"item": target_item}));
    let incoming_items = incoming.as_array().unwrap();
    let from_names: Vec<&str> = incoming_items
        .iter()
        .filter_map(|entry| entry["from"]["name"].as_str())
        .collect();
    assert!(from_names.contains(&"caller"), "{incoming}");
    assert!(from_names.contains(&"ext"), "{incoming}");
    let ext_entry = incoming_items
        .iter()
        .find(|entry| entry["from"]["name"] == "ext")
        .unwrap();
    assert_eq!(ext_entry["from"]["uri"], external_uri);
    assert_eq!(ext_entry["fromRanges"].as_array().unwrap().len(), 1);

    // Incoming calls of a method called from two methods in the same file.
    let callee_item = client.request(
        "textDocument/prepareCallHierarchy",
        json!({
            "textDocument": {"uri": uri},
            "position": position_of(calls_text, "callee", 0)
        }),
    )[0]
    .clone();
    let incoming = client.request("callHierarchy/incomingCalls", json!({"item": callee_item}));
    let from_names: Vec<&str> = incoming
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["from"]["name"].as_str())
        .collect();
    assert!(from_names.contains(&"target"), "{incoming}");
    assert!(from_names.contains(&"caller"), "{incoming}");

    // Cross-file outgoing calls: External.ext() calls Calls.target().
    let diagnostics = client.open(&external_uri, external_text);
    assert_eq!(diagnostics, json!([]));
    let ext_item = client.request(
        "textDocument/prepareCallHierarchy",
        json!({
            "textDocument": {"uri": external_uri},
            "position": position_of(external_text, "ext", 0)
        }),
    )[0]
    .clone();
    let outgoing = client.request("callHierarchy/outgoingCalls", json!({"item": ext_item}));
    let target_entry = outgoing
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["to"]["name"] == "target")
        .unwrap_or_else(|| panic!("no cross-file outgoing target: {outgoing}"));
    assert_eq!(target_entry["to"]["uri"], uri);
    assert!(!target_entry["fromRanges"].as_array().unwrap().is_empty());

    client.close_document(&external_uri);
    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn formatting_returns_full_document_edit_and_is_idempotent() {
    let root = project_dir("formatting");
    let source =
        "package demo;\nclass Messy {\nvoid run() {\nint x = 1;\n\n\nif (x > 0) {\nx--;\n}\n}\n}\n";
    let path = root.join("Messy.java");
    std::fs::write(&path, source).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&uri, source);
    assert_eq!(diagnostics, json!([]));
    let edits = client.request(
        "textDocument/formatting",
        json!({
            "textDocument": {"uri": uri},
            "options": {"tabSize": 2, "insertSpaces": false}
        }),
    );
    let edits = edits.as_array().unwrap();
    assert_eq!(edits.len(), 1, "{edits:?}");
    assert_eq!(
        edits[0]["range"]["start"],
        json!({"line": 0, "character": 0})
    );
    let formatted = edits[0]["newText"].as_str().unwrap();
    assert_eq!(
        formatted,
        "package demo;\nclass Messy {\n\tvoid run() {\n\t\tint x = 1;\n\n\t\tif (x > 0) {\n\t\t\tx--;\n\t\t}\n\t}\n}\n"
    );
    let diagnostics = client.change(&uri, 2, formatted);
    assert_eq!(diagnostics, json!([]));
    let edits = client.request(
        "textDocument/formatting",
        json!({
            "textDocument": {"uri": uri},
            "options": {"tabSize": 2, "insertSpaces": false}
        }),
    );
    assert_eq!(edits, json!([]));
    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn code_action_generates_override_and_implement_stubs() {
    let root = project_dir("overrides");
    let source = "package demo;\n\ninterface Greeter {\n    void greet(String name);\n}\n\nclass Impl implements Greeter {\n    void existing() {}\n}\n";
    let path = root.join("Impl.java");
    std::fs::write(&path, source).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&uri, source);
    assert_eq!(diagnostics.as_array().unwrap().len(), 1, "{diagnostics}");
    assert_eq!(diagnostics[0]["code"], "abstract-missing");
    assert_eq!(
        diagnostics[0]["message"],
        "Impl is not abstract and does not override abstract method greet()"
    );
    let impl_pos = position_of(source, "Impl", 0);
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": impl_pos, "end": impl_pos},
            "context": {"diagnostics": [], "only": ["quickfix"]}
        }),
    );
    let action = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| {
            action["title"]
                .as_str()
                .unwrap_or("")
                .contains("Override/implement")
        })
        .unwrap_or_else(|| panic!("no override action: {actions}"));
    assert_eq!(action["kind"], "quickfix");
    let edit = &action["edit"]["changes"][&uri][0];
    let new_text = edit["newText"].as_str().unwrap();
    assert!(new_text.contains("@Override"), "{new_text}");
    assert!(
        new_text.contains("public void greet(String name)"),
        "{new_text}"
    );
    assert!(
        new_text.contains("throw new UnsupportedOperationException(\"TODO\");"),
        "{new_text}"
    );
    assert!(
        !new_text.contains("existing"),
        "must not override existing methods: {new_text}"
    );

    // Builtin interface List produces multiple stubs.
    let list_source = "import java.util.List;\nclass MyList implements List<String> {\n}\n";
    client.change(&uri, 2, list_source);
    let my_pos = position_of(list_source, "MyList", 0);
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": my_pos, "end": my_pos},
            "context": {"diagnostics": [], "only": ["quickfix"]}
        }),
    );
    let action = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| {
            action["title"]
                .as_str()
                .unwrap_or("")
                .contains("Override/implement")
        })
        .unwrap_or_else(|| panic!("no List override action: {actions}"));
    let new_text = action["edit"]["changes"][&uri][0]["newText"]
        .as_str()
        .unwrap();
    assert!(new_text.contains("public int size()"), "{new_text}");
    assert!(
        new_text.contains("public String get(int index)"),
        "{new_text}"
    );

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn comments_are_folded_and_emitted_as_semantic_tokens() {
    let root = project_dir("comments");
    let text = "package demo;\n/**\n * Doc\n */\nclass Comments {\n    // one\n    // two\n    /* block\n       more */\n    void run() {\n        String s = \"// not a comment\";\n    }\n}\n";
    let path = root.join("Comments.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    assert_eq!(client.open(&uri, text), json!([]));

    let folds = client.request(
        "textDocument/foldingRange",
        json!({"textDocument": {"uri": uri}}),
    );
    let folds = folds.as_array().unwrap();
    for expected in [(1, 3), (5, 6), (7, 8)] {
        assert!(
            folds.iter().any(|fold| {
                fold["kind"] == "comment"
                    && fold["startLine"] == expected.0
                    && fold["endLine"] == expected.1
            }),
            "missing fold {expected:?} in {folds:?}"
        );
    }

    let tokens = client.request(
        "textDocument/semanticTokens/full",
        json!({"textDocument": {"uri": uri}}),
    );
    let data: Vec<u64> = tokens["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_u64().unwrap())
        .collect();
    let mut line = 0u64;
    let mut character = 0u64;
    let mut comment_lines = Vec::new();
    for chunk in data.chunks(5) {
        line += chunk[0];
        character = if chunk[0] == 0 {
            character + chunk[1]
        } else {
            chunk[1]
        };
        if chunk[3] == 17 {
            comment_lines.push(line);
        }
    }
    for expected in [1u64, 2, 3, 5, 6, 7, 8] {
        assert!(
            comment_lines.contains(&expected),
            "missing comment token line {expected}: {comment_lines:?}"
        );
    }
    assert!(
        !comment_lines.contains(&10),
        "string literal treated as comment"
    );

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn unused_import_warning_and_quickfix() {
    let root = project_dir("unused-imports");
    let text = "package demo;\nimport java.util.List;\nimport java.util.Set;\n\nclass UsesList {\n    List<String> names;\n}\n";
    let path = root.join("UsesList.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&uri, text);
    let items = diagnostics.as_array().unwrap();
    let unused = items
        .iter()
        .find(|item| item["code"] == "unused-import")
        .unwrap_or_else(|| panic!("no unused import warning: {diagnostics}"));
    assert_eq!(unused["severity"], 2);
    assert_eq!(unused["message"], "unused import 'java.util.Set'");
    assert_eq!(unused["range"]["start"]["line"], 2);
    assert!(
        !items
            .iter()
            .any(|item| item["message"] == "unused import 'java.util.List'"),
        "{diagnostics}"
    );

    let set_pos = position_of(text, "Set", 0);
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": set_pos, "end": set_pos},
            "context": {"diagnostics": [], "only": ["quickfix"]}
        }),
    );
    let remove = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["title"] == "Remove unused import 'java.util.Set'")
        .unwrap_or_else(|| panic!("no unused import quickfix: {actions}"));
    assert_eq!(
        remove["edit"]["changes"][&uri][0]["range"]["start"]["line"],
        2
    );
    assert_eq!(remove["edit"]["changes"][&uri][0]["newText"], "");

    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}},
            "context": {"diagnostics": [], "only": ["source.organizeImports"]}
        }),
    );
    let organize = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["kind"] == "source.organizeImports")
        .unwrap();
    assert_eq!(
        organize["edit"]["changes"][&uri][0]["newText"],
        "import java.util.List;"
    );

    client.close_document(&uri);
    client.shutdown();
}

fn test_cp_utf8(cp: &mut Vec<Vec<u8>>, text: &str) -> u16 {
    let mut entry = vec![1u8];
    entry.extend_from_slice(&(text.len() as u16).to_be_bytes());
    entry.extend_from_slice(text.as_bytes());
    cp.push(entry);
    cp.len() as u16
}

fn test_cp_class(cp: &mut Vec<Vec<u8>>, name: &str) -> u16 {
    let name_index = test_cp_utf8(cp, name);
    let mut entry = vec![7u8];
    entry.extend_from_slice(&name_index.to_be_bytes());
    cp.push(entry);
    cp.len() as u16
}

fn test_attr(cp: &mut Vec<Vec<u8>>, name: &str, payload: &[u8]) -> Vec<u8> {
    let name_index = test_cp_utf8(cp, name);
    let mut attr = Vec::new();
    attr.extend_from_slice(&name_index.to_be_bytes());
    attr.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    attr.extend_from_slice(payload);
    attr
}

#[allow(clippy::type_complexity)]
fn build_test_class(
    this_internal: &str,
    signature: Option<&str>,
    super_internal: &str,
    fields: &[(&str, &str, Option<&str>, u16)],
    methods: &[(&str, &str, Option<&str>, &[&str], u16)],
) -> Vec<u8> {
    let mut cp: Vec<Vec<u8>> = Vec::new();
    let this = test_cp_class(&mut cp, this_internal);
    let super_class = test_cp_class(&mut cp, super_internal);
    let mut body: Vec<u8> = Vec::new();
    body.extend_from_slice(&1u16.to_be_bytes()); // public
    body.extend_from_slice(&this.to_be_bytes());
    body.extend_from_slice(&super_class.to_be_bytes());
    body.extend_from_slice(&0u16.to_be_bytes()); // interfaces
    body.extend_from_slice(&(fields.len() as u16).to_be_bytes());
    for (name, descriptor, field_signature, flags) in fields {
        let name_index = test_cp_utf8(&mut cp, name);
        let desc_index = test_cp_utf8(&mut cp, descriptor);
        body.extend_from_slice(&flags.to_be_bytes());
        body.extend_from_slice(&name_index.to_be_bytes());
        body.extend_from_slice(&desc_index.to_be_bytes());
        if let Some(signature) = field_signature {
            let sig_index = test_cp_utf8(&mut cp, signature);
            let attr = test_attr(&mut cp, "Signature", &sig_index.to_be_bytes());
            body.extend_from_slice(&1u16.to_be_bytes());
            body.extend_from_slice(&attr);
        } else {
            body.extend_from_slice(&0u16.to_be_bytes());
        }
    }
    body.extend_from_slice(&(methods.len() as u16).to_be_bytes());
    for (name, descriptor, method_signature, params, flags) in methods {
        let name_index = test_cp_utf8(&mut cp, name);
        let desc_index = test_cp_utf8(&mut cp, descriptor);
        body.extend_from_slice(&flags.to_be_bytes());
        body.extend_from_slice(&name_index.to_be_bytes());
        body.extend_from_slice(&desc_index.to_be_bytes());
        let mut attrs = Vec::new();
        if !params.is_empty() {
            let mut payload = vec![params.len() as u8];
            for param in *params {
                let index = if param.is_empty() {
                    0
                } else {
                    test_cp_utf8(&mut cp, param)
                };
                payload.extend_from_slice(&index.to_be_bytes());
                payload.extend_from_slice(&0u16.to_be_bytes());
            }
            attrs.push(test_attr(&mut cp, "MethodParameters", &payload));
        }
        if let Some(signature) = method_signature {
            let sig_index = test_cp_utf8(&mut cp, signature);
            attrs.push(test_attr(&mut cp, "Signature", &sig_index.to_be_bytes()));
        }
        body.extend_from_slice(&(attrs.len() as u16).to_be_bytes());
        for attr in attrs {
            body.extend_from_slice(&attr);
        }
    }
    if let Some(signature) = signature {
        let sig_index = test_cp_utf8(&mut cp, signature);
        let attr = test_attr(&mut cp, "Signature", &sig_index.to_be_bytes());
        body.extend_from_slice(&1u16.to_be_bytes());
        body.extend_from_slice(&attr);
    } else {
        body.extend_from_slice(&0u16.to_be_bytes());
    }
    let mut out = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 65];
    out.extend_from_slice(&((cp.len() + 1) as u16).to_be_bytes());
    for entry in cp {
        out.extend_from_slice(&entry);
    }
    out.extend_from_slice(&body);
    out
}

fn build_test_zip(entries: &[(&str, &[u8])], prefix: &[u8]) -> Vec<u8> {
    let mut out = prefix.to_vec();
    let base = out.len() as u32;
    let mut central = Vec::new();
    for (name, data) in entries {
        let local_offset = out.len() as u32 - base;
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // stored
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // stored
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&local_offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let cd_offset = out.len() as u32 - base;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn test_jimage_attribute(kind: usize, value: u64) -> Vec<u8> {
    if value == 0 {
        return Vec::new();
    }
    let raw = value.to_be_bytes();
    let start = raw.iter().position(|byte| *byte != 0).unwrap_or(7);
    let bytes = &raw[start..];
    let mut out = vec![((kind as u8) << 3) | (bytes.len() as u8 - 1)];
    out.extend_from_slice(bytes);
    out
}

fn build_test_jimage(entries: &[(&str, &str, &[u8])]) -> Vec<u8> {
    let mut strings = vec![0u8];
    let mut offsets: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut intern = |text: &str| -> usize {
        if text.is_empty() {
            return 0;
        }
        if let Some(offset) = offsets.get(text) {
            return *offset;
        }
        let offset = strings.len();
        strings.extend_from_slice(text.as_bytes());
        strings.push(0);
        offsets.insert(text.to_owned(), offset);
        offset
    };
    let mut locations = vec![0u8];
    let mut location_offsets = Vec::with_capacity(entries.len());
    let mut data = Vec::new();
    for (module, entry, bytes) in entries {
        let (parent, file) = match entry.rsplit_once('/') {
            Some((parent, file)) => (parent, file),
            None => ("", *entry),
        };
        let base = file.strip_suffix(".class").unwrap_or(file);
        let module_offset = intern(module);
        let parent_offset = intern(parent);
        let base_offset = intern(base);
        let extension_offset = intern("class");
        let data_offset = data.len();
        data.extend_from_slice(bytes);
        location_offsets.push(locations.len() as u32);
        // ATTRIBUTE_MODULE=1, PARENT=2, BASE=3, EXTENSION=4, OFFSET=5, UNCOMPRESSED=7.
        locations.extend(test_jimage_attribute(1, module_offset as u64));
        locations.extend(test_jimage_attribute(2, parent_offset as u64));
        locations.extend(test_jimage_attribute(3, base_offset as u64));
        locations.extend(test_jimage_attribute(4, extension_offset as u64));
        locations.extend(test_jimage_attribute(5, data_offset as u64));
        locations.extend(test_jimage_attribute(7, bytes.len() as u64));
        locations.push(0);
    }
    let table_length = entries.len() as u32;
    let mut out = Vec::new();
    out.extend_from_slice(&0xCAFE_DADAu32.to_le_bytes());
    out.extend_from_slice(&0x0001_0000u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&table_length.to_le_bytes());
    out.extend_from_slice(&(locations.len() as u32).to_le_bytes());
    out.extend_from_slice(&(strings.len() as u32).to_le_bytes());
    for _ in 0..table_length {
        out.extend_from_slice(&0u32.to_le_bytes());
    }
    for offset in location_offsets {
        out.extend_from_slice(&offset.to_le_bytes());
    }
    out.extend_from_slice(&locations);
    out.extend_from_slice(&strings);
    out.extend_from_slice(&data);
    out
}

#[test]
fn closed_file_semantic_index_powers_cross_file_inference_and_members() {
    let root = project_dir("closed-semantics");
    let model_dir = root.join("model");
    let app_dir = root.join("app");
    std::fs::create_dir_all(&model_dir).unwrap();
    std::fs::create_dir_all(&app_dir).unwrap();
    let box_text = "package model;\n\npublic class Box<T> {\n    private T value;\n    public T get() { return value; }\n    public void set(T value) { this.value = value; }\n}\n";
    let string_box_text = "package model;\n\npublic class StringBox extends Box<String> {\n}\n";
    let factory_text = "package model;\n\npublic class Factory {\n    public static StringBox create() { return new StringBox(); }\n}\n";
    let user_text = "package model;\n\npublic class User {\n    private String name;\n    public String getName() { return name; }\n}\n";
    let user_factory_text = "package model;\n\npublic class UserFactory {\n    public static User create(String name) { return new User(); }\n}\n";
    let box_path = model_dir.join("Box.java");
    std::fs::write(&box_path, box_text).unwrap();
    std::fs::write(model_dir.join("StringBox.java"), string_box_text).unwrap();
    std::fs::write(model_dir.join("Factory.java"), factory_text).unwrap();
    std::fs::write(model_dir.join("User.java"), user_text).unwrap();
    std::fs::write(model_dir.join("UserFactory.java"), user_factory_text).unwrap();
    let box_uri = file_uri(&box_path);

    let text = "package app;\n\nimport model.Box;\nimport model.Factory;\nimport model.StringBox;\nimport model.User;\nimport model.UserFactory;\n\npublic class Use {\n    void run(User seed) {\n        Box<String> box = new Box<String>();\n        var copy = box.get();\n        StringBox stringBox = Factory.create();\n        String padded = stringBox.get();\n        stringBox.set(\"v\");\n        var user = UserFactory.create(\"ann\");\n        String name = user.getName();\n    }\n}\n";
    let use_path = app_dir.join("Use.java");
    std::fs::write(&use_path, text).unwrap();
    let uri = file_uri(&use_path);
    let mut client = Client::start();
    client.initialize(&root);
    assert_eq!(client.open(&uri, text), json!([]));

    let hover_at = |client: &mut Client, needle: &str, offset: usize| -> String {
        let start = occurrence_byte_via_scan(text, needle, 0) + offset;
        let hover = client.request(
            "textDocument/hover",
            json!({"textDocument": {"uri": uri}, "position": position_at_byte(text, start)}),
        );
        hover["contents"]["value"]
            .as_str()
            .unwrap_or_else(|| panic!("no hover for {needle}: {hover}"))
            .to_owned()
    };

    // The first request triggers the workspace semantic scan and refreshes
    // open documents, so `var` inference sees closed workspace types.
    let hover = hover_at(&mut client, "var copy", "var ".len());
    assert!(hover.contains("String copy"), "{hover}");
    let hover = hover_at(&mut client, "box.get()", "box.".len());
    assert!(hover.contains("String get()"), "{hover}");
    let hover = hover_at(&mut client, "var user", "var ".len());
    assert!(hover.contains("User user"), "{hover}");
    let hover = hover_at(&mut client, "user.getName()", "user.".len());
    assert!(hover.contains("String getName()"), "{hover}");
    let hover = hover_at(&mut client, "Factory.create()", "Factory.".len());
    assert!(hover.contains("StringBox create()"), "{hover}");

    let get_start = occurrence_byte_via_scan(text, "stringBox.get()", 0) + "stringBox.".len();
    let definition = client.request(
        "textDocument/definition",
        json!({
            "textDocument": {"uri": uri},
            "position": position_at_byte(text, get_start)
        }),
    );
    assert_eq!(definition[0]["uri"], box_uri, "{definition}");
    assert_eq!(
        definition[0]["range"]["start"]["line"],
        position_of(box_text, "get()", 0)["line"]
    );

    let completion_after = |client: &mut Client, needle: &str| -> Value {
        let after = occurrence_byte_via_scan(text, needle, 0) + needle.len();
        client.request(
            "textDocument/completion",
            json!({
                "textDocument": {"uri": uri},
                "position": position_at_byte(text, after)
            }),
        )
    };
    let completion = completion_after(&mut client, "stringBox.");
    let get_item = completion["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["label"] == "get")
        .unwrap_or_else(|| panic!("no inherited generic get completion: {completion}"));
    assert_eq!(get_item["detail"], "String get()");
    let set_item = completion["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["label"] == "set")
        .unwrap_or_else(|| panic!("no inherited set completion: {completion}"));
    assert_eq!(set_item["detail"], "void set(String value)");

    let completion = completion_after(&mut client, "user.");
    let name_item = completion["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["label"] == "getName")
        .unwrap_or_else(|| panic!("no closed User member completion: {completion}"));
    assert_eq!(name_item["detail"], "String getName()");

    let set_open = occurrence_byte_via_scan(text, "stringBox.set(", 0) + "stringBox.set(".len();
    let help = client.request(
        "textDocument/signatureHelp",
        json!({
            "textDocument": {"uri": uri},
            "position": position_at_byte(text, set_open)
        }),
    );
    let active = help["activeSignature"].as_u64().unwrap() as usize;
    assert_eq!(
        help["signatures"][active]["label"], "void set(String value)",
        "{help}"
    );

    let create_open =
        occurrence_byte_via_scan(text, "UserFactory.create(", 0) + "UserFactory.create(".len();
    let help = client.request(
        "textDocument/signatureHelp",
        json!({
            "textDocument": {"uri": uri},
            "position": position_at_byte(text, create_open)
        }),
    );
    let active = help["activeSignature"].as_u64().unwrap() as usize;
    assert_eq!(
        help["signatures"][active]["label"], "User create(String name)",
        "{help}"
    );

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn external_jar_and_fake_jdk_types_resolve_for_hover_completion_and_inference() {
    let root = project_dir("external-deps");
    let libs = root.join("libs");
    let fake_jdk = root.join("fake-jdk");
    std::fs::create_dir_all(&libs).unwrap();
    std::fs::create_dir_all(fake_jdk.join("jmods")).unwrap();

    let box_class = build_test_class(
        "ext/Box",
        Some("<T:Ljava/lang/Object;>Ljava/lang/Object;"),
        "java/lang/Object",
        &[("value", "Ljava/lang/Object;", Some("TT;"), 0x0001)],
        &[
            (
                "<init>",
                "(Ljava/lang/Object;)V",
                Some("(TT;)V"),
                &["value"],
                0x0001,
            ),
            ("get", "()Ljava/lang/Object;", Some("()TT;"), &[], 0x0001),
            (
                "set",
                "(Ljava/lang/Object;)V",
                Some("(TT;)V"),
                &["value"],
                0x0001,
            ),
        ],
    );
    let widgets_jar = build_test_zip(&[("ext/Box.class", box_class.as_slice())], &[]);
    std::fs::write(libs.join("widgets.jar"), widgets_jar).unwrap();
    let box_source = "package ext;\n\npublic class Box<T> {\n    private T value;\n    public T get() {\n        return value;\n    }\n}\n";
    let sources_jar = build_test_zip(&[("ext/Box.java", box_source.as_bytes())], &[]);
    std::fs::write(libs.join("widgets-sources.jar"), sources_jar).unwrap();

    let date_class = build_test_class(
        "java/time/FakeDate",
        None,
        "java/lang/Object",
        &[],
        &[
            ("<init>", "()V", None, &[], 0x0001),
            ("now", "()Ljava/time/FakeDate;", None, &[], 0x0009),
            ("of", "(I)Ljava/time/FakeDate;", None, &["year"], 0x0009),
            ("getYear", "()I", None, &[], 0x0001),
            (
                "plusYears",
                "(J)Ljava/time/FakeDate;",
                None,
                &["years"],
                0x0001,
            ),
        ],
    );
    let fake_jmod = build_test_zip(
        &[("classes/java/time/FakeDate.class", date_class.as_slice())],
        b"JM\x01\x00",
    );
    std::fs::write(fake_jdk.join("jmods").join("fake.jmod"), fake_jmod).unwrap();

    let text = "package app;\n\nimport ext.Box;\nimport java.time.FakeDate;\n\npublic class Use {\n    void run(Box<String> box) {\n        String value = box.get();\n        box.set(\"x\");\n        var copy = box.get();\n        FakeDate today = FakeDate.now();\n        int year = today.getYear();\n        FakeDate next = FakeDate.of(year);\n        var later = next.plusYears(1L);\n        String dateText = later.toString();\n    }\n}\n";
    let path = root.join("src/main/java/app/Use.java");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let jdk_env = fake_jdk.to_string_lossy().into_owned();
    let mut client = Client::start_with_env(&[("ARRO_JLS_JDK_HOME", &jdk_env)]);
    client.initialize(&root);
    assert_eq!(client.open(&uri, text), json!([]));

    let hover_at = |client: &mut Client, needle: &str, offset: usize| -> String {
        let start = occurrence_byte_via_scan(text, needle, 0) + offset;
        let hover = client.request(
            "textDocument/hover",
            json!({"textDocument": {"uri": uri}, "position": position_at_byte(text, start)}),
        );
        hover["contents"]["value"]
            .as_str()
            .unwrap_or_else(|| panic!("no hover for {needle}: {hover}"))
            .to_owned()
    };

    let hover = hover_at(&mut client, "box.get()", "box.".len());
    assert!(hover.contains("String get()"), "{hover}");
    assert!(hover.contains("Box"), "{hover}");
    let hover = hover_at(&mut client, "var copy", "var ".len());
    assert!(hover.contains("String copy"), "{hover}");
    let hover = hover_at(&mut client, "today.getYear()", "today.".len());
    assert!(hover.contains("int getYear()"), "{hover}");
    assert!(hover.contains("FakeDate"), "{hover}");
    assert!(hover.contains("java.time"), "{hover}");
    let hover = hover_at(&mut client, "var later", "var ".len());
    assert!(hover.contains("FakeDate later"), "{hover}");
    let hover = hover_at(&mut client, "FakeDate.now()", 0);
    assert!(hover.contains("FakeDate"), "{hover}");
    assert!(hover.contains("java.time"), "{hover}");
    let hover = hover_at(&mut client, "import ext.Box", "import ext.".len());
    assert!(hover.contains("Box"), "{hover}");
    assert!(hover.contains("ext"), "{hover}");
    let hover = hover_at(
        &mut client,
        "import java.time.FakeDate",
        "import java.time.".len(),
    );
    assert!(hover.contains("FakeDate"), "{hover}");
    assert!(hover.contains("java.time"), "{hover}");

    // Cursor is right after `box.` (before `get`).
    let completion = {
        let dot = occurrence_byte_via_scan(text, "box.get", 0) + "box.".len();
        client.request(
            "textDocument/completion",
            json!({
                "textDocument": {"uri": uri},
                "position": position_at_byte(text, dot)
            }),
        )
    };
    let get_item = completion["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["label"] == "get")
        .unwrap_or_else(|| panic!("no external get completion: {completion}"));
    assert_eq!(get_item["detail"], "String get()");
    let set_item = completion["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["label"] == "set")
        .unwrap_or_else(|| panic!("no external set completion: {completion}"));
    assert_eq!(set_item["detail"], "void set(String value)");

    let dot = occurrence_byte_via_scan(text, "today.getYear", 0) + "today.".len();
    let completion = client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": uri},
            "position": position_at_byte(text, dot)
        }),
    );
    let year_item = completion["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["label"] == "getYear")
        .unwrap_or_else(|| panic!("no FakeDate completion: {completion}"));
    assert_eq!(year_item["detail"], "int getYear()");
    let plus_item = completion["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["label"] == "plusYears")
        .unwrap_or_else(|| panic!("no FakeDate plusYears completion: {completion}"));
    assert_eq!(plus_item["detail"], "FakeDate plusYears(long years)");

    // External API navigation: definition and import links point at the jar/jmod.
    let box_get = occurrence_byte_via_scan(text, "box.get()", 0) + "box.".len();
    let definition = client.request(
        "textDocument/definition",
        json!({
            "textDocument": {"uri": uri},
            "position": position_at_byte(text, box_get)
        }),
    );
    let uri_value = definition[0]["uri"].as_str().unwrap_or("");
    let source_text = if uri_value.starts_with("jdt://") {
        client
            .request("java/classFileContents", json!({"uri": uri_value}))
            .as_str()
            .unwrap_or("")
            .to_owned()
    } else {
        assert!(
            uri_value.ends_with("/Box.java"),
            "expected a class-file contents definition, got {definition}"
        );
        let prefix = if cfg!(windows) { "file:///" } else { "file://" };
        let local_source = uri_value.strip_prefix(prefix).unwrap_or(uri_value);
        std::fs::read_to_string(local_source).unwrap()
    };
    assert!(source_text.contains("public T get()"), "{source_text}");
    let get_line = position_of(&source_text, "public T get()", 0)["line"]
        .as_u64()
        .unwrap();
    assert_eq!(
        definition[0]["range"]["start"]["line"].as_u64().unwrap(),
        get_line
    );
    let date_now = occurrence_byte_via_scan(text, "FakeDate.now", 0) + "FakeDate.".len();
    let definition = client.request(
        "textDocument/definition",
        json!({
            "textDocument": {"uri": uri},
            "position": position_at_byte(text, date_now)
        }),
    );
    let uri_value = definition[0]["uri"].as_str().unwrap_or("");
    assert!(
        uri_value.ends_with("/fake.jmod") || uri_value.starts_with("jdt://"),
        "expected a jmod or class-file outline definition, got {definition}"
    );
    if uri_value.starts_with("jdt://") {
        let contents = client.request("java/classFileContents", json!({"uri": uri_value}));
        assert!(
            contents.as_str().unwrap_or("").contains("FakeDate"),
            "outline: {contents}"
        );
    }

    let links = client.request(
        "textDocument/documentLink",
        json!({"textDocument": {"uri": uri}}),
    );
    let targets: Vec<&str> = links
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|link| link["target"].as_str())
        .collect();
    assert!(
        targets
            .iter()
            .any(|target| target.ends_with("/widgets.jar")),
        "missing external jar link: {links}"
    );
    assert!(
        targets.iter().any(|target| target.ends_with("/fake.jmod")),
        "missing external jmod link: {links}"
    );

    // Import completion includes external jar and jmod class names.
    let partial_jar_import = "package app;\nimport ext.";
    client.change(&uri, 2, partial_jar_import);
    let completion = client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": uri},
            "position": position_at_byte(partial_jar_import, partial_jar_import.len())
        }),
    );
    let item = completion["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["label"] == "ext.Box")
        .unwrap_or_else(|| panic!("missing external jar import completion: {completion}"));
    assert_eq!(item["detail"], "classpath");
    let partial_jdk_import = "package app;\nimport java.time.Fa";
    client.change(&uri, 3, partial_jdk_import);
    let completion = client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": uri},
            "position": position_at_byte(partial_jdk_import, partial_jdk_import.len())
        }),
    );
    let item = completion["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["label"] == "java.time.FakeDate")
        .unwrap_or_else(|| panic!("missing external jmod import completion: {completion}"));
    assert_eq!(item["detail"], "classpath");

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn rename_method_propagates_overrides_across_closed_files() {
    let root = project_dir("rename-overrides");
    let base_text = "package app;\n\npublic class Base {\n    public void greet(String name) {\n        System.out.println(name);\n    }\n}\n";
    let sub_text = "package app;\n\npublic class Sub extends Base {\n    @Override\n    public void greet(String name) {\n        super.greet(name);\n    }\n}\n";
    let chain_text = "package app;\n\npublic class Chain extends Sub {\n    @Override\n    public void greet(String name) {\n        super.greet(name);\n    }\n}\n";
    let use_text = "package app;\n\npublic class Use {\n    void run(Base b, Sub s, Chain c) {\n        b.greet(\"a\");\n        s.greet(\"b\");\n        c.greet(\"c\");\n    }\n}\n";
    let base_path = root.join("Base.java");
    let sub_path = root.join("Sub.java");
    let chain_path = root.join("Chain.java");
    let use_path = root.join("Use.java");
    std::fs::write(&base_path, base_text).unwrap();
    std::fs::write(&sub_path, sub_text).unwrap();
    std::fs::write(&chain_path, chain_text).unwrap();
    std::fs::write(&use_path, use_text).unwrap();
    let base_uri = file_uri(&base_path);
    let sub_uri = file_uri(&sub_path);
    let chain_uri = file_uri(&chain_path);
    let use_uri = file_uri(&use_path);
    let mut client = Client::start();
    client.initialize(&root);
    assert_eq!(client.open(&base_uri, base_text), json!([]));
    assert_eq!(client.open(&use_uri, use_text), json!([]));

    let position = position_of(base_text, "greet", 0);
    let rename = client.request(
        "textDocument/rename",
        json!({
            "textDocument": {"uri": base_uri},
            "position": position,
            "newName": "hello"
        }),
    );
    let changes = rename["changes"].as_object().unwrap();
    assert_eq!(changes.len(), 4, "{rename}");
    let count = |uri: &str| -> usize {
        changes
            .get(uri)
            .and_then(|edits| edits.as_array())
            .map(|edits| edits.len())
            .unwrap_or(0)
    };
    assert_eq!(count(&base_uri), 1, "{rename}");
    assert_eq!(count(&sub_uri), 2, "{rename}");
    assert_eq!(count(&chain_uri), 2, "{rename}");
    assert_eq!(count(&use_uri), 3, "{rename}");
    for edits in changes.values() {
        for edit in edits.as_array().unwrap() {
            assert_eq!(edit["newText"], "hello");
        }
    }

    // Renaming from the override declaration also updates the base method and
    // all calls through base/subtype receivers.
    assert_eq!(client.open(&sub_uri, sub_text), json!([]));
    let rename = client.request(
        "textDocument/rename",
        json!({
            "textDocument": {"uri": sub_uri},
            "position": position_of(sub_text, "greet", 0),
            "newName": "hello"
        }),
    );
    let changes = rename["changes"].as_object().unwrap();
    assert_eq!(changes.len(), 4, "{rename}");
    assert_eq!(count(&base_uri), 1, "{rename}");
    assert_eq!(count(&sub_uri), 2, "{rename}");
    assert_eq!(count(&chain_uri), 2, "{rename}");
    assert_eq!(count(&use_uri), 3, "{rename}");

    client.close_document(&sub_uri);
    client.close_document(&use_uri);
    client.close_document(&base_uri);
    client.shutdown();
}

#[test]
fn cross_file_type_references_and_rename() {
    let root = project_dir("cross-file-types");
    let model_dir = root.join("model");
    let app_dir = root.join("app");
    std::fs::create_dir_all(&model_dir).unwrap();
    std::fs::create_dir_all(&app_dir).unwrap();
    let person_text = "package model;\n\npublic class Person {\n    public String name;\n}\n";
    let use_text = "package app;\n\nimport model.Person;\n\npublic class Use {\n    Person person;\n    Person other(Person input) {\n        Person copy = input;\n        return copy;\n    }\n}\n";
    let registry_text = "package model;\n\npublic class Registry {\n    Person latest;\n}\n";
    let person_path = model_dir.join("Person.java");
    let use_path = app_dir.join("Use.java");
    let registry_path = model_dir.join("Registry.java");
    std::fs::write(&person_path, person_text).unwrap();
    std::fs::write(&use_path, use_text).unwrap();
    std::fs::write(&registry_path, registry_text).unwrap();
    let person_uri = file_uri(&person_path);
    let use_uri = file_uri(&use_path);
    let registry_uri = file_uri(&registry_path);
    let mut client = Client::start();
    client.initialize(&root);
    assert_eq!(client.open(&person_uri, person_text), json!([]));
    assert_eq!(client.open(&use_uri, use_text), json!([]));

    let position = position_of(person_text, "Person", 0);
    let references = client.request(
        "textDocument/references",
        json!({
            "textDocument": {"uri": person_uri},
            "position": position,
            "context": {"includeDeclaration": true}
        }),
    );
    let locations: Vec<(String, u64)> = references
        .as_array()
        .unwrap()
        .iter()
        .map(|location| {
            (
                location["uri"].as_str().unwrap().to_owned(),
                location["range"]["start"]["line"].as_u64().unwrap(),
            )
        })
        .collect();
    let count_for = |uri: &str, line: u64| {
        locations
            .iter()
            .filter(|(location_uri, location_line)| location_uri == uri && *location_line == line)
            .count()
    };
    assert_eq!(locations.len(), 7, "{references}");
    assert_eq!(count_for(&person_uri, 2), 1);
    assert_eq!(count_for(&use_uri, 2), 1);
    assert_eq!(count_for(&use_uri, 5), 1);
    assert_eq!(count_for(&use_uri, 6), 2);
    assert_eq!(count_for(&use_uri, 7), 1);
    assert_eq!(count_for(&registry_uri, 3), 1);

    let rename = client.request(
        "textDocument/rename",
        json!({
            "textDocument": {"uri": person_uri},
            "position": position,
            "newName": "User"
        }),
    );
    let mut changes = serde_json::Map::new();
    for operation in rename["documentChanges"].as_array().unwrap() {
        if let Some(document_uri) = operation
            .pointer("/textDocument/uri")
            .and_then(Value::as_str)
        {
            changes.insert(document_uri.to_owned(), operation["edits"].clone());
        }
    }
    assert_eq!(changes.len(), 3, "{rename}");
    assert_eq!(
        changes
            .get(person_uri.as_str())
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        changes
            .get(use_uri.as_str())
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        5
    );
    assert_eq!(
        changes
            .get(registry_uri.as_str())
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        1
    );
    for edits in changes.values() {
        for edit in edits.as_array().unwrap() {
            assert_eq!(edit["newText"], "User");
        }
    }
    assert!(
        rename["documentChanges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|operation| operation["kind"] == "rename"
                && operation["newUri"]
                    .as_str()
                    .unwrap()
                    .ends_with("/User.java")),
        "{rename}"
    );

    client.close_document(&use_uri);
    client.close_document(&person_uri);
    client.shutdown();
}

#[test]
fn cross_file_member_references_and_rename() {
    let root = project_dir("cross-file-members");
    let counter_text = "package app;\n\npublic class Counter {\n    public int count;\n    public static int total;\n    public void increment() { count++; total++; }\n    public int get() { return count; }\n    public static void reset() { total = 0; }\n}\n";
    let use_text = "package app;\n\nimport static app.Counter.reset;\n\npublic class Use {\n    void run(Counter c, Sub s, Other o) {\n        c.increment();\n        int n = c.get();\n        c.count = 2;\n        s.increment();\n        s.count = n;\n        o.increment();\n        reset();\n        Counter.reset();\n    }\n}\n";
    let sub_text = "package app;\n\npublic class Sub extends Counter {\n}\n";
    let other_text = "package app;\n\npublic class Other {\n    public void increment() { }\n    void run(Other o) {\n        increment();\n        o.increment();\n    }\n}\n";
    let counter_path = root.join("Counter.java");
    let use_path = root.join("Use.java");
    std::fs::write(&counter_path, counter_text).unwrap();
    std::fs::write(&use_path, use_text).unwrap();
    std::fs::write(root.join("Sub.java"), sub_text).unwrap();
    std::fs::write(root.join("Other.java"), other_text).unwrap();
    let counter_uri = file_uri(&counter_path);
    let use_uri = file_uri(&use_path);
    let mut client = Client::start();
    client.initialize(&root);
    assert_eq!(client.open(&counter_uri, counter_text), json!([]));
    assert_eq!(client.open(&use_uri, use_text), json!([]));

    let reference_lines = |response: &Value| -> Vec<(String, u64)> {
        let mut found: Vec<(String, u64)> = response
            .as_array()
            .unwrap()
            .iter()
            .map(|location| {
                (
                    location["uri"].as_str().unwrap().to_owned(),
                    location["range"]["start"]["line"].as_u64().unwrap(),
                )
            })
            .collect();
        found.sort();
        found
    };
    let references = |client: &mut Client, position: Value, include: bool| -> Value {
        client.request(
            "textDocument/references",
            json!({
                "textDocument": {"uri": counter_uri},
                "position": position,
                "context": {"includeDeclaration": include}
            }),
        )
    };

    // Instance method: declaration, a usage in another open file and a usage
    // through a subclass resolved from a non-open workspace file. The unrelated
    // `Other.increment` usages and the subclass itself stay untouched.
    let position = position_of(counter_text, "increment", 0);
    let refs = references(&mut client, position.clone(), true);
    assert_eq!(
        reference_lines(&refs),
        vec![
            (counter_uri.clone(), 5),
            (use_uri.clone(), 6),
            (use_uri.clone(), 9),
        ]
    );
    let refs = references(&mut client, position.clone(), false);
    assert_eq!(
        reference_lines(&refs),
        vec![(use_uri.clone(), 6), (use_uri.clone(), 9)]
    );

    let rename = client.request(
        "textDocument/rename",
        json!({
            "textDocument": {"uri": counter_uri},
            "position": position,
            "newName": "bump"
        }),
    );
    let changes = rename["changes"].as_object().unwrap();
    assert_eq!(changes.len(), 2, "{rename}");
    let counter_edits = changes
        .get(counter_uri.as_str())
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(counter_edits.len(), 1, "{rename}");
    assert_eq!(counter_edits[0]["newText"], "bump");
    assert_eq!(counter_edits[0]["range"]["start"]["line"], 5);
    let use_edits = changes.get(use_uri.as_str()).unwrap().as_array().unwrap();
    assert_eq!(use_edits.len(), 2, "{rename}");
    for edit in use_edits {
        assert_eq!(edit["newText"], "bump");
    }
    let use_lines: Vec<u64> = use_edits
        .iter()
        .map(|edit| edit["range"]["start"]["line"].as_u64().unwrap())
        .collect();
    assert_eq!(use_lines, vec![6, 9]);

    // Public field: declaration + accesses inside the declaring type and from
    // both open files through direct and subtype receivers.
    let count_position = position_of(counter_text, "count", 0);
    let refs = references(&mut client, count_position.clone(), true);
    assert_eq!(
        reference_lines(&refs),
        vec![
            (counter_uri.clone(), 3),
            (counter_uri.clone(), 5),
            (counter_uri.clone(), 6),
            (use_uri.clone(), 8),
            (use_uri.clone(), 10),
        ]
    );
    let rename = client.request(
        "textDocument/rename",
        json!({
            "textDocument": {"uri": counter_uri},
            "position": count_position,
            "newName": "hits"
        }),
    );
    let changes = rename["changes"].as_object().unwrap();
    assert_eq!(changes.len(), 2, "{rename}");
    assert_eq!(
        changes
            .get(use_uri.as_str())
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // Static method: static import, unqualified call and qualified call.
    let reset_position = position_of(counter_text, "reset", 0);
    let refs = references(&mut client, reset_position.clone(), true);
    assert_eq!(
        reference_lines(&refs),
        vec![
            (counter_uri.clone(), 7),
            (use_uri.clone(), 2),
            (use_uri.clone(), 12),
            (use_uri.clone(), 13),
        ]
    );
    let rename = client.request(
        "textDocument/rename",
        json!({
            "textDocument": {"uri": counter_uri},
            "position": reset_position,
            "newName": "clear"
        }),
    );
    let changes = rename["changes"].as_object().unwrap();
    let use_lines: Vec<u64> = changes
        .get(use_uri.as_str())
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|edit| edit["range"]["start"]["line"].as_u64().unwrap())
        .collect();
    assert_eq!(use_lines, vec![2, 12, 13]);

    client.close_document(&use_uri);
    client.close_document(&counter_uri);
    client.shutdown();
}

#[test]
fn signature_help_selects_overload_by_argument_types() {
    let root = project_dir("overloads");
    let text = "package demo;\n\npublic class Overloads {\n    void pick(int value) {}\n    void pick(long value) {}\n    void pick(String text) {}\n    void pick(Object value) {}\n\n    void run() {\n        pick(1);\n        pick(1L);\n        pick(\"hi\");\n        pick(new Object());\n        Object obj = new Object();\n        pick(obj);\n        StringBuilder sb = new StringBuilder();\n        sb.append(1);\n        sb.append(\"x\");\n        sb.append(obj);\n        System.out.println(1);\n        System.out.println(\"x\");\n        System.out.println(obj);\n        Math.max(1, 2);\n        long total = 0L;\n        Math.max(total, total);\n    }\n}\n";
    let path = root.join("Overloads.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    assert_eq!(client.open(&uri, text), json!([]));

    let active_signature = |client: &mut Client, call: &str| -> String {
        let start = occurrence_byte_via_scan(text, call, 0);
        let open = start + call.find('(').unwrap() + 1;
        let help = client.request(
            "textDocument/signatureHelp",
            json!({
                "textDocument": {"uri": uri},
                "position": position_at_byte(text, open)
            }),
        );
        let active = help["activeSignature"].as_u64().unwrap() as usize;
        help["signatures"][active]["label"]
            .as_str()
            .unwrap_or_else(|| panic!("no active signature for {call}: {help}"))
            .to_owned()
    };

    assert_eq!(
        active_signature(&mut client, "pick(1)"),
        "void pick(int value)"
    );
    assert_eq!(
        active_signature(&mut client, "pick(1L)"),
        "void pick(long value)"
    );
    assert_eq!(
        active_signature(&mut client, "pick(\"hi\")"),
        "void pick(String text)"
    );
    assert_eq!(
        active_signature(&mut client, "pick(new Object())"),
        "void pick(Object value)"
    );
    assert_eq!(
        active_signature(&mut client, "pick(obj)"),
        "void pick(Object value)"
    );
    assert_eq!(
        active_signature(&mut client, "sb.append(1)"),
        "StringBuilder append(int value)"
    );
    assert_eq!(
        active_signature(&mut client, "sb.append(\"x\")"),
        "StringBuilder append(String str)"
    );
    assert_eq!(
        active_signature(&mut client, "sb.append(obj)"),
        "StringBuilder append(Object obj)"
    );
    assert_eq!(
        active_signature(&mut client, "System.out.println(1)"),
        "void println(int x)"
    );
    assert_eq!(
        active_signature(&mut client, "System.out.println(\"x\")"),
        "void println(String x)"
    );
    assert_eq!(
        active_signature(&mut client, "System.out.println(obj)"),
        "void println(Object x)"
    );
    assert_eq!(
        active_signature(&mut client, "Math.max(1, 2)"),
        "int max(int a, int b)"
    );
    assert_eq!(
        active_signature(&mut client, "Math.max(total, total)"),
        "long max(long a, long b)"
    );

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn workspace_import_completion_and_add_import_quickfix() {
    let root = project_dir("workspace-imports");
    let person_path = root.join("model").join("Person.java");
    let other_path = root.join("other").join("Person.java");
    std::fs::create_dir_all(person_path.parent().unwrap()).unwrap();
    std::fs::create_dir_all(other_path.parent().unwrap()).unwrap();
    let person_text = "package model;\n\npublic class Person {\n    public static final String KIND = \"person\";\n    public static int count() { return 1; }\n    public String name;\n}\n";
    let other_text = "package other;\n\npublic class Person {\n    public String nickname;\n}\n";
    std::fs::write(&person_path, person_text).unwrap();
    std::fs::write(&other_path, other_text).unwrap();
    let person_uri = file_uri(&person_path);

    let use_path = root.join("app").join("Use.java");
    std::fs::create_dir_all(use_path.parent().unwrap()).unwrap();
    let use_uri = file_uri(&use_path);
    let mut client = Client::start();
    client.initialize(&root);

    // Import completion lists workspace types alongside JDK types.
    let partial_import = "package app;\n\nimport model.Pe";
    std::fs::write(&use_path, partial_import).unwrap();
    let _ = client.open(&use_uri, partial_import);
    let completion = client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": use_uri},
            "position": position_at_byte(partial_import, partial_import.len())
        }),
    );
    let workspace_item = completion["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["label"] == "model.Person")
        .unwrap_or_else(|| panic!("missing workspace import completion: {completion}"));
    assert_eq!(workspace_item["detail"], "workspace");
    assert_eq!(workspace_item["kind"], 7);
    assert!(
        !labels(&completion).contains(&"other.Person".to_owned()),
        "{completion}"
    );

    // Static import completion lists members of workspace types.
    let partial_static = "package app;\n\nimport static model.Person.c";
    client.change(&use_uri, 2, partial_static);
    let completion = client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": use_uri},
            "position": position_at_byte(partial_static, partial_static.len())
        }),
    );
    let static_item = completion["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["label"] == "model.Person.count")
        .unwrap_or_else(|| panic!("missing workspace static import completion: {completion}"));
    assert_eq!(static_item["kind"], 2);
    assert!(
        static_item["detail"]
            .as_str()
            .unwrap()
            .contains("int count()"),
        "{static_item}"
    );

    // Add-import quick fix offers all workspace types with the simple name.
    let missing = "package app;\n\npublic class Use {\n    Person person;\n}\n";
    client.change(&use_uri, 3, missing);
    let person_pos = occurrence_byte_via_scan(missing, "Person person", 0) + 1;
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": use_uri},
            "range": {
                "start": position_at_byte(missing, person_pos),
                "end": position_at_byte(missing, person_pos)
            },
            "context": {"diagnostics": [], "only": ["quickfix"]}
        }),
    );
    for package in ["model", "other"] {
        let title = format!("Add import '{package}.Person'");
        let action = actions
            .as_array()
            .unwrap()
            .iter()
            .find(|action| action["title"] == title)
            .unwrap_or_else(|| panic!("missing quickfix {title}: {actions}"));
        let edit = &action["edit"]["changes"][&use_uri][0];
        assert!(
            edit["newText"]
                .as_str()
                .unwrap()
                .contains(&format!("import {package}.Person;")),
            "{edit}"
        );
        assert_eq!(edit["range"]["start"]["line"], 0);
        assert_eq!(edit["range"]["start"]["character"], 12);
    }

    // Workspace static import resolves hover/definition to the workspace type.
    let with_static = "package app;\n\nimport static model.Person.count;\n\npublic class Use {\n    int n = count();\n}\n";
    let diagnostics = client.change(&use_uri, 4, with_static);
    assert_eq!(diagnostics, json!([]));
    let count_start = occurrence_byte_via_scan(with_static, "count()", 0);
    let position = position_at_byte(with_static, count_start + 1);
    let hover = client.request(
        "textDocument/hover",
        json!({"textDocument": {"uri": use_uri}, "position": position}),
    );
    let hover_value = hover["contents"]["value"].as_str().unwrap();
    assert!(hover_value.contains("int count()"), "{hover_value}");
    assert!(hover_value.contains("Person"), "{hover_value}");
    assert!(hover_value.contains("model"), "{hover_value}");
    let definition = client.request(
        "textDocument/definition",
        json!({"textDocument": {"uri": use_uri}, "position": position}),
    );
    assert_eq!(definition[0]["uri"], person_uri);
    assert_eq!(
        definition[0]["range"]["start"]["line"],
        position_of(person_text, "count", 0)["line"]
    );

    // Import statements themselves navigate to workspace types/members.
    let with_imports = "package app;\n\nimport model.Person;\nimport static model.Person.count;\n\npublic class Use {\n    Person person;\n    int n = count();\n}\n";
    let diagnostics = client.change(&use_uri, 5, with_imports);
    assert_eq!(diagnostics, json!([]));
    let import_person =
        occurrence_byte_via_scan(with_imports, "import model.Person", 0) + "import model.".len();
    let links = client.request(
        "textDocument/documentLink",
        json!({"textDocument": {"uri": use_uri}}),
    );
    let link_targets: Vec<(u64, &str)> = links
        .as_array()
        .unwrap()
        .iter()
        .map(|link| {
            (
                link["range"]["start"]["line"].as_u64().unwrap(),
                link["target"].as_str().unwrap(),
            )
        })
        .collect();
    assert!(link_targets.contains(&(2, person_uri.as_str())), "{links}");
    assert!(link_targets.contains(&(3, person_uri.as_str())), "{links}");

    let hover = client.request(
        "textDocument/hover",
        json!({
            "textDocument": {"uri": use_uri},
            "position": position_at_byte(with_imports, import_person + 1)
        }),
    );
    let hover_value = hover["contents"]["value"].as_str().unwrap();
    assert!(hover_value.contains("Person"), "{hover_value}");
    assert!(hover_value.contains("model"), "{hover_value}");
    let definition = client.request(
        "textDocument/definition",
        json!({
            "textDocument": {"uri": use_uri},
            "position": position_at_byte(with_imports, import_person + 1)
        }),
    );
    assert_eq!(definition[0]["uri"], person_uri);
    assert_eq!(
        definition[0]["range"]["start"]["line"],
        position_of(person_text, "Person", 0)["line"]
    );
    let import_count =
        occurrence_byte_via_scan(with_imports, "import static model.Person.count", 0)
            + "import static model.Person.".len();
    let hover = client.request(
        "textDocument/hover",
        json!({
            "textDocument": {"uri": use_uri},
            "position": position_at_byte(with_imports, import_count + 1)
        }),
    );
    let hover_value = hover["contents"]["value"].as_str().unwrap();
    assert!(hover_value.contains("int count()"), "{hover_value}");
    assert!(hover_value.contains("Person"), "{hover_value}");
    let definition = client.request(
        "textDocument/definition",
        json!({
            "textDocument": {"uri": use_uri},
            "position": position_at_byte(with_imports, import_count + 1)
        }),
    );
    assert_eq!(definition[0]["uri"], person_uri);

    client.close_document(&use_uri);
    client.shutdown();
}

#[test]
fn source_actions_generate_getters_setters_and_constructor() {
    let root = project_dir("generate");
    let text = "package demo;\n\npublic class Person {\n    private String name;\n    private int age;\n    private final boolean active = true;\n\n    public String getName() { return name; }\n}\n";
    let path = root.join("Person.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    assert_eq!(client.open(&uri, text), json!([]));
    let cursor = position_of(text, "class Person", 0);
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": cursor, "end": cursor},
            "context": {"diagnostics": [], "only": ["source.generate"]}
        }),
    );
    let getters = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["title"] == "Generate getters and setters for 'Person'")
        .unwrap_or_else(|| panic!("no generate accessors action: {actions}"));
    assert_eq!(getters["kind"], "source.generate");
    let edit = &getters["edit"]["changes"][&uri][0];
    let new_text = edit["newText"].as_str().unwrap();
    assert!(
        new_text.contains("public void setName(String name) {"),
        "{new_text}"
    );
    assert!(new_text.contains("public int getAge() {"), "{new_text}");
    assert!(
        new_text.contains("public void setAge(int age) {"),
        "{new_text}"
    );
    assert!(
        new_text.contains("public boolean isActive() {"),
        "{new_text}"
    );
    assert!(!new_text.contains("public String getName()"), "{new_text}");
    assert!(!new_text.contains("setActive"), "{new_text}");
    assert_eq!(edit["range"]["start"]["line"], 8);
    assert_eq!(edit["range"]["start"]["character"], 0);

    let constructor = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["title"] == "Generate constructor using fields for 'Person'")
        .unwrap_or_else(|| panic!("no generate constructor action: {actions}"));
    assert_eq!(constructor["kind"], "source.generate");
    let new_text = constructor["edit"]["changes"][&uri][0]["newText"]
        .as_str()
        .unwrap();
    assert!(
        new_text.contains("public Person(String name, int age, boolean active) {"),
        "{new_text}"
    );
    assert!(new_text.contains("this.name = name;"), "{new_text}");
    assert!(new_text.contains("this.age = age;"), "{new_text}");
    assert!(new_text.contains("this.active = active;"), "{new_text}");

    let object_methods = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["title"] == "Generate toString, equals and hashCode for 'Person'")
        .unwrap_or_else(|| panic!("no generate object methods action: {actions}"));
    assert_eq!(object_methods["kind"], "source.generate");
    let new_text = object_methods["edit"]["changes"][&uri][0]["newText"]
        .as_str()
        .unwrap();
    assert!(new_text.contains("public String toString()"), "{new_text}");
    assert!(
        new_text.contains("public boolean equals(Object obj)"),
        "{new_text}"
    );
    assert!(new_text.contains("public int hashCode()"), "{new_text}");
    assert!(
        new_text.contains("java.util.Objects.equals(name, other.name)"),
        "{new_text}"
    );

    // A constructor with the same field signature is not generated twice.
    let with_constructor = text.replace(
        "    public String getName() { return name; }\n",
        "    public Person(String name, int age, boolean active) { this.name = name; }\n",
    );
    let diagnostics = client.change(&uri, 2, &with_constructor);
    assert_eq!(diagnostics, json!([]));
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": cursor, "end": cursor},
            "context": {"diagnostics": [], "only": ["source.generate"]}
        }),
    );
    assert!(
        !actions
            .as_array()
            .unwrap()
            .iter()
            .any(|action| action["title"] == "Generate constructor using fields for 'Person'"),
        "{actions}"
    );

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn diagnostics_for_incompatible_types_in_initializers_and_assignments() {
    let root = project_dir("incompatible-types");
    let text = "package demo;\n\nimport java.util.ArrayList;\nimport java.util.List;\n\nclass Animal {}\nclass Dog extends Animal {}\nclass Rock {}\n\npublic class Types {\n    int field = \"bad\";\n\n    void run() {\n        int number = \"text\";\n        String text = 42;\n        boolean flag = 1;\n        String[] names = 1;\n        Dog dog = new Animal();\n        Animal animal = new Dog();\n        List<String> list = new ArrayList<String>();\n        CharSequence chars = \"ok\";\n        Object anything = 1;\n        Integer boxed = 1;\n        char letter = 65;\n        long wide = 1;\n        double real = 1.5f;\n        int good = 1;\n        good = \"oops\";\n        good = 2;\n        good += 1.5;\n        String s = good > 0 ? \"yes\" : \"no\";\n        Rock rock = new Dog();\n        Object obj = new Rock();\n        String fromCall = someExternal();\n        External unknown = 1;\n    }\n\n    String someExternal() { return \"x\"; }\n}\n";
    let path = root.join("Types.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&uri, text);
    let items = diagnostics.as_array().unwrap();
    let messages: Vec<&str> = items
        .iter()
        .filter_map(|item| item["message"].as_str())
        .collect();
    assert_eq!(
        messages,
        vec![
            "incompatible types: String cannot be converted to int",
            "incompatible types: String cannot be converted to int",
            "incompatible types: int cannot be converted to String",
            "incompatible types: int cannot be converted to boolean",
            "incompatible types: int cannot be converted to String[]",
            "incompatible types: Animal cannot be converted to Dog",
            "incompatible types: String cannot be converted to int",
            "incompatible types: Dog cannot be converted to Rock",
            "cannot find symbol: class External",
            "incompatible types: int cannot be converted to External",
        ],
        "{diagnostics}"
    );
    let field_bad_line = position_of(text, "\"bad\"", 0)["line"].as_u64().unwrap();
    assert_eq!(items[0]["range"]["start"]["line"], field_bad_line);
    assert!(
        items.iter().all(|item| item["severity"] == 1),
        "{diagnostics}"
    );

    // Fixing the mismatches clears the diagnostics.
    let fixed = text
        .replace("int field = \"bad\";", "int field = 1;")
        .replace("int number = \"text\";", "int number = 2;")
        .replace("String text = 42;", "String text = \"42\";")
        .replace("boolean flag = 1;", "boolean flag = true;")
        .replace("String[] names = 1;", "String[] names = new String[1];")
        .replace("Dog dog = new Animal();", "Dog dog = new Dog();")
        .replace("good = \"oops\";", "good = 3;")
        .replace("Rock rock = new Dog();", "Rock rock = new Rock();")
        .replace("External unknown = 1;", "");
    let diagnostics = client.change(&uri, 2, &fixed);
    assert_eq!(diagnostics, json!([]));

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn diagnostics_for_returns_flow_and_call_arguments() {
    let root = project_dir("type-checker");
    let text = "package demo;\n\nclass Calculator {\n    int add(int a, int b) { return a + b; }\n    String label(int value) { return value; }\n    int missingValue() { return; }\n    void voidWithValue() { return 1; }\n\n    int branchMissing(int x) {\n        if (x > 0) {\n            return 1;\n        }\n    }\n\n    int bothBranches(int x) {\n        if (x > 0) {\n            return 1;\n        } else {\n            return 2;\n        }\n    }\n\n    int infiniteLoop() {\n        while (true) {\n        }\n    }\n\n    int switchOk(int x) {\n        switch (x) {\n            case 1: return 1;\n            default: return 2;\n        }\n    }\n\n    int lambdaReturn() {\n        Runnable r = () -> { return; };\n        return 1;\n    }\n\n    void calls() {\n        int sum = add(1, 2);\n        add(1);\n        int three = add(1, \"x\");\n        int four = add(1, 2, 3);\n        String text = label(\"text\");\n        String ok = label(1);\n        label(1, 2);\n        add(\"x\", 2);\n    }\n\n    static class Thing {\n        Thing(int value) {}\n    }\n\n    static class Empty {\n    }\n\n    void constructors() {\n        Thing ok = new Thing(1);\n        new Thing();\n        new Thing(\"x\");\n        new Thing(1, 2);\n        Empty empty = new Empty();\n        new Empty(1);\n    }\n}\n";
    let path = root.join("Calculator.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&uri, text);
    let items = diagnostics.as_array().unwrap();
    let messages: Vec<&str> = items
        .iter()
        .filter_map(|item| item["message"].as_str())
        .collect();
    for expected in [
        "incompatible types: int cannot be converted to String",
        "missing return value",
        "incompatible types: unexpected return value",
        "missing return statement",
        "no suitable method found for add",
        "no suitable method found for add",
        "no suitable method found for add",
        "no suitable method found for label",
        "no suitable method found for label",
        "no suitable method found for add",
        "no suitable constructor found for Thing",
        "no suitable constructor found for Thing",
        "no suitable constructor found for Thing",
        "no suitable constructor found for Empty",
    ] {
        assert!(
            messages.contains(&expected),
            "missing diagnostic {expected}: {messages:?}"
        );
    }
    assert_eq!(messages.len(), 14, "{diagnostics}");
    assert!(items.iter().all(|item| item["severity"] == 1));

    // Quick fixes for return diagnostics.
    let missing_return = occurrence_byte_via_scan(text, "missingValue() { return;", 0)
        + "missingValue() { ".len()
        + 1;
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {
                "start": position_at_byte(text, missing_return),
                "end": position_at_byte(text, missing_return)
            },
            "context": {"diagnostics": [], "only": ["quickfix"]}
        }),
    );
    let add_value = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["title"] == "Add return value '0'")
        .unwrap_or_else(|| panic!("no add return value quickfix: {actions}"));
    assert_eq!(add_value["edit"]["changes"][&uri][0]["newText"], " 0");

    let void_value = occurrence_byte_via_scan(text, "voidWithValue() { return 1;", 0)
        + "voidWithValue() { ".len()
        + 1;
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {
                "start": position_at_byte(text, void_value),
                "end": position_at_byte(text, void_value)
            },
            "context": {"diagnostics": [], "only": ["quickfix"]}
        }),
    );
    let remove_value = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["title"] == "Remove return value")
        .unwrap_or_else(|| panic!("no remove return value quickfix: {actions}"));
    assert_eq!(
        remove_value["edit"]["changes"][&uri][0]["newText"],
        "return;"
    );

    // Fixing return and call errors clears all diagnostics.
    let fixed = text
        .replace(
            "String label(int value) { return value; }",
            "String label(int value) { return String.valueOf(value); }",
        )
        .replace("int missingValue() { return; }", "int missingValue() { return 0; }")
        .replace(
            "void voidWithValue() { return 1; }",
            "void voidWithValue() { return; }",
        )
        .replace(
            "    int branchMissing(int x) {\n        if (x > 0) {\n            return 1;\n        }\n    }",
            "    int branchMissing(int x) {\n        if (x > 0) {\n            return 1;\n        } else {\n            return 0;\n        }\n    }",
        )
        .replace("add(1);", "add(1, 2);")
        .replace("int three = add(1, \"x\");", "int three = add(1, 3);")
        .replace("int four = add(1, 2, 3);", "int four = add(2, 2);")
        .replace("String text = label(\"text\");", "String text = label(5);")
        .replace("label(1, 2);", "label(2);")
        .replace("add(\"x\", 2);", "add(2, 2);")
        .replace("new Thing();", "new Thing(0);")
        .replace("new Thing(\"x\");", "new Thing(0);")
        .replace("new Thing(1, 2);", "new Thing(1);")
        .replace("new Empty(1);", "new Empty();");
    let diagnostics = client.change(&uri, 2, &fixed);
    assert_eq!(diagnostics, json!([]));

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn diagnostics_for_unreachable_statements() {
    let root = project_dir("unreachable");
    let text = "package demo;\n\nclass Dead {\n    int afterReturn() {\n        return 1;\n        int x = 2;\n    }\n\n    void afterThrow() {\n        throw new IllegalStateException();\n        System.out.println(\"x\");\n    }\n\n    int reachableInBranch(int x) {\n        if (x > 0) {\n            return 1;\n        }\n        return 2;\n    }\n\n    void afterIf(int x) {\n        if (x > 0) {\n            return;\n        }\n        System.out.println(\"ok\");\n    }\n}\n";
    let path = root.join("Dead.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&uri, text);
    let items = diagnostics.as_array().unwrap();
    let messages: Vec<&str> = items
        .iter()
        .filter_map(|item| item["message"].as_str())
        .collect();
    assert_eq!(
        messages,
        vec!["unreachable statement", "unreachable statement"],
        "{diagnostics}"
    );
    assert_eq!(
        items[0]["range"]["start"]["line"],
        position_of(text, "int x = 2", 0)["line"]
    );
    assert_eq!(
        items[1]["range"]["start"]["line"],
        position_of(text, "System.out.println(\"x\")", 0)["line"]
    );

    let fixed = text
        .replace(
            "        return 1;\n        int x = 2;",
            "        int x = 2;\n        return 1;",
        )
        .replace(
            "        throw new IllegalStateException();\n        System.out.println(\"x\");",
            "        System.out.println(\"x\");\n        throw new IllegalStateException();",
        );
    let diagnostics = client.change(&uri, 2, &fixed);
    assert_eq!(diagnostics, json!([]));

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn diagnostics_for_unresolved_members_on_closed_local_types() {
    let root = project_dir("unresolved-members");
    let text = "package demo;\n\nimport java.util.List;\n\nclass Service {\n    int count;\n    void start() {}\n}\n\nclass Child extends Service {\n    String name;\n}\n\nclass External extends java.lang.Exception {\n    void known() {}\n}\n\npublic class Checks {\n    void run(Service service, Child child, List<String> list, External external) {\n        service.start();\n        int c = service.count;\n        service.toString();\n        child.start();\n        String n = child.name;\n        new Service().start();\n        list.size();\n        external.known();\n        service.missing();\n        int x = service.missingField;\n        child.missingChild();\n        list.missingOnOpenType();\n        external.missingOnExternalHierarchy();\n    }\n}\n";
    let path = root.join("Checks.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&uri, text);
    let items = diagnostics.as_array().unwrap();
    let messages: Vec<&str> = items
        .iter()
        .filter_map(|item| item["message"].as_str())
        .collect();
    assert_eq!(
        messages,
        vec![
            "cannot find symbol: method missing",
            "cannot find symbol: variable missingField",
            "cannot find symbol: method missingChild",
            "cannot find symbol: method missingOnOpenType",
            "cannot find symbol: method missingOnExternalHierarchy",
        ],
        "{diagnostics}"
    );
    let codes: Vec<&str> = items
        .iter()
        .filter_map(|item| item["code"].as_str())
        .collect();
    assert_eq!(
        codes,
        vec![
            "unresolved-method",
            "unresolved-field",
            "unresolved-method",
            "unresolved-method",
            "unresolved-method",
        ],
        "{diagnostics}"
    );
    for item in items {
        assert_eq!(item["severity"], 1);
    }
    let missing_line = position_of(text, "service.missing()", 0)["line"]
        .as_u64()
        .unwrap();
    assert_eq!(items[0]["range"]["start"]["line"], missing_line);

    let field_pos = position_at_byte(
        text,
        occurrence_byte_via_scan(text, "service.missingField", 0) + "service.".len() + 1,
    );
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": field_pos, "end": field_pos},
            "context": {"diagnostics": [], "only": ["quickfix"]}
        }),
    );
    let action = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["title"] == "Create field 'missingField' of type 'int' in 'Service'")
        .unwrap_or_else(|| panic!("no create field action: {actions}"));
    assert!(
        action["edit"]["changes"][&uri][0]["newText"]
            .as_str()
            .unwrap()
            .contains("private int missingField;"),
        "{action}"
    );
    let method_pos = position_at_byte(
        text,
        occurrence_byte_via_scan(text, "service.missing()", 0) + "service.".len() + 1,
    );
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": method_pos, "end": method_pos},
            "context": {"diagnostics": [], "only": ["quickfix"]}
        }),
    );
    let action = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["title"] == "Create method 'missing()' in 'Service'")
        .unwrap_or_else(|| panic!("no create service method action: {actions}"));
    assert!(
        action["edit"]["changes"][&uri][0]["newText"]
            .as_str()
            .unwrap()
            .contains("private void missing() {"),
        "{action}"
    );

    // Unknown members on known receiver types keep the same canonical wording.
    let open_world = "package demo;\n\nimport java.util.List;\n\nclass Wrapper extends java.lang.Exception {\n}\n\npublic class Open {\n    void run(List<String> list, Wrapper wrapper) {\n        list.anyUnknownJdkMethod();\n        wrapper.anyUnknownExternalMethod();\n    }\n}\n";
    let diagnostics = client.change(&uri, 2, open_world);
    let messages: Vec<&str> = diagnostics
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["message"].as_str())
        .collect();
    assert_eq!(
        messages,
        vec![
            "cannot find symbol: method anyUnknownJdkMethod",
            "cannot find symbol: method anyUnknownExternalMethod",
        ],
        "{diagnostics}"
    );

    // Fixing the receiver type via an edit clears the diagnostic.
    let fixed = text.replace("service.missing();", "service.start();");
    let diagnostics = client.change(&uri, 3, &fixed);
    assert!(
        !diagnostics
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["message"] == "cannot find symbol: method missing"),
        "{diagnostics}"
    );

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn semantic_tokens_classify_workspace_types_type_params_and_calls() {
    let root = project_dir("semantic-tokens");
    let model_dir = root.join("model");
    let app_dir = root.join("app");
    std::fs::create_dir_all(&model_dir).unwrap();
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::write(
        model_dir.join("Person.java"),
        "package model;\npublic class Person {\n    public String name;\n    public void greet() {}\n}\n",
    )
    .unwrap();
    std::fs::write(
        model_dir.join("Status.java"),
        "package model;\npublic enum Status {\n    ACTIVE, INACTIVE\n}\n",
    )
    .unwrap();
    let text = "package app;\n\nimport model.Person;\nimport model.Status;\n\nclass Box<T> {\n    T value;\n}\n\nenum Color {\n    RED,\n    GREEN\n}\n\npublic class Use {\n    void run(Person person, Status status) {\n        person.greet();\n        String label = person.name;\n        Status active = Status.ACTIVE;\n        Color color = Color.RED;\n        Box<String> box = new Box<String>();\n        String item = box.value;\n        boxOf(person);\n    }\n\n    <U> U boxOf(U value) {\n        return value;\n    }\n}\n";
    let path = app_dir.join("Use.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    assert_eq!(client.open(&uri, text), json!([]));
    let tokens = client.request(
        "textDocument/semanticTokens/full",
        json!({"textDocument": {"uri": uri}}),
    );
    let data: Vec<u64> = tokens["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_u64().unwrap())
        .collect();
    let mut decoded: Vec<(u64, u64, u64, u64)> = Vec::new();
    let mut line = 0u64;
    let mut start = 0u64;
    for chunk in data.chunks(5) {
        line += chunk[0];
        start = if chunk[0] == 0 {
            start + chunk[1]
        } else {
            chunk[1]
        };
        decoded.push((line, start, chunk[2], chunk[3]));
    }
    let type_at = |needle: &str, offset: usize| -> u64 {
        let byte = occurrence_byte_via_scan(text, needle, 0) + offset;
        let pos = position_at_byte(text, byte);
        let line = pos["line"].as_u64().unwrap();
        let character = pos["character"].as_u64().unwrap();
        decoded
            .iter()
            .find(|(token_line, token_start, _, _)| {
                *token_line == line && *token_start == character
            })
            .map(|(_, _, _, token_type)| *token_type)
            .unwrap_or_else(|| panic!("no semantic token at {needle}+{offset}: {decoded:?}"))
    };

    // Package/import namespaces and workspace types.
    assert_eq!(type_at("package app", "package ".len()), 0);
    assert_eq!(type_at("import model.Person", "import ".len()), 0);
    assert_eq!(type_at("import model.Person", "import model.".len()), 2);
    assert_eq!(type_at("import model.Status", "import model.".len()), 3);
    assert_eq!(type_at("void run(Person", "void run(".len()), 2);
    assert_eq!(
        type_at(
            "void run(Person person, Status",
            "void run(Person person, ".len()
        ),
        3
    );

    // Type parameters and method/field usages.
    assert_eq!(type_at("class Box<T>", "class Box<".len()), 6);
    assert_eq!(type_at("T value", 0), 6);
    assert_eq!(type_at("T value", "T ".len()), 9);
    assert_eq!(type_at("person.greet", "person.".len()), 13);
    assert_eq!(type_at("person.name", "person.".len()), 9);
    assert_eq!(type_at("String label", "String ".len()), 8);
    assert_eq!(type_at("label = person", 0), 8);

    // Local enum constants and their references.
    assert_eq!(type_at("RED,", 0), 10);
    assert_eq!(type_at("Color.RED", "Color.".len()), 10);
    assert_eq!(type_at("Color color", "Color ".len()), 8);
    assert_eq!(type_at("boxOf(person", 0), 13);
    assert_eq!(type_at("U boxOf", 0), 6);

    // Range requests return the subset of tokens intersecting the range.
    let range = client.request(
        "textDocument/semanticTokens/range",
        json!({
            "textDocument": {"uri": uri},
            "range": {
                "start": {"line": 15, "character": 0},
                "end": {"line": 15, "character": 100}
            }
        }),
    );
    let range_data: Vec<u64> = range["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_u64().unwrap())
        .collect();
    let mut range_tokens: Vec<(u64, u64, u64, u64)> = Vec::new();
    let mut range_line = 0u64;
    let mut range_start = 0u64;
    for chunk in range_data.chunks(5) {
        range_line += chunk[0];
        range_start = if chunk[0] == 0 {
            range_start + chunk[1]
        } else {
            chunk[1]
        };
        range_tokens.push((range_line, range_start, chunk[2], chunk[3]));
    }
    let mut expected: Vec<(u64, u64, u64, u64)> = decoded
        .iter()
        .filter(|(line, _, _, _)| *line == 15)
        .map(|(line, start, length, token_type)| (*line, *start, *length, *token_type))
        .collect();
    expected.sort();
    range_tokens.sort();
    assert_eq!(range_tokens, expected, "{range}");

    // Delta responses: empty edits when unchanged, replacement edit after edits,
    // and full data fallback for an unknown previous result id.
    let result_id = tokens["resultId"].as_str().unwrap().to_owned();
    let delta = client.request(
        "textDocument/semanticTokens/full/delta",
        json!({
            "textDocument": {"uri": uri},
            "previousResultId": result_id
        }),
    );
    assert_eq!(delta["edits"], json!([]), "{delta}");
    let unchanged_id = delta["resultId"].as_str().unwrap().to_owned();

    let changed = text.replace(
        "String item = box.value;",
        "String item = box.value;\n        int extra = 1;",
    );
    let diagnostics = client.change(&uri, 2, &changed);
    assert_eq!(diagnostics, json!([]));
    let delta = client.request(
        "textDocument/semanticTokens/full/delta",
        json!({
            "textDocument": {"uri": uri},
            "previousResultId": unchanged_id
        }),
    );
    let edits = delta["edits"].as_array().unwrap();
    assert_eq!(edits.len(), 1, "{delta}");
    assert_eq!(edits[0]["start"], 0);
    assert_eq!(edits[0]["deleteCount"], data.len());
    let full = client.request(
        "textDocument/semanticTokens/full",
        json!({"textDocument": {"uri": uri}}),
    );
    assert_eq!(edits[0]["data"], full["data"]);

    let unknown = client.request(
        "textDocument/semanticTokens/full/delta",
        json!({
            "textDocument": {"uri": uri},
            "previousResultId": "unknown"
        }),
    );
    assert!(unknown["data"].is_array(), "{unknown}");

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn infers_lambda_parameter_types_from_functional_interfaces() {
    let root = project_dir("lambdas");
    let text = "package demo;\n\nimport java.util.ArrayList;\nimport java.util.List;\n\ninterface Handler<T> {\n    void handle(T value);\n}\n\npublic class Lambdas {\n    void run() {\n        List<String> names = new ArrayList<String>();\n        names.stream().filter(s -> s.isEmpty()).forEach(t -> System.out.println(t.length()));\n        names.forEach(u -> System.out.println(u.length()));\n        Handler<Integer> handler = v -> System.out.println(v);\n        Handler<String> other = null;\n        other = w -> System.out.println(w);\n    }\n}\n";
    let path = root.join("Lambdas.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    assert_eq!(client.open(&uri, text), json!([]));

    let hover_at = |client: &mut Client, needle: &str, offset: usize| -> String {
        let start = occurrence_byte_via_scan(text, needle, 0) + offset;
        let hover = client.request(
            "textDocument/hover",
            json!({"textDocument": {"uri": uri}, "position": position_at_byte(text, start)}),
        );
        hover["contents"]["value"]
            .as_str()
            .unwrap_or_else(|| panic!("no hover for {needle}: {hover}"))
            .to_owned()
    };
    let filter_param = occurrence_byte_via_scan(text, "filter(s ->", 0) + "filter(".len();
    let hover = hover_at(&mut client, "filter(s ->", "filter(".len());
    assert!(hover.contains("String s"), "{hover}");
    let hover = hover_at(&mut client, "s.isEmpty", 1);
    assert!(hover.contains("String s"), "{hover}");
    let definition = client.request(
        "textDocument/definition",
        json!({
            "textDocument": {"uri": uri},
            "position": position_at_byte(text, occurrence_byte_via_scan(text, "s.isEmpty", 0))
        }),
    );
    assert_eq!(
        definition[0]["range"]["start"],
        position_at_byte(text, filter_param),
        "{definition}"
    );

    let hover = hover_at(&mut client, "t.length", 1);
    assert!(hover.contains("String t"), "{hover}");
    let hover = hover_at(&mut client, "u.length", 1);
    assert!(hover.contains("String u"), "{hover}");
    let hover = hover_at(&mut client, "println(v)", "println(".len() + 1);
    assert!(hover.contains("Integer v"), "{hover}");
    let hover = hover_at(&mut client, "println(w)", "println(".len() + 1);
    assert!(hover.contains("String w"), "{hover}");

    let completion = client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": uri},
            "position": position_at_byte(
                text,
                occurrence_byte_via_scan(text, "s.isEmpty", 0) + "s.".len()
            )
        }),
    );
    let is_empty = completion["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["label"] == "isEmpty")
        .unwrap_or_else(|| panic!("no String member completion for lambda param: {completion}"));
    assert_eq!(is_empty["detail"], "boolean isEmpty()");

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn infers_types_for_binary_unary_conditional_array_and_field_expressions() {
    let root = project_dir("inference");
    let text = "package demo;\n\npublic class Inference {\n    static class Node {\n        String label;\n        Node next;\n    }\n\n    void run() {\n        var n = 1 + 2;\n        var d = 1.5 + 2;\n        var l = 1L + 2;\n        var cat = \"a\" + 1;\n        var flag = n > 1;\n        var ternary = flag ? \"yes\" : \"no\";\n        String[] parts = new String[2];\n        var part = parts[0];\n        int[] numbers = new int[2];\n        var number = numbers[0];\n        Node node = new Node();\n        var next = node.next;\n        var label = next.label;\n        var sysout = System.out;\n        var assigned = (n = 5);\n        var negated = -d;\n        var text = \"abc\";\n        var length = text.length();\n    }\n}\n";
    let path = root.join("Inference.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    assert_eq!(client.open(&uri, text), json!([]));

    let hover_at = |client: &mut Client, needle: &str, offset: usize| -> String {
        let start = occurrence_byte_via_scan(text, needle, 0) + offset;
        let hover = client.request(
            "textDocument/hover",
            json!({"textDocument": {"uri": uri}, "position": position_at_byte(text, start)}),
        );
        hover["contents"]["value"]
            .as_str()
            .unwrap_or_else(|| panic!("no hover for {needle}: {hover}"))
            .to_owned()
    };

    for (needle, expected) in [
        ("var n ", "int n"),
        ("var d ", "double d"),
        ("var l ", "long l"),
        ("var cat ", "String cat"),
        ("var flag ", "boolean flag"),
        ("var ternary ", "String ternary"),
        ("var part ", "String part"),
        ("var number ", "int number"),
        ("var next ", "Node next"),
        ("var label ", "String label"),
        ("var sysout ", "PrintStream sysout"),
        ("var assigned ", "int assigned"),
        ("var negated ", "double negated"),
        ("var text ", "String text"),
        ("var length ", "int length"),
    ] {
        let hover = hover_at(&mut client, needle, "var ".len());
        assert!(
            hover.contains(expected),
            "{needle}: expected {expected} in {hover}"
        );
    }

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn streams_annotations_and_chain_type_inference() {
    let root = project_dir("streams");
    let text = "package demo;\n\nimport java.util.ArrayList;\nimport java.util.List;\n\npublic class Streams {\n    @Override\n    public String toString() {\n        return \"x\";\n    }\n\n    void run() {\n        List<String> names = new ArrayList<String>();\n        var filtered = names.stream().filter(s -> s.isEmpty()).toList();\n        List<String> result = names.stream().filter(s -> !s.isEmpty()).sorted().toList();\n        names.stream().forEach(s -> System.out.println(s));\n        var count = names.stream().count();\n    }\n}\n";
    let path = root.join("Streams.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let builtin_jdk = builtin_only_jdk(&root);
    let mut client = Client::start_with_env(&[("ARRO_JLS_JDK_HOME", &builtin_jdk)]);
    client.initialize(&root);
    assert_eq!(client.open(&uri, text), json!([]));

    let hover_at = |client: &mut Client, needle: &str, offset: usize| -> String {
        let start = occurrence_byte_via_scan(text, needle, 0) + offset;
        let hover = client.request(
            "textDocument/hover",
            json!({"textDocument": {"uri": uri}, "position": position_at_byte(text, start)}),
        );
        hover["contents"]["value"]
            .as_str()
            .unwrap_or_else(|| panic!("no hover for {needle}: {hover}"))
            .to_owned()
    };

    let hover = hover_at(&mut client, "names.stream()", "names.".len());
    assert!(hover.contains("Stream<String> stream()"), "{hover}");
    let hover = hover_at(&mut client, "var filtered", "var ".len());
    assert!(hover.contains("List<String> filtered"), "{hover}");
    let hover = hover_at(&mut client, "var count", "var ".len());
    assert!(hover.contains("long count"), "{hover}");
    let hover = hover_at(&mut client, "@Override", 1);
    assert!(hover.contains("Override"), "{hover}");
    assert!(hover.contains("java.lang"), "{hover}");

    let completion = client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": uri},
            "position": position_at_byte(text, occurrence_byte_via_scan(text, "names.", 0) + "names.".len())
        }),
    );
    let stream_item = completion["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["label"] == "stream")
        .unwrap_or_else(|| panic!("no stream member: {completion}"));
    assert_eq!(stream_item["detail"], "Stream<String> stream()");

    // Member completion and hover work on chained call results.
    let chain_cursor =
        occurrence_byte_via_scan(text, "names.stream().", 0) + "names.stream().".len();
    let completion = client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": uri},
            "position": position_at_byte(text, chain_cursor)
        }),
    );
    let to_list = completion["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["label"] == "toList")
        .unwrap_or_else(|| panic!("no chained member completion: {completion}"));
    assert_eq!(to_list["detail"], "List<String> toList()");
    let filter = completion["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["label"] == "filter")
        .unwrap_or_else(|| panic!("no chained filter completion: {completion}"));
    assert_eq!(
        filter["detail"],
        "Stream<String> filter(Predicate<? super String> predicate)"
    );

    let filter_pos = occurrence_byte_via_scan(text, "filter(s ->", 0) + 1;
    let hover = client.request(
        "textDocument/hover",
        json!({
            "textDocument": {"uri": uri},
            "position": position_at_byte(text, filter_pos)
        }),
    );
    let hover_value = hover["contents"]["value"].as_str().unwrap();
    assert!(
        hover_value.contains("Stream<String> filter(Predicate<? super String> predicate)"),
        "{hover_value}"
    );
    let to_list_pos = occurrence_byte_via_scan(text, "toList()", 0) + 1;
    let hover = client.request(
        "textDocument/hover",
        json!({
            "textDocument": {"uri": uri},
            "position": position_at_byte(text, to_list_pos)
        }),
    );
    let hover_value = hover["contents"]["value"].as_str().unwrap();
    assert!(
        hover_value.contains("List<String> toList()"),
        "{hover_value}"
    );

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn watched_file_changes_update_workspace_cache_incrementally() {
    let root = project_dir("watcher");
    let b_path = root.join("B.java");
    std::fs::write(&b_path, "package demo;\nclass Beta {}\n").unwrap();
    let mut client = Client::start();
    client.initialize(&root);
    let symbols = client.request("workspace/symbol", json!({"query": "Beta"}));
    assert!(
        symbols
            .as_array()
            .unwrap()
            .iter()
            .any(|symbol| symbol["name"] == "Beta"),
        "{symbols}"
    );

    // External modification of a closed workspace file.
    std::fs::write(&b_path, "package demo;\nclass Gamma {}\n").unwrap();
    client.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes": [{"uri": file_uri(&b_path), "type": 2}]}),
    );
    let symbols = client.request("workspace/symbol", json!({"query": "Beta"}));
    assert!(
        !symbols
            .as_array()
            .unwrap()
            .iter()
            .any(|symbol| symbol["name"] == "Beta"),
        "{symbols}"
    );
    let symbols = client.request("workspace/symbol", json!({"query": "Gamma"}));
    assert!(
        symbols
            .as_array()
            .unwrap()
            .iter()
            .any(|symbol| symbol["name"] == "Gamma"),
        "{symbols}"
    );

    // Newly created workspace file.
    let c_path = root.join("C.java");
    std::fs::write(&c_path, "package demo;\nclass Delta {}\n").unwrap();
    client.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes": [{"uri": file_uri(&c_path), "type": 1}]}),
    );
    let symbols = client.request("workspace/symbol", json!({"query": "Delta"}));
    assert!(
        symbols
            .as_array()
            .unwrap()
            .iter()
            .any(|symbol| symbol["name"] == "Delta"),
        "{symbols}"
    );

    // Deleted workspace file.
    std::fs::remove_file(&c_path).unwrap();
    client.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes": [{"uri": file_uri(&c_path), "type": 3}]}),
    );
    let symbols = client.request("workspace/symbol", json!({"query": "Delta"}));
    assert!(
        !symbols
            .as_array()
            .unwrap()
            .iter()
            .any(|symbol| symbol["name"] == "Delta"),
        "{symbols}"
    );

    client.shutdown();
}

#[test]
fn inlay_hints_for_parameters_and_var_types() {
    let root = project_dir("inlay-hints");
    let text = "package demo;\n\nimport java.util.ArrayList;\n\nclass Connector {\n    void connect(String host, int port) {}\n    void appendAll(ArrayList<String> values) {}\n    void log(String message) {}\n}\n\npublic class Use {\n    void run() {\n        Connector c = new Connector();\n        c.connect(\"localhost\", 8080);\n        String host = \"h\";\n        int port = 1;\n        c.connect(host, port);\n        var names = new ArrayList<String>();\n        names.add(\"x\");\n        c.appendAll(names);\n        c.log(\"hi\");\n    }\n}\n";
    let path = root.join("Use.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    assert_eq!(client.open(&uri, text), json!([]));

    let end = position_at_byte(text, text.len());
    let hints = client.request(
        "textDocument/inlayHint",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": {"line": 0, "character": 0}, "end": end}
        }),
    );
    let items = hints.as_array().unwrap();
    let labels: Vec<&str> = items
        .iter()
        .filter_map(|hint| hint["label"].as_str())
        .collect();
    assert_eq!(
        labels,
        vec![
            "host: ",
            "port: ",
            ": ArrayList<String>",
            "e: ",
            "values: ",
            "message: "
        ],
        "{hints}"
    );
    let host_hint = items.iter().find(|hint| hint["label"] == "host: ").unwrap();
    assert_eq!(host_hint["kind"], 2);
    assert_eq!(
        host_hint["position"],
        position_at_byte(text, occurrence_byte_via_scan(text, "\"localhost\"", 0))
    );
    let var_hint = items
        .iter()
        .find(|hint| hint["label"] == ": ArrayList<String>")
        .unwrap();
    assert_eq!(var_hint["kind"], 1);
    assert_eq!(
        var_hint["position"],
        position_at_byte(
            text,
            occurrence_byte_via_scan(text, "var names", 0) + "var names".len()
        )
    );

    // Requesting only a single line returns hints within that range.
    let log_line = position_of(text, "c.log(\"hi\");", 0)["line"]
        .as_u64()
        .unwrap();
    let hints = client.request(
        "textDocument/inlayHint",
        json!({
            "textDocument": {"uri": uri},
            "range": {
                "start": {"line": log_line, "character": 0},
                "end": {"line": log_line, "character": 100}
            }
        }),
    );
    let labels: Vec<&str> = hints
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|hint| hint["label"].as_str())
        .collect();
    assert_eq!(labels, vec!["message: "], "{hints}");

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn completion_offers_override_and_implement_stubs() {
    let root = project_dir("override-completion");
    let text = "package demo;\n\ninterface Greeter {\n    void greet(String name);\n}\n\nclass Impl implements Greeter {\n    \n}\n\nclass Worker implements Runnable {\n    \n}\n";
    let path = root.join("Impl.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&uri, text);
    let messages: Vec<&str> = diagnostics
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["message"].as_str())
        .collect();
    assert_eq!(
        messages,
        vec![
            "Impl is not abstract and does not override abstract method greet()",
            "Worker is not abstract and does not override abstract method run()",
        ],
        "{diagnostics}"
    );
    let completion_at = |client: &mut Client, cursor: usize| -> Value {
        client.request(
            "textDocument/completion",
            json!({
                "textDocument": {"uri": uri},
                "position": position_at_byte(text, cursor)
            }),
        )
    };
    let impl_needle = "class Impl implements Greeter {\n    ";
    let impl_cursor = occurrence_byte_via_scan(text, impl_needle, 0) + impl_needle.len();
    let completion = completion_at(&mut client, impl_cursor);
    let greet = completion["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["label"] == "greet")
        .unwrap_or_else(|| panic!("no greet override completion: {completion}"));
    assert_eq!(greet["kind"], 2);
    assert_eq!(greet["detail"], "public void greet(String name)");
    let insert = greet["insertText"].as_str().unwrap();
    assert!(
        insert.starts_with("@Override\n    public void greet(String name) {"),
        "{insert}"
    );
    assert!(insert.contains("UnsupportedOperationException"), "{insert}");

    let worker_needle = "class Worker implements Runnable {\n    ";
    let worker_cursor = occurrence_byte_via_scan(text, worker_needle, 0) + worker_needle.len();
    let completion = completion_at(&mut client, worker_cursor);
    let run = completion["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["label"] == "run")
        .unwrap_or_else(|| panic!("no run override completion: {completion}"));
    assert_eq!(run["detail"], "public void run()");
    assert!(
        run["insertText"]
            .as_str()
            .unwrap()
            .starts_with("@Override\n    public void run() {"),
        "{run}"
    );

    // Inside a method body override stubs are not offered.
    let nested = "package demo;\n\nclass Impl2 implements Greeter {\n    void run() {\n        gr\n    }\n}\n\ninterface Greeter {\n    void greet(String name);\n}\n";
    let diagnostics = client.change(&uri, 2, nested);
    assert!(!diagnostics.as_array().unwrap().is_empty());
    let cursor = occurrence_byte_via_scan(nested, "        gr", 0) + "        gr".len();
    let completion = client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": uri},
            "position": position_at_byte(nested, cursor)
        }),
    );
    assert!(
        !completion["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["insertText"]
                .as_str()
                .is_some_and(|text| text.contains("@Override"))),
        "{completion}"
    );

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn diagnostics_for_duplicate_members_and_missing_return() {
    let root = project_dir("semantic-diagnostics");
    let text = "package demo;\n\nimport java.util.List;\n\nclass Broken {\n    int missing() {\n        System.out.println(\"x\");\n    }\n\n    void okVoid() {\n    }\n\n    int okReturn() {\n        return 1;\n    }\n\n    int okThrow() {\n        throw new IllegalStateException();\n    }\n\n    int okWhile() {\n        while (true) {\n        }\n    }\n\n    void pick(int value) {\n    }\n\n    void pick(int other) {\n    }\n\n    void pick(String text) {\n    }\n\n    void pick(List<String> values) {\n    }\n\n    void pick(List<Integer> other) {\n    }\n\n    void pick(String... values) {\n    }\n\n    void pick(String[] values) {\n    }\n\n    Broken() {\n    }\n\n    Broken(int value) {\n    }\n\n    Broken(int other) {\n    }\n}\n";
    let path = root.join("Broken.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&uri, text);
    let items = diagnostics.as_array().unwrap();
    let messages: Vec<&str> = items
        .iter()
        .filter_map(|item| item["message"].as_str())
        .collect();
    for expected in [
        "missing return statement",
        "duplicate method 'pick(int)'",
        "duplicate method 'pick(List)'",
        "duplicate method 'pick(String[])'",
        "duplicate constructor 'Broken(int)'",
    ] {
        assert!(
            messages.contains(&expected),
            "missing diagnostic {expected}: {messages:?}"
        );
    }
    assert_eq!(items.len(), 5, "{diagnostics}");
    assert!(
        items.iter().all(|item| item["severity"] == 1),
        "{diagnostics}"
    );
    let missing_line = position_of(text, "int missing", 0)["line"]
        .as_u64()
        .unwrap();
    let missing = items
        .iter()
        .find(|item| item["message"] == "missing return statement")
        .unwrap();
    assert_eq!(missing["range"]["start"]["line"], missing_line);
    let duplicate_int_line = position_of(text, "void pick(int other)", 0)["line"]
        .as_u64()
        .unwrap();
    let duplicate_int = items
        .iter()
        .find(|item| item["message"] == "duplicate method 'pick(int)'")
        .unwrap();
    assert_eq!(duplicate_int["range"]["start"]["line"], duplicate_int_line);

    // Quick fixes for the diagnostics.
    let duplicate_pos = position_at_byte(
        text,
        occurrence_byte_via_scan(text, "pick(int other)", 0) + 1,
    );
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": duplicate_pos, "end": duplicate_pos},
            "context": {"diagnostics": [], "only": ["quickfix"]}
        }),
    );
    let remove = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["title"] == "Remove duplicate method 'pick(int)'")
        .unwrap_or_else(|| panic!("no remove duplicate action: {actions}"));
    assert_eq!(
        remove["edit"]["changes"][&uri][0]["range"]["start"]["line"],
        duplicate_int_line
    );
    assert_eq!(remove["edit"]["changes"][&uri][0]["newText"], "");

    let missing_pos = position_at_byte(text, occurrence_byte_via_scan(text, "missing()", 0) + 1);
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": missing_pos, "end": missing_pos},
            "context": {"diagnostics": [], "only": ["quickfix"]}
        }),
    );
    let add_return = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["title"] == "Add 'return 0;'")
        .unwrap_or_else(|| panic!("no add-return action: {actions}"));
    let edit = &add_return["edit"]["changes"][&uri][0];
    assert_eq!(edit["newText"], "        return 0;\n");
    assert_eq!(edit["range"]["start"]["line"], missing_line + 2, "{edit}");

    // Fixing the duplicate removes its diagnostic on the next change.
    let fixed = text.replace("void pick(int other) {", "void pick(long other) {");
    let diagnostics = client.change(&uri, 2, &fixed);
    assert!(
        !diagnostics
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["message"] == "duplicate method 'pick(int)'"),
        "{diagnostics}"
    );

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn generics_substitution_in_hover_completion_and_var_inference() {
    let root = project_dir("generics");
    let box_text = "package demo;\n\npublic class Box<T> {\n    public T value;\n    public T get() { return value; }\n    public void set(T next) { value = next; }\n}\n";
    let box_path = root.join("Box.java");
    std::fs::write(&box_path, box_text).unwrap();
    let box_uri = file_uri(&box_path);
    let text = "package demo;\n\nimport java.util.ArrayList;\nimport java.util.HashMap;\nimport java.util.List;\nimport java.util.Map;\n\nclass Holder<T> {\n    T item;\n}\n\nclass StringBox extends Box<String> {\n}\n\npublic class Use {\n    void run() {\n        List<String> names = new ArrayList<String>();\n        names.add(\"x\");\n        String first = names.get(0);\n        var inferred = names.get(0);\n        var upper = inferred.toUpperCase();\n        Map<String, Integer> counts = new HashMap<String, Integer>();\n        Integer count = counts.get(\"a\");\n        Box<String> box = new Box<String>();\n        String fromBox = box.get();\n        String boxValue = box.value;\n        box.set(\"y\");\n        StringBox stringBox = new StringBox();\n        String inherited = stringBox.get();\n        Holder<String> holder = new Holder<String>();\n        var nested = holder.item;\n    }\n}\n";
    let path = root.join("Use.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    assert_eq!(client.open(&box_uri, box_text), json!([]));
    assert_eq!(client.open(&uri, text), json!([]));

    let hover_at = |client: &mut Client, needle: &str, offset: usize| -> String {
        let start = occurrence_byte_via_scan(text, needle, 0) + offset;
        let hover = client.request(
            "textDocument/hover",
            json!({"textDocument": {"uri": uri}, "position": position_at_byte(text, start)}),
        );
        hover["contents"]["value"]
            .as_str()
            .unwrap_or_else(|| panic!("no hover for {needle}: {hover}"))
            .to_owned()
    };
    let completion_detail = |client: &mut Client, needle: &str, member: &str| -> String {
        let after = occurrence_byte_via_scan(text, needle, 0) + needle.len();
        let completion = client.request(
            "textDocument/completion",
            json!({"textDocument": {"uri": uri}, "position": position_at_byte(text, after)}),
        );
        completion["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["label"] == member)
            .and_then(|item| item["detail"].as_str())
            .unwrap_or_else(|| panic!("no member {member} in {completion}"))
            .to_owned()
    };

    // Builtin generic member signatures are substituted with the variable's args.
    let hover = hover_at(&mut client, "names.get(0)", "names.".len());
    assert!(hover.contains("String get(int index)"), "{hover}");
    let hover = hover_at(&mut client, "names.add(\"x\")", "names.".len());
    assert!(hover.contains("boolean add(String e)"), "{hover}");
    let hover = hover_at(&mut client, "counts.get(\"a\")", "counts.".len());
    assert!(hover.contains("Integer get(Object key)"), "{hover}");
    assert_eq!(
        completion_detail(&mut client, "names.", "get"),
        "String get(int index)"
    );
    assert_eq!(
        completion_detail(&mut client, "counts.", "get"),
        "Integer get(Object key)"
    );

    // Workspace generic class member substitution.
    let hover = hover_at(&mut client, "box.get()", "box.".len());
    assert!(hover.contains("String get()"), "{hover}");
    assert_eq!(
        completion_detail(&mut client, "box.", "get"),
        "String get()"
    );
    assert_eq!(
        completion_detail(&mut client, "box.", "value"),
        "String value"
    );
    let hover = hover_at(&mut client, "box.value", "box.".len());
    assert!(hover.contains("String value"), "{hover}");

    // Generic superclass with concrete arguments: `StringBox extends Box<String>`.
    let hover = hover_at(&mut client, "stringBox.get()", "stringBox.".len());
    assert!(hover.contains("String get()"), "{hover}");

    // `var` inference works through generic and builtin calls.
    let hover = hover_at(&mut client, "var inferred", "var ".len());
    assert!(hover.contains("String inferred"), "{hover}");
    let hover = hover_at(&mut client, "var upper", "var ".len());
    assert!(hover.contains("String upper"), "{hover}");
    let hover = hover_at(&mut client, "var nested", "var ".len());
    assert!(hover.contains("String nested"), "{hover}");

    // Signature help shows substituted parameter types.
    let set_open = occurrence_byte_via_scan(text, "box.set", 0) + "box.set".len();
    let help = client.request(
        "textDocument/signatureHelp",
        json!({"textDocument": {"uri": uri}, "position": position_at_byte(text, set_open)}),
    );
    let labels: Vec<&str> = help["signatures"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|signature| signature["label"].as_str())
        .collect();
    assert!(
        labels.contains(&"void set(String next)"),
        "expected substituted signature: {help}"
    );

    client.close_document(&box_uri);
    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn prefix_completion_filters_and_does_not_leak_other_members() {
    let root = project_dir("completion");
    let text = "package demo;\n\npublic class Box {\n    int width;\n    String label;\n    int height;\n\n    void resize() {\n        wi\n        this.wi\n    }\n}\n";
    let path = root.join("Box.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&uri, text);
    let syntax_diagnostics: Vec<&Value> = diagnostics
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| {
            item["message"].as_str().is_some_and(|message| {
                message.starts_with("syntax error:") || message == "';' expected"
            })
        })
        .collect();
    assert!(
        !syntax_diagnostics.is_empty(),
        "expected syntax diagnostics for incomplete buffer: {diagnostics}"
    );

    let cursor = position_after(text, "        wi", 0);
    let completion = client.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uri}, "position": cursor}),
    );
    let prefix_labels = labels(&completion);
    assert!(
        prefix_labels.contains(&"width".to_owned()),
        "{prefix_labels:?}"
    );
    assert!(
        !prefix_labels.contains(&"label".to_owned()),
        "{prefix_labels:?}"
    );
    assert!(
        !prefix_labels.contains(&"height".to_owned()),
        "{prefix_labels:?}"
    );

    let cursor = position_after(text, "this.wi", 0);
    let completion = client.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uri}, "position": cursor}),
    );
    let member_labels = labels(&completion);
    assert!(
        member_labels.contains(&"width".to_owned()),
        "{member_labels:?}"
    );
    assert!(
        !member_labels.contains(&"label".to_owned()),
        "{member_labels:?}"
    );
    assert!(
        !member_labels.contains(&"while".to_owned()),
        "{member_labels:?}"
    );

    // UTF-16 range check: diagnostics after a surrogate pair point at the right column.
    let broken = "class U {\n    String s = \"😀\" + \"oops;\n}\n";
    let diagnostics = client.change(&uri, 2, broken);
    let items = diagnostics.as_array().unwrap();
    let string_diag = items
        .iter()
        .find(|item| {
            item["message"]
                .as_str()
                .unwrap()
                .contains("unterminated string literal")
        })
        .unwrap_or_else(|| panic!("{items:?}"));
    let quote = broken.rfind("\"oops").unwrap();
    assert_eq!(
        string_diag["range"]["start"],
        position_at_byte(broken, quote)
    );
    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn diagnostics_for_unresolved_imports_and_types_with_quickfixes() {
    let root = project_dir("unresolved-imports-types");
    let person_path = root.join("model").join("Person.java");
    std::fs::create_dir_all(person_path.parent().unwrap()).unwrap();
    let person_text =
        "package model;\n\npublic class Person {\n    public static int count() { return 1; }\n}\n";
    std::fs::write(&person_path, person_text).unwrap();
    let use_path = root.join("app").join("Use.java");
    std::fs::create_dir_all(use_path.parent().unwrap()).unwrap();
    let text = "package app;\n\nimport java.util.List;\nimport model.Person;\nimport java.util.MissingList;\nimport model.Missing;\nimport static java.lang.Math.nope;\nimport static model.Person.absent;\n\npublic class Use {\n    List<String> names;\n    Person person;\n    MissingList badImported;\n    Missing badModel;\n    MissingType local;\n    OtherMissing other;\n\n    void run() {\n        int a = nope(1);\n        int b = absent();\n        try {\n        } catch (FakeException error) {\n        }\n    }\n}\n";
    std::fs::write(&use_path, text).unwrap();
    let uri = file_uri(&use_path);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&uri, text);
    let items = diagnostics.as_array().unwrap();
    let unresolved: Vec<(String, String)> = items
        .iter()
        .filter(|item| {
            item["code"]
                .as_str()
                .is_some_and(|code| code.starts_with("unresolved-"))
        })
        .map(|item| {
            (
                item["code"].as_str().unwrap().to_owned(),
                item["message"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    let expected = [
        (
            "unresolved-import",
            "cannot resolve import 'java.util.MissingList'",
        ),
        ("unresolved-import", "cannot resolve import 'model.Missing'"),
        (
            "unresolved-import",
            "cannot resolve import 'java.lang.Math.nope'",
        ),
        (
            "unresolved-import",
            "cannot resolve import 'model.Person.absent'",
        ),
        ("unresolved-type", "cannot find symbol: class MissingType"),
        ("unresolved-type", "cannot find symbol: class OtherMissing"),
        ("unresolved-type", "cannot find symbol: class FakeException"),
    ];
    for (code, message) in expected {
        assert!(
            unresolved
                .iter()
                .any(|entry| entry.0 == code && entry.1 == message),
            "missing unresolved diagnostic {code}/{message}: {diagnostics}"
        );
    }
    assert!(
        !unresolved
            .iter()
            .any(|entry| entry.1.contains("'List'") || entry.1.contains("'Person'")),
        "false positive on resolved types/imports: {diagnostics}"
    );
    assert!(
        items
            .iter()
            .filter(|item| item["code"]
                .as_str()
                .is_some_and(|code| code.starts_with("unresolved-")))
            .all(|item| item["severity"] == 1),
        "{diagnostics}"
    );

    // Quick fix: remove an unresolved import.
    let missing_import_pos = position_of(text, "import java.util.MissingList;", 0);
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": missing_import_pos, "end": missing_import_pos},
            "context": {"diagnostics": [], "only": ["quickfix"]}
        }),
    );
    let remove = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["title"] == "Remove unresolved import 'java.util.MissingList'")
        .unwrap_or_else(|| panic!("no remove unresolved import action: {actions}"));
    let edit = &remove["edit"]["changes"][&uri][0];
    assert_eq!(edit["newText"], "");
    assert_eq!(
        edit["range"]["start"]["line"],
        position_of(text, "import java.util.MissingList;", 0)["line"]
    );

    // Quick fix: create the missing top-level class next to the current file.
    let missing_type_pos =
        position_at_byte(text, occurrence_byte_via_scan(text, "MissingType", 0) + 1);
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": missing_type_pos, "end": missing_type_pos},
            "context": {"diagnostics": [], "only": ["quickfix"]}
        }),
    );
    let create = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["title"] == "Create class 'MissingType' in package 'app'")
        .unwrap_or_else(|| panic!("no create missing type action: {actions}"));
    let changes = create["edit"]["documentChanges"].as_array().unwrap();
    assert_eq!(changes[0]["kind"], "create", "{create}");
    let created_uri = changes[0]["uri"].as_str().unwrap();
    assert!(
        created_uri.ends_with("/app/MissingType.java"),
        "{created_uri}"
    );
    let created_text = changes[1]["edits"][0]["newText"].as_str().unwrap();
    assert!(created_text.contains("package app;"), "{created_text}");
    assert!(
        created_text.contains("public class MissingType"),
        "{created_text}"
    );

    // Wildcard imports suppress unresolved-type false positives.
    let wildcard = "package app;\n\nimport java.util.*;\n\npublic class Use {\n    UnknownFromWildcard value;\n}\n";
    let diagnostics = client.change(&uri, 2, wildcard);
    assert!(
        !diagnostics
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["code"] == "unresolved-type"),
        "{diagnostics}"
    );

    // Resolved imports/types clear all diagnostics after the workspace index.
    let fixed = "package app;\n\nimport java.util.List;\nimport model.Person;\n\npublic class Use {\n    List<String> names;\n    Person person;\n}\n";
    let diagnostics = client.change(&uri, 3, fixed);
    assert_eq!(diagnostics, json!([]));

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn quickfixes_for_incompatible_types_and_call_arguments() {
    let root = project_dir("incompatible-quickfixes");
    let text = "package demo;\n\nclass Thing {\n    Thing(int value) {}\n}\n\npublic class QuickFix {\n    int count = \"bad\";\n\n    String label(int value) {\n        return value;\n    }\n\n    int add(int a, int b) {\n        return a + b;\n    }\n\n    void doAdd(int x) {\n    }\n\n    void run() {\n        int number = \"text\";\n        int good = 1;\n        good = \"oops\";\n        int sum = add(1, \"x\");\n        doAdd(\"x\");\n        new Thing();\n        new Thing(1, 2);\n    }\n}\n";
    let path = root.join("QuickFix.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&uri, text);
    assert!(
        !diagnostics.as_array().unwrap().is_empty(),
        "expected incompatible-type diagnostics: {diagnostics}"
    );
    let quickfix_at = |client: &mut Client, byte: usize| -> Value {
        let pos = position_at_byte(text, byte);
        client.request(
            "textDocument/codeAction",
            json!({
                "textDocument": {"uri": uri},
                "range": {"start": pos, "end": pos},
                "context": {"diagnostics": [], "only": ["quickfix"]}
            }),
        )
    };
    let find_action = |actions: &Value, title: &str| -> Value {
        actions
            .as_array()
            .unwrap()
            .iter()
            .find(|action| action["title"] == title)
            .cloned()
            .unwrap_or_else(|| panic!("missing quickfix {title}: {actions}"))
    };

    // Field initializer type mismatch: change the declared field type.
    let pos = occurrence_byte_via_scan(text, "\"bad\"", 0) + 1;
    let actions = quickfix_at(&mut client, pos);
    let action = find_action(&actions, "Change type of 'count' to 'String'");
    let edit = &action["edit"]["changes"][&uri][0];
    assert_eq!(edit["newText"], "String");
    assert_eq!(
        edit["range"]["start"]["line"],
        position_of(text, "int count", 0)["line"]
    );
    assert_eq!(edit["range"]["start"]["character"], 4);

    // Local initializer and assignment target changes.
    let pos = occurrence_byte_via_scan(text, "\"text\"", 0) + 1;
    let actions = quickfix_at(&mut client, pos);
    let action = find_action(&actions, "Change type of 'number' to 'String'");
    let edit = &action["edit"]["changes"][&uri][0];
    assert_eq!(edit["newText"], "String");
    assert_eq!(
        edit["range"]["start"]["line"],
        position_of(text, "int number", 0)["line"]
    );

    let pos = occurrence_byte_via_scan(text, "\"oops\"", 0) + 1;
    let actions = quickfix_at(&mut client, pos);
    let action = find_action(&actions, "Change type of 'good' to 'String'");
    let edit = &action["edit"]["changes"][&uri][0];
    assert_eq!(edit["newText"], "String");
    assert_eq!(
        edit["range"]["start"]["line"],
        position_of(text, "int good", 0)["line"]
    );

    // Return type mismatch: change the method return type.
    let pos = occurrence_byte_via_scan(text, "return value;", 0) + "return ".len() + 1;
    let actions = quickfix_at(&mut client, pos);
    let action = find_action(&actions, "Change return type of 'label' to 'int'");
    let edit = &action["edit"]["changes"][&uri][0];
    assert_eq!(edit["newText"], "int");
    assert_eq!(
        edit["range"]["start"]["line"],
        position_of(text, "String label", 0)["line"]
    );

    // Argument type/count mismatch: change the local method signature.
    let pos = occurrence_byte_via_scan(text, "add(1, \"x\")", 0) + 1;
    let actions = quickfix_at(&mut client, pos);
    let action = find_action(
        &actions,
        "Change signature of 'add' to 'add(int a, String b)'",
    );
    let edit = &action["edit"]["changes"][&uri][0];
    assert_eq!(edit["newText"], "(int a, String b)");
    assert_eq!(
        edit["range"]["start"]["line"],
        position_of(text, "int add(int a, int b)", 0)["line"]
    );

    let pos = occurrence_byte_via_scan(text, "doAdd(\"x\")", 0) + 1;
    let actions = quickfix_at(&mut client, pos);
    let action = find_action(&actions, "Change signature of 'doAdd' to 'doAdd(String x)'");
    assert_eq!(action["edit"]["changes"][&uri][0]["newText"], "(String x)");

    // Constructor arity/type mismatch.
    let pos = occurrence_byte_via_scan(text, "new Thing();", 0) + "new ".len() + 1;
    let actions = quickfix_at(&mut client, pos);
    let action = find_action(&actions, "Change constructor 'Thing' to 'Thing()'");
    assert_eq!(action["edit"]["changes"][&uri][0]["newText"], "()");

    let pos = occurrence_byte_via_scan(text, "new Thing(1, 2)", 0) + "new ".len() + 1;
    let actions = quickfix_at(&mut client, pos);
    let action = find_action(
        &actions,
        "Change constructor 'Thing' to 'Thing(int value, int arg1)'",
    );
    assert_eq!(
        action["edit"]["changes"][&uri][0]["newText"],
        "(int value, int arg1)"
    );

    client.close_document(&uri);
    client.shutdown();
}

fn apply_text_edits(text: &str, edits: &[Value]) -> String {
    let byte_at = |position: &Value| -> usize {
        let line = position["line"].as_u64().unwrap_or(0) as usize;
        let character = position["character"].as_u64().unwrap_or(0) as usize;
        let line_start = if line == 0 {
            0
        } else {
            text.match_indices('\n')
                .nth(line - 1)
                .map_or(text.len(), |(index, _)| index + 1)
        };
        let mut units = 0usize;
        for (offset, ch) in text[line_start..].char_indices() {
            if ch == '\n' || units >= character {
                return line_start + offset;
            }
            units += ch.len_utf16();
        }
        text.len()
    };
    let mut ranges: Vec<(usize, usize, String)> = edits
        .iter()
        .map(|edit| {
            (
                byte_at(&edit["range"]["start"]),
                byte_at(&edit["range"]["end"]),
                edit["newText"].as_str().unwrap_or("").to_owned(),
            )
        })
        .collect();
    ranges.sort_by_key(|(start, end, _)| (*start, *end));
    let mut result = text.to_owned();
    for (start, end, new_text) in ranges.into_iter().rev() {
        result.replace_range(start..end, &new_text);
    }
    result
}

#[test]
fn optional_mismatch_quickfixes_unwrap_change_type_and_add_import() {
    let root = project_dir("optional-quickfixes");
    let text = "package demo;\n\nimport java.util.List;\n\nclass Pet { String getName() { return \"\"; } }\nclass Owner { List<Pet> getPets() { return null; } }\n\npublic class OptionalUse {\n    String first = new Owner().getPets().stream().map(Pet::getName).findFirst();\n\n    void run(Owner owner) {\n        String local = owner.getPets().stream().map(Pet::getName).findFirst();\n    }\n}\n";
    let path = root.join("OptionalUse.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    let _ = client.open(&uri, text);
    let _ = client.request(
        "workspace/symbol",
        json!({"query": "__optional_quickfix_probe__"}),
    );
    let diagnostics = client.change(&uri, 2, text);
    let optional_errors: Vec<&Value> = diagnostics
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| {
            item["severity"] == 1
                && item["message"].as_str().is_some_and(|message| {
                    message.contains("Optional<String> cannot be converted to String")
                })
        })
        .collect();
    assert_eq!(optional_errors.len(), 2, "{diagnostics}");
    let actions_at = |client: &mut Client, diagnostic: &Value| -> Value {
        client.request(
            "textDocument/codeAction",
            json!({
                "textDocument": {"uri": uri},
                "range": diagnostic["range"],
                "context": {"diagnostics": [], "only": ["quickfix"]}
            }),
        )
    };
    for diagnostic in &optional_errors {
        let actions = actions_at(&mut client, diagnostic);
        let items = actions.as_array().unwrap();
        assert!(
            !items.iter().any(|action| action["title"]
                .as_str()
                .is_some_and(|title| title.starts_with("Cast to "))),
            "illegal cast offered for Optional<String>: {actions}"
        );
        let unwrap = items
            .iter()
            .find(|action| action["title"] == "Unwrap with orElseThrow()")
            .unwrap_or_else(|| panic!("no unwrap quickfix: {actions}"));
        let edits = unwrap["edit"]["changes"][&uri].as_array().unwrap();
        assert_eq!(edits.len(), 1, "{unwrap}");
        assert!(
            edits[0]["newText"]
                .as_str()
                .unwrap()
                .ends_with(".orElseThrow()"),
            "{unwrap}"
        );
        assert_eq!(edits[0]["range"], diagnostic["range"], "{unwrap}");
    }

    let field_diagnostic = optional_errors[0];
    let actions = actions_at(&mut client, field_diagnostic);
    let change_field = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["title"] == "Change type of 'first' to 'Optional<String>'")
        .cloned()
        .unwrap_or_else(|| panic!("no field type change quickfix: {actions}"));
    let edits = change_field["edit"]["changes"][&uri].as_array().unwrap();
    let field_type_pos = position_of(text, "String first", 0);
    assert!(
        edits.iter().any(|edit| {
            edit["newText"] == "Optional<String>"
                && edit["range"]["start"] == field_type_pos
                && edit["range"]["start"]["character"] == 4
        }),
        "{change_field}"
    );
    let import_edit = edits
        .iter()
        .find(|edit| {
            edit["newText"]
                .as_str()
                .is_some_and(|text| text.contains("import java.util.Optional;"))
        })
        .unwrap_or_else(|| panic!("missing import edit: {change_field}"));
    assert_eq!(import_edit["range"]["start"]["line"], 2, "{change_field}");
    let changed = apply_text_edits(text, edits);
    assert!(changed.contains("import java.util.Optional;"), "{changed}");
    assert!(changed.contains("Optional<String> first ="), "{changed}");

    let local_diagnostic = optional_errors[1];
    let actions = actions_at(&mut client, local_diagnostic);
    let change_local = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["title"] == "Change type of 'local' to 'Optional<String>'")
        .cloned()
        .unwrap_or_else(|| panic!("no local type change quickfix: {actions}"));
    let edits = change_local["edit"]["changes"][&uri].as_array().unwrap();
    let changed = apply_text_edits(text, edits);
    assert!(changed.contains("Optional<String> local ="), "{changed}");
    assert!(changed.contains("import java.util.Optional;"), "{changed}");

    let unwrap_actions = actions_at(&mut client, local_diagnostic);
    let unwrap = unwrap_actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["title"] == "Unwrap with orElseThrow()")
        .cloned()
        .unwrap();
    let unwrapped = apply_text_edits(text, unwrap["edit"]["changes"][&uri].as_array().unwrap());
    assert!(
        unwrapped.contains(
            "String local = (owner.getPets().stream().map(Pet::getName).findFirst()).orElseThrow();"
        ),
        "{unwrapped}"
    );
    let diagnostics = client.change(&uri, 3, &unwrapped);
    let local_line = position_of(text, "String local", 0)["line"]
        .as_u64()
        .unwrap();
    assert!(
        !diagnostics
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["range"]["start"]["line"] == local_line
                && item["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("incompatible types"))),
        "{diagnostics}"
    );
    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn casts_with_type_variables_and_wildcards_are_valid() {
    let root = project_dir("generic-cast-diagnostics");
    let text = "package demo;\n\nimport java.util.Comparator;\n\npublic class Casts {\n    static class Base<T> {}\n    static final class Absent<T> extends Base<T> {}\n    interface Multi<K, V> {}\n    static final class ListMulti<K, V> implements Multi<K, V> {}\n\n    @SuppressWarnings(\"unchecked\")\n    static <T> Base<T> fromAbsent(Absent<Object> absent) {\n        return (Base<T>) absent;\n    }\n\n    @SuppressWarnings({\"unchecked\", \"rawtypes\"})\n    static <E> Comparator<? super E> naturalComparator() {\n        return (Comparator<? super E>) Comparator.<Comparable>naturalOrder();\n    }\n\n    @SuppressWarnings(\"unchecked\")\n    static Object fromMulti(Multi<? extends String, ? extends Integer> multi) {\n        return (ListMulti<?, ?>) multi;\n    }\n\n    @SuppressWarnings(\"unchecked\")\n    static <T> Class<? extends T[]> arrayClass(Class<? extends Object[]> type) {\n        return (Class<? extends T[]>) type;\n    }\n\n    String invalidCast(Object value) {\n        return (String) (Integer) value;\n    }\n}\n";
    let path = root.join("Casts.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    let _ = client.open(&uri, text);
    let _ = client.request(
        "workspace/symbol",
        json!({"query": "__generic_cast_probe__"}),
    );
    let diagnostics = client.change(&uri, 2, text);
    let items = diagnostics.as_array().unwrap();
    let cast_errors: Vec<&Value> = items
        .iter()
        .filter(|item| item.get("code").and_then(Value::as_str) == Some("inconvertible-types"))
        .collect();
    assert_eq!(cast_errors.len(), 1, "{diagnostics}");
    let invalid_line = text
        .lines()
        .position(|line| line.contains("(String) (Integer) value"))
        .unwrap();
    assert_eq!(
        cast_errors[0]["range"]["start"]["line"].as_u64().unwrap() as usize,
        invalid_line,
        "{diagnostics}"
    );
    assert!(
        cast_errors[0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("cannot be cast")),
        "{diagnostics}"
    );
    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn cast_quickfix_follows_jls_for_primitives_and_references() {
    let root = project_dir("cast-quickfixes");
    let text = "package demo;\n\npublic class Casts {\n    void run(String s, double d, Object o) {\n        int fromString = s;\n        int fromDouble = d;\n        boolean fromInt = 1;\n        int fromObject = o;\n    }\n}\n";
    let path = root.join("Casts.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    let _ = client.open(&uri, text);
    let _ = client.request("workspace/symbol", json!({"query": "__cast_probe__"}));
    let diagnostics = client.change(&uri, 2, text);
    assert!(diagnostics.as_array().unwrap().len() >= 4, "{diagnostics}");
    let actions_at_expr = |client: &mut Client, initializer: &str| -> Value {
        let byte = occurrence_byte_via_scan(text, &format!("= {initializer};"), 0) + 2;
        let pos = position_at_byte(text, byte);
        client.request(
            "textDocument/codeAction",
            json!({
                "textDocument": {"uri": uri},
                "range": {"start": pos, "end": pos},
                "context": {"diagnostics": [], "only": ["quickfix"]}
            }),
        )
    };
    let has_title = |actions: &Value, title: &str| {
        actions
            .as_array()
            .unwrap()
            .iter()
            .any(|action| action["title"] == title)
    };

    let actions = actions_at_expr(&mut client, "s");
    assert!(!has_title(&actions, "Cast to 'int'"), "{actions}");
    assert!(
        has_title(&actions, "Change type of 'fromString' to 'String'"),
        "{actions}"
    );

    let actions = actions_at_expr(&mut client, "d");
    assert!(has_title(&actions, "Cast to 'int'"), "{actions}");
    assert!(
        has_title(&actions, "Change type of 'fromDouble' to 'double'"),
        "{actions}"
    );

    let actions = actions_at_expr(&mut client, "1");
    assert!(!has_title(&actions, "Cast to 'boolean'"), "{actions}");
    assert!(
        has_title(&actions, "Change type of 'fromInt' to 'int'"),
        "{actions}"
    );

    let actions = actions_at_expr(&mut client, "o");
    assert!(has_title(&actions, "Cast to 'int'"), "{actions}");
    assert!(
        has_title(&actions, "Change type of 'fromObject' to 'Object'"),
        "{actions}"
    );

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn refactor_extract_variable_constant_method_and_inline() {
    let root = project_dir("refactor-extract-inline");
    let text = "package demo;\n\npublic class Refactor {\n    private int limit = 10;\n    private static final int LIMIT = 40 + 2;\n\n    int add(int a, int b) { return a + b; }\n    void log(String message) { System.out.println(message); }\n\n    void greet(String name, int count) {\n        int total = 1 + 2;\n        String message = name + count;\n        System.out.println(message);\n        int doubled = total * 2;\n        System.out.println(\"value: \" + doubled);\n        int extra = doubled + 1;\n        int capped = LIMIT + 1;\n        int sum = add(1, 2);\n        log(\"hi\");\n        System.out.println(extra);\n    }\n}\n";
    let path = root.join("Refactor.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    assert_eq!(client.open(&uri, text), json!([]));

    let refactor_at = |client: &mut Client, byte: usize, kind: &str| -> Value {
        let pos = position_at_byte(text, byte);
        client.request(
            "textDocument/codeAction",
            json!({
                "textDocument": {"uri": uri},
                "range": {"start": pos, "end": pos},
                "context": {"diagnostics": [], "only": [kind]}
            }),
        )
    };
    let find_action = |actions: &Value, title: &str| -> Value {
        actions
            .as_array()
            .unwrap()
            .iter()
            .find(|action| action["title"] == title)
            .cloned()
            .unwrap_or_else(|| panic!("missing refactor action {title}: {actions}"))
    };

    // Extract variable from an expression selection.
    let expr_start = occurrence_byte_via_scan(text, "name + count", 0);
    let range = json!({
        "start": position_at_byte(text, expr_start),
        "end": position_at_byte(text, expr_start + "name + count".len())
    });
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": range,
            "context": {"diagnostics": [], "only": ["refactor.extract"]}
        }),
    );
    let action = find_action(&actions, "Extract variable 'extracted'");
    assert_eq!(action["kind"], "refactor.extract.variable");
    let edits = action["edit"]["changes"][&uri].as_array().unwrap();
    assert_eq!(edits.len(), 2, "{edits:?}");
    let insertion = edits
        .iter()
        .find(|edit| edit["range"]["start"] == edit["range"]["end"])
        .unwrap();
    assert_eq!(
        insertion["newText"],
        "        var extracted = name + count;\n"
    );
    assert_eq!(
        insertion["range"]["start"]["line"],
        position_of(text, "String message = name + count", 0)["line"]
    );
    let replacement = edits
        .iter()
        .find(|edit| edit["range"]["start"] != edit["range"]["end"])
        .unwrap();
    assert_eq!(replacement["newText"], "extracted");
    assert_eq!(replacement["range"]["start"], range["start"]);

    // Extract a string literal into a constant.
    let literal_start = occurrence_byte_via_scan(text, "\"value: \"", 0);
    let range = json!({
        "start": position_at_byte(text, literal_start),
        "end": position_at_byte(text, literal_start + "\"value: \"".len())
    });
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": range,
            "context": {"diagnostics": [], "only": ["refactor.extract"]}
        }),
    );
    let action = find_action(&actions, "Extract constant 'CONSTANT'");
    let edits = action["edit"]["changes"][&uri].as_array().unwrap();
    assert_eq!(edits.len(), 2, "{edits:?}");
    let insertion = edits
        .iter()
        .find(|edit| edit["range"]["start"] == edit["range"]["end"])
        .unwrap();
    assert_eq!(
        insertion["newText"],
        "    private static final String CONSTANT = \"value: \";\n"
    );
    assert_eq!(
        insertion["range"]["start"]["line"],
        position_of(text, "}\n", 3)["line"]
    );
    assert!(
        edits.iter().any(|edit| edit["newText"] == "CONSTANT"),
        "{edits:?}"
    );

    // Extract a statement into a helper method with used outer locals as params.
    let statement_start = occurrence_byte_via_scan(text, "System.out.println(message);", 0);
    let range = json!({
        "start": position_at_byte(text, statement_start),
        "end": position_at_byte(text, statement_start + "System.out.println(message);".len())
    });
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": range,
            "context": {"diagnostics": [], "only": ["refactor.extract"]}
        }),
    );
    let action = find_action(&actions, "Extract method 'extracted'");
    let edits = action["edit"]["changes"][&uri].as_array().unwrap();
    let insertion = edits
        .iter()
        .find(|edit| edit["range"]["start"] == edit["range"]["end"])
        .unwrap();
    let new_text = insertion["newText"].as_str().unwrap();
    assert!(
        new_text.contains("private void extracted(String message) {"),
        "{new_text}"
    );
    assert!(
        new_text.contains("        System.out.println(message);"),
        "{new_text}"
    );
    assert!(
        edits
            .iter()
            .any(|edit| edit["newText"] == "extracted(message);"),
        "{edits:?}"
    );

    // Inline a local variable into its single use, with precedence parentheses.
    let total_pos = position_at_byte(text, occurrence_byte_via_scan(text, "total", 0) + 1);
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": total_pos, "end": total_pos},
            "context": {"diagnostics": [], "only": ["refactor.inline"]}
        }),
    );
    let action = find_action(&actions, "Inline variable 'total'");
    assert_eq!(action["kind"], "refactor.inline");
    let edits = action["edit"]["changes"][&uri].as_array().unwrap();
    let removal = edits
        .iter()
        .find(|edit| edit["newText"] == "")
        .unwrap_or_else(|| panic!("no declaration removal edit: {edits:?}"));
    assert_eq!(
        removal["range"]["start"]["line"],
        position_of(text, "int total = 1 + 2;", 0)["line"]
    );
    let use_edit = edits
        .iter()
        .find(|edit| edit["newText"] == "(1 + 2)")
        .unwrap_or_else(|| panic!("no inlined use edit: {edits:?}"));
    assert_eq!(
        use_edit["range"]["start"]["line"],
        position_of(text, "int doubled = total * 2;", 0)["line"]
    );

    // Inline a private static final constant.
    let constant_pos = position_at_byte(text, occurrence_byte_via_scan(text, "LIMIT", 0) + 1);
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": constant_pos, "end": constant_pos},
            "context": {"diagnostics": [], "only": ["refactor.inline"]}
        }),
    );
    let action = find_action(&actions, "Inline constant 'LIMIT'");
    let edits = action["edit"]["changes"][&uri].as_array().unwrap();
    assert!(
        edits.iter().any(|edit| edit["newText"] == "(40 + 2)"),
        "{edits:?}"
    );
    assert!(
        edits.iter().any(|edit| edit["newText"] == ""
            && edit["range"]["start"]["line"]
                == position_of(text, "private static final int LIMIT", 0)["line"]),
        "{edits:?}"
    );

    // Inline a simple expression-returning method call.
    let add_call = occurrence_byte_via_scan(text, "add(1, 2)", 0);
    let actions = refactor_at(&mut client, add_call + 1, "refactor.inline");
    let action = find_action(&actions, "Inline method 'add'");
    let edit = &action["edit"]["changes"][&uri][0];
    assert_eq!(edit["newText"], "(1 + 2)");
    assert_eq!(
        edit["range"]["start"]["line"],
        position_of(text, "int sum = add(1, 2);", 0)["line"]
    );

    // Inline a single-statement void method into a statement call.
    let log_call = occurrence_byte_via_scan(text, "log(\"hi\")", 0);
    let actions = refactor_at(&mut client, log_call + 1, "refactor.inline");
    let action = find_action(&actions, "Inline method 'log'");
    let edit = &action["edit"]["changes"][&uri][0];
    assert_eq!(edit["newText"], "System.out.println(\"hi\")");
    assert_eq!(
        edit["range"]["start"]["line"],
        position_of(text, "log(\"hi\");", 0)["line"]
    );

    // Cursor on a usage does not offer inline for an unrelated declaration.
    let doubled_use = occurrence_byte_via_scan(text, "total * 2", 0) + 1;
    let actions = refactor_at(&mut client, doubled_use, "refactor.inline");
    assert!(
        !actions
            .as_array()
            .unwrap()
            .iter()
            .any(|action| action["title"] == "Inline variable 'total'"),
        "{actions}"
    );

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn diagnostics_for_unresolved_names_and_unqualified_methods() {
    let root = project_dir("unresolved-names");
    let path = root.join("Checks.java");
    let text = "package demo;\n\nimport static java.lang.Math.max;\n\nclass Parent {\n    int inherited = 1;\n    void helper() {}\n}\n\npublic class Checks extends Parent {\n    String field;\n\n    void run(int param) {\n        int local = field.length() + param + inherited;\n        helper();\n        int m = max(1, 2);\n        int bad = missingVariable;\n        missingVariable = 3;\n        missingCall();\n        useUnknown(missingArg);\n        System.out.println(local);\n    }\n\n    void useUnknown(int x) {}\n}\n";
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&uri, text);
    let items = diagnostics.as_array().unwrap();
    let unresolved: Vec<(String, String)> = items
        .iter()
        .filter(|item| {
            item["code"]
                .as_str()
                .is_some_and(|code| code.starts_with("unresolved-"))
        })
        .map(|item| {
            (
                item["code"].as_str().unwrap().to_owned(),
                item["message"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        unresolved
            .iter()
            .filter(|(code, message)| code == "unresolved-name"
                && message == "cannot find symbol: variable missingVariable")
            .count(),
        2,
        "{diagnostics}"
    );
    for expected in [
        ("unresolved-name", "cannot find symbol: variable missingArg"),
        (
            "unresolved-method",
            "cannot find symbol: method missingCall",
        ),
    ] {
        assert!(
            unresolved
                .iter()
                .any(|entry| entry.0 == expected.0 && entry.1 == expected.1),
            "missing diagnostic {expected:?}: {diagnostics}"
        );
    }
    assert!(
        !unresolved.iter().any(|(_, message)| {
            message.contains("'local'")
                || message.contains("'param'")
                || message.contains("'field'")
                || message.contains("'inherited'")
                || message.contains("'helper'")
                || message.contains("'max'")
                || message.contains("'System'")
                || message.contains("'useUnknown'")
        }),
        "false positive on resolved names/methods: {diagnostics}"
    );

    // Quick fix: create a missing method stub in the enclosing local type.
    let missing_call_pos = position_at_byte(
        text,
        occurrence_byte_via_scan(text, "missingCall();", 0) + 1,
    );
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": missing_call_pos, "end": missing_call_pos},
            "context": {"diagnostics": [], "only": ["quickfix"]}
        }),
    );
    let action = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["title"] == "Create method 'missingCall()' in 'Checks'")
        .unwrap_or_else(|| panic!("no create method action: {actions}"));
    let new_text = action["edit"]["changes"][&uri][0]["newText"]
        .as_str()
        .unwrap();
    assert!(
        new_text.contains("private void missingCall() {"),
        "{new_text}"
    );
    let closing_line = position_at_byte(text, text.rfind('}').unwrap())["line"]
        .as_u64()
        .unwrap();
    assert_eq!(
        action["edit"]["changes"][&uri][0]["range"]["start"]["line"],
        closing_line
    );

    // Open-world hierarchies never report unresolved names/methods.
    let open_world = "package demo;\n\npublic class Checks extends java.lang.Exception {\n    void run() {\n        int x = unknownField;\n        unknownField = 1;\n        missingExternalMethod();\n    }\n}\n";
    let diagnostics = client.change(&uri, 2, open_world);
    let unresolved: Vec<&str> = diagnostics
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["message"].as_str())
        .collect();
    assert_eq!(
        unresolved,
        vec![
            "cannot find symbol: variable unknownField",
            "cannot find symbol: method missingExternalMethod",
        ],
        "{diagnostics}"
    );

    // Pattern variables are conservatively not flagged as unresolved names.
    let pattern = "package demo;\n\npublic class Checks {\n    void run(Object o) {\n        if (o instanceof String text) {\n            int n = text.length();\n        }\n    }\n}\n";
    let diagnostics = client.change(&uri, 3, pattern);
    assert!(
        !diagnostics.as_array().unwrap().iter().any(|item| {
            item["code"]
                .as_str()
                .is_some_and(|code| code.starts_with("unresolved-"))
        }),
        "{diagnostics}"
    );

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn code_lens_reports_implementations_and_overrides() {
    let root = project_dir("code-lens");
    let base_path = root.join("Base.java");
    let base_text = "package demo;\n\npublic class Base {\n    public void greet(String name) {}\n    public static void util() {}\n}\n";
    std::fs::write(&base_path, base_text).unwrap();
    let greeter_path = root.join("Greeter.java");
    let greeter_text = "package demo;\n\npublic interface Greeter {\n    void hello();\n}\n";
    std::fs::write(&greeter_path, greeter_text).unwrap();
    let impl_path = root.join("Impl.java");
    let impl_text = "package demo;\n\npublic class Impl extends Base implements Greeter {\n    @Override\n    public void greet(String name) {}\n    public void hello() {}\n}\n";
    std::fs::write(&impl_path, impl_text).unwrap();

    let mut client = Client::start();
    client.initialize(&root);
    let base_uri = file_uri(&base_path);
    assert_eq!(client.open(&base_uri, base_text), json!([]));
    let lenses = client.request(
        "textDocument/codeLens",
        json!({"textDocument": {"uri": base_uri}}),
    );
    let items = lenses.as_array().unwrap();
    let titles: Vec<&str> = items
        .iter()
        .filter_map(|lens| lens["command"]["title"].as_str())
        .collect();
    assert!(titles.contains(&"1 implementation"), "{titles:?}");
    assert!(titles.contains(&"1 override"), "{titles:?}");
    assert!(titles.contains(&"1 reference"), "{titles:?}");
    let reference_lens = items
        .iter()
        .find(|lens| lens["command"]["title"] == "1 reference")
        .unwrap();
    let reference_locations = reference_lens["command"]["arguments"][2]
        .as_array()
        .unwrap();
    assert_eq!(reference_locations.len(), 1, "{reference_lens}");
    assert!(
        reference_locations[0]["uri"]
            .as_str()
            .unwrap()
            .ends_with("/Impl.java"),
        "{reference_lens}"
    );
    let implementation = items
        .iter()
        .find(|lens| lens["command"]["title"] == "1 implementation")
        .unwrap();
    assert_eq!(
        implementation["range"]["start"]["line"],
        position_of(base_text, "Base", 0)["line"]
    );
    let override_lens = items
        .iter()
        .find(|lens| lens["command"]["title"] == "1 override")
        .unwrap();
    assert_eq!(
        override_lens["range"]["start"]["line"],
        position_of(base_text, "greet", 0)["line"]
    );
    assert!(
        items
            .iter()
            .all(|lens| lens["command"]["command"] == "arro-jls.showReferences"),
        "{lenses}"
    );

    let greeter_uri = file_uri(&greeter_path);
    assert_eq!(client.open(&greeter_uri, greeter_text), json!([]));
    let lenses = client.request(
        "textDocument/codeLens",
        json!({"textDocument": {"uri": greeter_uri}}),
    );
    let titles: Vec<&str> = lenses
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|lens| lens["command"]["title"].as_str())
        .collect();
    assert!(titles.contains(&"1 implementation"), "{titles:?}");
    assert!(titles.contains(&"1 override"), "{titles:?}");

    client.close_document(&base_uri);
    client.close_document(&greeter_uri);
    client.shutdown();
}

#[test]
fn initialized_registers_file_watchers_when_supported() {
    let root = project_dir("watchers-register");
    let mut client = Client::start();
    let result = client.request(
        "initialize",
        json!({
            "rootUri": file_uri(&root),
            "capabilities": {
                "workspace": {
                    "didChangeWatchedFiles": {"dynamicRegistration": true},
                    "didChangeConfiguration": {"dynamicRegistration": true}
                }
            }
        }),
    );
    assert_eq!(result["capabilities"]["inlayHintProvider"], true);
    client.notify("initialized", json!({}));
    let register = client.recv();
    assert_eq!(
        register["method"], "client/registerCapability",
        "{register}"
    );
    assert_eq!(
        register["params"]["registrations"][0]["method"],
        "workspace/didChangeWatchedFiles"
    );
    let watchers = register["params"]["registrations"][0]["registerOptions"]["watchers"]
        .as_array()
        .unwrap();
    let globs: Vec<&str> = watchers
        .iter()
        .filter_map(|watcher| watcher["globPattern"].as_str())
        .collect();
    assert!(
        globs.iter().any(|glob| glob.contains("*.java")),
        "{globs:?}"
    );
    assert!(
        globs.iter().any(|glob| glob.contains("pom.xml")),
        "{globs:?}"
    );
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": register["id"],
        "result": null
    }));

    let path = root.join("A.java");
    let text = "package demo;\npublic class A {}\n";
    std::fs::write(&path, text).unwrap();
    let diagnostics = client.open(&file_uri(&path), text);
    assert_eq!(diagnostics, json!([]));
    client.close_document(&file_uri(&path));
    client.shutdown();
}

#[test]
fn did_change_configuration_toggles_code_lens_and_inlay_hints() {
    let root = project_dir("settings");
    let path = root.join("Child.java");
    let text = "package demo;\n\nclass Base {\n    void greet(String name) {}\n}\n\npublic class Child extends Base {\n    void run() {\n        greet(\"x\");\n    }\n}\n";
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    assert_eq!(client.open(&uri, text), json!([]));
    let _ = client.request("workspace/symbol", json!({"query": "Child"}));
    let lenses = client.request(
        "textDocument/codeLens",
        json!({"textDocument": {"uri": uri}}),
    );
    assert!(!lenses.as_array().unwrap().is_empty(), "{lenses}");
    let end = position_at_byte(text, text.len());
    let hints = client.request(
        "textDocument/inlayHint",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": {"line": 0, "character": 0}, "end": end}
        }),
    );
    assert!(!hints.as_array().unwrap().is_empty(), "{hints}");

    client.notify(
        "workspace/didChangeConfiguration",
        json!({
            "settings": {
                "arro": {
                    "codeLens": false,
                    "inlayHints": {"enabled": false},
                    "unresolvedDiagnostics": false
                }
            }
        }),
    );
    let notification = client.recv();
    assert_eq!(notification["method"], "textDocument/publishDiagnostics");
    let lenses = client.request(
        "textDocument/codeLens",
        json!({"textDocument": {"uri": uri}}),
    );
    assert_eq!(lenses, json!([]));
    let hints = client.request(
        "textDocument/inlayHint",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": {"line": 0, "character": 0}, "end": end}
        }),
    );
    assert_eq!(hints, json!([]));

    client.notify(
        "workspace/didChangeConfiguration",
        json!({"settings": {"arro": {"codeLens": true, "inlayHints": true}}}),
    );
    let notification = client.recv();
    assert_eq!(notification["method"], "textDocument/publishDiagnostics");
    let lenses = client.request(
        "textDocument/codeLens",
        json!({"textDocument": {"uri": uri}}),
    );
    assert!(!lenses.as_array().unwrap().is_empty(), "{lenses}");
    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn watched_metadata_changes_trigger_workspace_rescan() {
    let root = project_dir("watcher-metadata");
    let a_path = root.join("A.java");
    std::fs::write(&a_path, "package demo;\nclass Alpha {}\n").unwrap();
    let mut client = Client::start();
    client.initialize(&root);
    let symbols = client.request("workspace/symbol", json!({"query": "Alpha"}));
    assert!(
        symbols
            .as_array()
            .unwrap()
            .iter()
            .any(|symbol| symbol["name"] == "Alpha"),
        "{symbols}"
    );

    let b_path = root.join("B.java");
    std::fs::write(&b_path, "package demo;\nclass Beta {}\n").unwrap();
    let pom = root.join("pom.xml");
    std::fs::write(&pom, "<project></project>").unwrap();
    client.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes": [{"uri": file_uri(&pom), "type": 1}]}),
    );
    let symbols = client.request("workspace/symbol", json!({"query": "Beta"}));
    assert!(
        symbols
            .as_array()
            .unwrap()
            .iter()
            .any(|symbol| symbol["name"] == "Beta"),
        "metadata event should invalidate and rescan workspace: {symbols}"
    );
    client.shutdown();
}

#[test]
fn diagnostics_for_definite_assignment_of_locals() {
    let root = project_dir("definite-assignment");
    let path = root.join("Init.java");
    let text = "package demo;\n\npublic class Init {\n    void run(boolean flag) {\n        int missing;\n        System.out.println(missing);\n        int ok;\n        ok = 1;\n        System.out.println(ok);\n        int chain;\n        chain = ok;\n        int used = chain;\n        int compound;\n        compound += 1;\n        int branch;\n        if (flag) {\n            branch = 1;\n        }\n        System.out.println(branch);\n        int both;\n        if (flag) {\n            both = 1;\n        } else {\n            both = 2;\n        }\n        System.out.println(both);\n        int loopValue;\n        while (flag) {\n            loopValue = 1;\n        }\n        System.out.println(loopValue);\n        int infinite;\n        while (true) {\n            infinite = 1;\n            break;\n        }\n        System.out.println(infinite);\n        int ternaryOk;\n        int t1 = flag ? (ternaryOk = 1) : (ternaryOk = 2);\n        System.out.println(ternaryOk + t1);\n        int ternaryBad;\n        int t2 = flag ? (ternaryBad = 1) : 0;\n        System.out.println(ternaryBad + t2);\n    }\n}\n";
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&uri, text);
    let items = diagnostics.as_array().unwrap();
    let messages: Vec<&str> = items
        .iter()
        .filter_map(|item| item["message"].as_str())
        .collect();
    assert!(
        messages.contains(&"variable 'missing' might not have been initialized"),
        "{diagnostics}"
    );
    assert!(
        messages.contains(&"variable 'compound' might not have been initialized"),
        "{diagnostics}"
    );
    assert!(
        messages.contains(&"variable 'branch' might not have been initialized"),
        "{diagnostics}"
    );
    assert!(
        messages.contains(&"variable 'loopValue' might not have been initialized"),
        "{diagnostics}"
    );
    assert!(
        messages.contains(&"variable 'ternaryBad' might not have been initialized"),
        "{diagnostics}"
    );
    assert_eq!(messages.len(), 5, "{diagnostics}");
    let missing_line = position_of(text, "System.out.println(missing)", 0)["line"]
        .as_u64()
        .unwrap();
    let missing_diag = items
        .iter()
        .find(|item| item["message"] == "variable 'missing' might not have been initialized")
        .unwrap();
    assert_eq!(missing_diag["range"]["start"]["line"], missing_line);
    assert_eq!(missing_diag["code"], "not-initialized");

    let missing_read = occurrence_byte_via_scan(text, "System.out.println(missing)", 0)
        + "System.out.println".len()
        + 1;
    let position = position_at_byte(text, missing_read);
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": position, "end": position},
            "context": {"diagnostics": [], "only": ["quickfix"]}
        }),
    );
    let action = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["title"] == "Initialize 'missing' to '0'")
        .unwrap_or_else(|| panic!("no initialize quickfix: {actions}"));
    let edit = &action["edit"]["changes"][&uri][0];
    assert_eq!(edit["newText"], " = 0");
    assert_eq!(
        edit["range"]["start"]["line"],
        position_of(text, "int missing;", 0)["line"]
    );

    let fixed = text
        .replace("int missing;", "int missing = 0;")
        .replace("int compound;", "int compound = 0;")
        .replace("int branch;", "int branch = 0;")
        .replace("int loopValue;", "int loopValue = 0;")
        .replace("int ternaryBad;", "int ternaryBad = 0;");
    let diagnostics = client.change(&uri, 2, &fixed);
    assert_eq!(diagnostics, json!([]));
    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn diagnostics_for_unhandled_checked_exceptions() {
    let root = project_dir("checked-exceptions");
    let path = root.join("Checked.java");
    let text = "package demo;\n\nclass LocalChecked extends Exception {}\nclass LocalUnchecked extends RuntimeException {}\n\npublic class Checked {\n    void missing() {\n        throw new LocalChecked();\n    }\n\n    void declared() throws LocalChecked {\n        throw new LocalChecked();\n    }\n\n    void declaredSuper() throws Exception {\n        throw new LocalChecked();\n    }\n\n    void unchecked() {\n        throw new LocalUnchecked();\n    }\n\n    void caught() {\n        try {\n            throw new LocalChecked();\n        } catch (LocalChecked error) {\n        }\n    }\n\n    void risky() throws LocalChecked {\n        throw new LocalChecked();\n    }\n\n    void caller() {\n        risky();\n    }\n\n    void callerDeclared() throws LocalChecked {\n        risky();\n    }\n\n    void callerCaught() {\n        try {\n            risky();\n        } catch (LocalChecked error) {\n        }\n    }\n}\n\nclass BaseChecked {\n    void work() throws LocalChecked {}\n}\n\nclass DerivedBad extends BaseChecked {\n    @Override\n    void work() throws Exception {}\n}\n\nclass DerivedGood extends BaseChecked {\n    @Override\n    void work() throws LocalChecked {}\n}\n\nclass DerivedNone extends BaseChecked {\n    @Override\n    void work() {}\n}\n\nclass DerivedUnchecked extends BaseChecked {\n    @Override\n    void work() throws IllegalStateException {}\n}\n";
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&uri, text);
    let items = diagnostics.as_array().unwrap();
    let messages: Vec<&str> = items
        .iter()
        .filter_map(|item| item["message"].as_str())
        .collect();
    assert_eq!(
        messages,
        vec![
            "unreported exception LocalChecked; must be caught or declared to be thrown",
            "unreported exception LocalChecked; must be caught or declared to be thrown",
            "overridden method does not throw Exception"
        ],
        "{diagnostics}"
    );
    let line = position_of(text, "throw new LocalChecked();", 0)["line"]
        .as_u64()
        .unwrap();
    assert_eq!(items[0]["range"]["start"]["line"], line);
    assert_eq!(items[0]["code"], "checked-exception");

    let throw_pos = position_at_byte(
        text,
        occurrence_byte_via_scan(text, "throw new LocalChecked();", 0) + 1,
    );
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": throw_pos, "end": throw_pos},
            "context": {"diagnostics": [], "only": ["quickfix"]}
        }),
    );
    let action = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["title"] == "Add 'throws LocalChecked' to 'missing'")
        .unwrap_or_else(|| panic!("no add throws quickfix: {actions}"));
    let edit = &action["edit"]["changes"][&uri][0];
    assert_eq!(edit["newText"], " throws LocalChecked");
    assert_eq!(
        edit["range"]["start"]["line"],
        position_of(text, "void missing()", 0)["line"]
    );

    let call_pos = position_at_byte(text, occurrence_byte_via_scan(text, "risky();", 0) + 1);
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": call_pos, "end": call_pos},
            "context": {"diagnostics": [], "only": ["quickfix"]}
        }),
    );
    let action = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["title"] == "Add 'throws LocalChecked' to 'caller'")
        .unwrap_or_else(|| panic!("no caller add throws quickfix: {actions}"));
    assert_eq!(
        action["edit"]["changes"][&uri][0]["newText"],
        " throws LocalChecked"
    );

    let fixed = text
        .replace(
            "    void missing() {\n        throw new LocalChecked();\n    }",
            "    void missing() throws LocalChecked {\n        throw new LocalChecked();\n    }",
        )
        .replace(
            "    void caller() {\n",
            "    void caller() throws LocalChecked {\n",
        )
        .replace(
            "    void work() throws Exception {}",
            "    void work() throws LocalChecked {}",
        );
    let diagnostics = client.change(&uri, 2, &fixed);
    assert_eq!(diagnostics, json!([]));
    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn structured_type_engine_diagnostics_and_checked_exception_quickfix() {
    let root = project_dir("structured-engine-diagnostics");
    let path = root.join("Sample.java");
    let text = "package demo;\nimport java.io.*;\nclass Sample {\n    void f(java.util.List<String> list) {\n        list.missing();\n        int x = 1;\n        x += \"a\";\n    }\n\n    void read() {\n        new FileReader(\"x\");\n    }\n}\n";
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    let _ = client.open(&uri, text);
    let _ = client.request(
        "workspace/symbol",
        json!({"query": "__structured_engine_probe__"}),
    );
    let diagnostics = client.change(&uri, 2, text);
    let messages: Vec<&str> = diagnostics
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["message"].as_str())
        .collect();
    assert!(
        messages
            .iter()
            .any(|message| message.contains("cannot find symbol: method missing")),
        "{messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message.contains("bad operand types for compound assignment")),
        "{messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message.starts_with("unreported exception ")),
        "{messages:?}"
    );

    let call_pos = position_at_byte(
        text,
        occurrence_byte_via_scan(text, "new FileReader", 0) + "new ".len() + 1,
    );
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": call_pos, "end": call_pos},
            "context": {"diagnostics": [], "only": ["quickfix"]}
        }),
    );
    let actions = actions.as_array().unwrap();
    assert!(
        actions.iter().any(|action| {
            action["title"].as_str().is_some_and(|title| {
                title.starts_with("Add 'throws ") && title.ends_with("to 'read'")
            })
        }),
        "{actions:?}"
    );
    assert!(
        actions.iter().any(|action| action["title"]
            .as_str()
            .is_some_and(|title| title.starts_with("Surround with try/catch"))),
        "{actions:?}"
    );
    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn definite_assignment_switch_finally_finals_and_records() {
    let root = project_dir("definite-assignment-extended");
    let path = root.join("Extended.java");
    let text = "package demo;\n\npublic class Extended {\n    final int blank;\n    Extended() {\n    }\n\n    void f(int n, boolean b) {\n        int x;\n        switch (n) {\n            case 1 -> x = 1;\n            default -> x = 2;\n        }\n        System.out.println(x);\n        int y;\n        switch (n) {\n            case 1 -> y = 1;\n            case 2 -> y = 2;\n        }\n        System.out.println(y);\n        label: {\n            try {\n                break label;\n            } finally {\n                x = 3;\n            }\n        }\n        System.out.println(x);\n        final int z;\n        while (b) {\n            z = 1;\n        }\n    }\n\n    void assignInterfaceField() {\n        Holder.VALUE = 2;\n    }\n}\n\ninterface Holder {\n    int VALUE = 1;\n}\n\nrecord Point(int x, int y) {\n    Point {\n        System.out.println(x + y);\n    }\n}\n";
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&uri, text);
    let items = diagnostics.as_array().unwrap();
    let messages: Vec<&str> = items
        .iter()
        .filter_map(|item| item["message"].as_str())
        .collect();
    let codes: Vec<&str> = items
        .iter()
        .filter_map(|item| item["code"].as_str())
        .collect();
    assert!(
        messages.contains(&"variable blank might not have been initialized")
            || messages
                .iter()
                .any(|m| m.contains("blank") && m.contains("might not have been initialized")),
        "{diagnostics}"
    );
    assert!(
        messages
            .iter()
            .any(|m| m.contains("'y'") && m.contains("might not have been initialized")),
        "{diagnostics}"
    );
    assert!(
        messages
            .iter()
            .any(|m| m.contains("might be assigned in loop") && m.contains('z')),
        "{diagnostics}"
    );
    assert!(
        messages
            .iter()
            .any(|m| m.contains("cannot assign a value to final variable VALUE")),
        "{diagnostics}"
    );
    assert!(codes.contains(&"not-initialized"), "{diagnostics}");
    assert!(codes.contains(&"assign-final"), "{diagnostics}");
    // The finally assignment makes x definitely assigned after the labelled block.
    assert!(
        !messages
            .iter()
            .any(|m| m.contains("'x'") && m.contains("might not have been initialized")),
        "{diagnostics}"
    );
    // Compact record constructor is valid.
    assert!(
        !messages
            .iter()
            .any(|m| m.contains("x") && m.contains("final variable x")),
        "{diagnostics}"
    );
    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn completion_offers_only_accessible_members_and_orders_deprecated_last() {
    let root = project_dir("completion-access");
    let pet_path = root.join("model").join("Pet.java");
    std::fs::create_dir_all(pet_path.parent().unwrap()).unwrap();
    let pet_text = r#"package model;
public class Pet {
    private String birthDate;
    private String name;
    int visits;
    protected String type;
    public String getName() { return name; }
    @Deprecated public void oldMethod() {}
    public void newMethod() {}
}
"#;
    std::fs::write(&pet_path, pet_text).unwrap();
    let use_path = root.join("app").join("Use.java");
    std::fs::create_dir_all(use_path.parent().unwrap()).unwrap();
    let use_text = r#"package app;
import java.util.List;
import model.Pet;
public class Use {
    Pet pet;
    List<String> names;
    void f() {
        pet.
        names.
    }
}
"#;
    std::fs::write(&use_path, use_text).unwrap();
    let pet_uri = file_uri(&pet_path);
    let use_uri = file_uri(&use_path);
    let mut client = Client::start();
    client.initialize(&root);
    let _ = client.open(&pet_uri, pet_text);
    let _ = client.open(&use_uri, use_text);

    let cursor = position_after(use_text, "        pet.", 0);
    let completion = client.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": use_uri}, "position": cursor}),
    );
    let labels = labels(&completion);
    for inaccessible in ["birthDate", "visits", "type"] {
        assert!(
            !labels.contains(&inaccessible.to_owned()),
            "inaccessible member {inaccessible} offered: {labels:?}"
        );
    }
    assert!(labels.contains(&"getName".to_owned()), "{labels:?}");
    let get_name = labels.iter().position(|label| label == "getName").unwrap();
    let new_method = labels
        .iter()
        .position(|label| label == "newMethod")
        .unwrap();
    let old_method = labels
        .iter()
        .position(|label| label == "oldMethod")
        .unwrap();
    let to_string = labels.iter().position(|label| label == "toString").unwrap();
    assert!(
        get_name < new_method && new_method < old_method,
        "{labels:?}"
    );
    assert!(
        old_method < to_string,
        "Object members must be last: {labels:?}"
    );

    let cursor = position_after(use_text, "        names.", 0);
    let completion = client.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": use_uri}, "position": cursor}),
    );
    let items = completion["items"].as_array().unwrap();
    let add = items
        .iter()
        .find(|item| item["label"] == "add")
        .expect("List.add completion");
    let detail = add["detail"].as_str().unwrap_or("");
    assert!(
        detail.contains("String e") && !detail.contains("arg0"),
        "JDK parameter name should come from sources: {detail}"
    );

    client.close_document(&pet_uri);
    client.close_document(&use_uri);
    client.shutdown();
}

#[test]
fn generic_target_typing_and_intersection_lub_have_no_false_errors() {
    let root = project_dir("generic-target-lub");
    let uri = format!("{}/src/demo/Targets.java", file_uri(&root));
    let text = r#"package demo;
import java.util.*;
import java.util.function.Predicate;
class TargetInference {
    private static <T> void assertNextPermutation(List<T> expected, Iterator<List<T>> permutations) {}
    void f(Iterator<List<Integer>> permutations) {
        assertNextPermutation(new ArrayList<>(), permutations);
        assertNextPermutation(Collections.emptyList(), permutations);
    }
}
interface X {}
interface Y {}
class AImpl implements X, Y {}
class BImpl implements X, Y {}
class Fluent<E> {
    Fluent<E> filter(Predicate<? super E> predicate) { return this; }
    static <T> Fluent<T> concat(Iterable<? extends T> a, Iterable<? extends T> b) { return null; }
}
class FuzzyIntersection {
    void f(Iterable<AImpl> a, Iterable<BImpl> b, Predicate<X> px, Predicate<Y> py) {
        Fluent<?> unused = Fluent.concat(a, b).filter(px).filter(py);
    }
}
class CustomArraySet<E> extends AbstractSet<E> {
    public Iterator<E> iterator() { return null; }
    public int size() { return 0; }
}
abstract class CustomImmutableSet<E> extends AbstractCollection<E> implements Set<E> {}
class FirstNonNull {
    static <T> T firstNonNull(T first, T second) { return first; }
    Set<String> f(CustomArraySet<String> a, CustomImmutableSet<String> b) {
        return firstNonNull(a, b);
    }
}
"#;
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&uri, text);
    assert_eq!(diagnostics, json!([]));
    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn nested_workspace_class_inherits_enclosing_type_variables() {
    let root = project_dir("nested-outer-vars");
    let base_dir = root.join("demo");
    std::fs::create_dir_all(&base_dir).unwrap();
    let base_text = r#"package demo;
import java.util.AbstractMap;
import java.util.Map;
import java.util.Set;
class GenericTable<R, C, V> {
    class RowMap extends AbstractMap<R, Map<C, V>> {
        @Override
        public Set<Entry<R, Map<C, V>>> entrySet() {
            return null;
        }
    }
}
"#;
    let child_text = r#"package demo;
import java.util.Map;
import java.util.Set;
interface MapLike<K, V> {
    V put(K key, V value);
    Set<Map.Entry<K, V>> entrySet();
}
interface SortedLike<K, V> extends MapLike<K, V> {
    K firstKey();
}
class SortedTable<R, C, V> extends GenericTable<R, C, V> {
    private final class RowSortedMap extends RowMap implements SortedLike<R, Map<C, V>> {
        @Override
        public Set<Map.Entry<R, Map<C, V>>> entrySet() {
            return null;
        }
        @Override
        public R firstKey() {
            return null;
        }
    }
}
"#;
    let base_path = base_dir.join("Base.java");
    std::fs::write(&base_path, base_text).unwrap();
    let child_path = base_dir.join("Child.java");
    std::fs::write(&child_path, child_text).unwrap();
    let child_uri = file_uri(&child_path);
    let mut client = Client::start();
    client.initialize(&root);
    client.request("workspace/symbol", json!({"query": "__scan_probe__"}));
    assert_eq!(client.open(&child_uri, child_text), json!([]));
    client.close_document(&child_uri);
    client.shutdown();
}

#[test]
fn inherited_nested_types_shadow_same_named_outer_types() {
    let root = project_dir("nested-shadow");
    let uri = format!("{}/src/demo/Nested.java", file_uri(&root));
    let text = r#"package demo;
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
        void use() { keys.add(); }
    }
}
interface NestedSource { class Item<A, B> {} }
class PrivateNestedBase implements NestedSource {
    private static class Item<A, B> {}
}
class OuterItem {
    static class Item<T> {}
    static class Sub extends PrivateNestedBase { Item<String> value; }
}
interface SplSource {
    interface OfPrimitive<A, B, C> extends SplSource {}
    interface OfInt extends OfPrimitive<Integer, Integer, OfInt> {}
}
class HeaderNested {
    static abstract class OfPrimitive<T_CONS, T_SPLITR extends SplSource.OfPrimitive<Integer, T_CONS, T_SPLITR>>
            implements SplSource.OfPrimitive<Integer, T_CONS, T_SPLITR> {}
    static class OfInt extends OfPrimitive<Integer, SplSource.OfInt>
            implements SplSource.OfInt {}
}
"#;
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&uri, text);
    assert_eq!(diagnostics, json!([]));
    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn workspace_java_lang_types_are_not_reported_unresolved() {
    let root = project_dir("workspace-java-lang");
    let lang_dir = root.join("java").join("lang");
    std::fs::create_dir_all(&lang_dir).unwrap();
    let lang_path = lang_dir.join("WorkspaceLangType.java");
    let lang_text = r#"package java.lang;
public interface WorkspaceLangType {}
"#;
    std::fs::write(&lang_path, lang_text).unwrap();
    let use_dir = root.join("demo");
    std::fs::create_dir_all(&use_dir).unwrap();
    let use_path = use_dir.join("UseLang.java");
    let use_text = r#"package demo;
public class UseLang {
    WorkspaceLangType value;
}
"#;
    std::fs::write(&use_path, use_text).unwrap();
    let use_uri = file_uri(&use_path);
    let mut client = Client::start();
    client.initialize(&root);
    client.request("workspace/symbol", json!({"query": "__scan_probe__"}));
    let diagnostics = client.open(&use_uri, use_text);
    assert_eq!(diagnostics, json!([]));
    client.close_document(&use_uri);
    client.shutdown();
}

#[test]
fn formatting_uses_client_and_project_options_and_only_changes_whitespace() {
    let root = project_dir("formatting-options");
    std::fs::create_dir_all(root.join(".idea/codeStyles")).unwrap();
    std::fs::write(
        root.join(".idea/codeStyles/Project.xml"),
        r#"<code_scheme name="Project">
  <option name="RIGHT_MARGIN" value="100" />
  <codeStyleSettings language="JAVA">
    <option name="INDENT_SIZE" value="2" />
    <option name="CONTINUATION_INDENT_SIZE" value="4" />
    <option name="TAB_SIZE" value="2" />
    <option name="USE_TAB_CHARACTER" value="true" />
  </codeStyleSettings>
</code_scheme>
"#,
    )
    .unwrap();
    let path = root.join("Formatting.java");
    let text = "package demo;\nclass Formatting {\nvoid f(int a,int b) {\nint x=a+b;\nSystem.out.println(x);\n}\n}\n";
    let uri = file_uri(&path);
    std::fs::write(&path, text).unwrap();
    let mut client = Client::start();
    client.initialize(&root);
    client.open(&uri, text);
    let edits = client.request(
        "textDocument/formatting",
        json!({"textDocument": {"uri": uri}, "options": {"tabSize": 2, "insertSpaces": false}}),
    );
    let edits = edits.as_array().unwrap();
    assert_eq!(edits.len(), 1, "{edits:?}");
    let formatted = edits[0]["newText"].as_str().unwrap().to_owned();
    assert!(
        formatted.contains("\tvoid f(int a, int b) {"),
        "{formatted}"
    );
    assert!(formatted.contains("\t\tint x = a + b;"), "{formatted}");
    let strip = |value: &str| {
        value
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect::<String>()
    };
    assert_eq!(strip(&formatted), strip(text));
    // Second formatting request changes nothing (idempotent).
    client.notify(
        "textDocument/didChange",
        json!({
            "textDocument": {"uri": uri, "version": 2},
            "contentChanges": [{"text": formatted}]
        }),
    );
    let _ = client.recv_diagnostics(&uri, Some(2));
    let again = client.request(
        "textDocument/formatting",
        json!({"textDocument": {"uri": uri}, "options": {"tabSize": 2, "insertSpaces": false}}),
    );
    assert_eq!(again, json!([]), "{again}");
    // Range formatting of one line keeps the rest of the file untouched.
    let range = client.request(
        "textDocument/rangeFormatting",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": {"line": 3, "character": 0}, "end": {"line": 3, "character": 17}},
            "options": {"tabSize": 2, "insertSpaces": false}
        }),
    );
    assert!(range.is_array(), "{range}");
    // On-type formatting answers edits for the current line.
    let on_type = client.request(
        "textDocument/onTypeFormatting",
        json!({
            "textDocument": {"uri": uri},
            "position": {"line": 3, "character": 16},
            "ch": "}",
            "options": {"tabSize": 2, "insertSpaces": false}
        }),
    );
    assert!(on_type.is_array(), "{on_type}");
    client.shutdown();
}

#[test]
fn hover_is_not_blocked_by_the_background_pass() {
    let root = project_dir("background-responsiveness");
    let main_path = root.join("Main.java");
    let main_text = "package demo;
class Main { int value() { return 1; } }
";
    std::fs::write(&main_path, main_text).unwrap();
    let mut heavy = String::from(
        "package demo;
class Heavy {
",
    );
    for index in 0..2000 {
        heavy.push_str(&format!(
            "    int method{index}() {{ var list = new java.util.ArrayList<String>(); list.add(\"x\"); for (var item : list) {{ if (item.isEmpty()) return {index}; }} return list.size(); }}
"
        ));
    }
    heavy.push_str(
        "}
",
    );
    std::fs::write(root.join("Heavy.java"), heavy).unwrap();
    let bad_path = root.join("ZZBad.java");
    std::fs::write(
        &bad_path,
        "package demo;
class ZZBad { void f( {
}
",
    )
    .unwrap();
    let bad_uri = file_uri(&bad_path);
    let main_uri = file_uri(&main_path);
    let mut client = Client::start();
    client.initialize(&root);
    client.open(&main_uri, main_text);
    // Waiting for a workspace request makes sure the scan finished and the
    // background full-diagnostics job has been queued.
    client.request("workspace/symbol", json!({"query": "__background_probe__"}));
    std::thread::sleep(std::time::Duration::from_millis(10));
    let mut slowest = std::time::Duration::ZERO;
    for _ in 0..8 {
        let started = std::time::Instant::now();
        let hover = client.request(
            "textDocument/hover",
            json!({
                "textDocument": {"uri": main_uri},
                "position": {"line": 1, "character": 19}
            }),
        );
        slowest = slowest.max(started.elapsed());
        assert!(hover.is_object(), "{hover}");
    }
    assert!(
        slowest < std::time::Duration::from_millis(250),
        "hover waited {slowest:?} for the background pass"
    );
    // The bad closed file is queued after the heavy one, so its publication
    // proves the background pass ran to completion during the hover requests.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let mut published = false;
    while std::time::Instant::now() < deadline && !published {
        let (_, notifications) =
            client.request_collect("workspace/symbol", json!({"query": "__background_probe__"}));
        for message in notifications {
            if message["method"] == "textDocument/publishDiagnostics"
                && message["params"]["uri"] == bad_uri
                && message["params"]["diagnostics"]
                    .as_array()
                    .is_some_and(|items| !items.is_empty())
            {
                published = true;
            }
        }
        if !published {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    assert!(published, "background diagnostics did not complete");
    client.close_document(&main_uri);
    client.shutdown();
}

#[test]
fn closed_files_get_background_diagnostics_and_clear_after_a_fix() {
    let root = project_dir("background-diagnostics");
    let bad_path = root.join("Bad.java");
    let good_path = root.join("Good.java");
    let bad_text = "package demo;\nclass Bad {\n    void f( {\n}\n";
    let good_text = "package demo;\nclass Good {\n    int value() { return 1; }\n}\n";
    std::fs::write(&bad_path, bad_text).unwrap();
    std::fs::write(&good_path, good_text).unwrap();
    let bad_uri = file_uri(&bad_path);
    let good_uri = file_uri(&good_path);
    let mut client = Client::start();
    client.initialize(&root);
    let mut bad_diagnostics = None;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while std::time::Instant::now() < deadline && bad_diagnostics.is_none() {
        let (_, notifications) =
            client.request_collect("workspace/symbol", json!({"query": "__background_probe__"}));
        for message in notifications {
            if message["method"] == "textDocument/publishDiagnostics"
                && message["params"]["uri"] == bad_uri
                && message["params"]["diagnostics"]
                    .as_array()
                    .is_some_and(|items| !items.is_empty())
            {
                bad_diagnostics = Some(message["params"]["diagnostics"].clone());
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        bad_diagnostics.is_some(),
        "closed file diagnostics did not arrive"
    );
    // Fix the file on disk and tell the server through watched files.
    let fixed = "package demo;\nclass Bad {\n    void f() {}\n}\n";
    std::fs::write(&bad_path, fixed).unwrap();
    client.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes": [{"uri": bad_uri, "type": 2}]}),
    );
    let mut cleared = false;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while std::time::Instant::now() < deadline && !cleared {
        let (_, notifications) =
            client.request_collect("workspace/symbol", json!({"query": "__background_probe__"}));
        for message in notifications {
            if message["method"] == "textDocument/publishDiagnostics"
                && message["params"]["uri"] == bad_uri
                && message["params"]["diagnostics"] == json!([])
            {
                cleared = true;
            }
            assert!(
                !(message["method"] == "textDocument/publishDiagnostics"
                    && message["params"]["uri"] == good_uri
                    && message["params"]["diagnostics"]
                        .as_array()
                        .is_some_and(|items| !items.is_empty())),
                "a clean closed file must not get diagnostics: {message}"
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        cleared,
        "the fixed closed file did not clear its diagnostics"
    );
    client.shutdown();
}

#[test]
fn postfix_completion_settings_and_organize_imports_follow_plain_settings() {
    let root = project_dir("parity-settings");
    let path = root.join("Demo.java");
    let source = "package demo;\n\nimport java.util.List;\nimport java.util.Map;\nimport java.util.Set;\n\nclass Demo {\n    Map<String, String> map;\n    Set<String> set;\n    void run(List<String> names, int count, boolean flag) {\n        names.foo();\n    }\n}\n";
    std::fs::write(&path, source).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    let _ = client.request(
        "initialize",
        json!({
            "rootUri": file_uri(&root),
            "capabilities": {},
            "initializationOptions": {
                "java": {
                    "completion": {
                        "filteredTypes": ["java.awt.*"],
                        "postfix": {"enabled": true},
                        "importOrder": ["java.util", "com"]
                    }
                },
                "importOnDemandThreshold": 3,
                "inspections": {
                    "org.eclipse.jdt.core.compiler.problem.unusedImport": "ignore"
                }
            }
        }),
    );
    client.notify("initialized", json!({}));
    client.wait_index_ready();
    let diagnostics = client.open(&uri, source);
    assert_eq!(diagnostics.as_array().unwrap().len(), 1, "{diagnostics}");
    assert_eq!(diagnostics[0]["code"], "unresolved-method");
    assert_eq!(diagnostics[0]["message"], "cannot find symbol: method foo");

    let dot = position_at_byte(source, source.find("names.").unwrap() + 6);
    let completion = client.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uri}, "position": dot, "context": {"triggerKind": 2, "triggerCharacter": "."}}),
    );
    let items = completion["items"].as_array().unwrap();
    let postfix = |key: &str| {
        items
            .iter()
            .find(|item| item["label"] == key && item["kind"] == 15)
    };
    let for_item = postfix("for").expect("names.for postfix item");
    assert_eq!(for_item["filterText"], "names.for");
    assert_eq!(for_item["insertTextFormat"], 2);
    assert!(
        for_item["textEdit"]["newText"]
            .as_str()
            .is_some_and(|text| text.starts_with("for (var ${1:item} : names)")),
        "{for_item}"
    );
    assert!(postfix("var").is_some());
    assert!(postfix("stream").is_some());
    assert!(postfix("fori").is_none(), "a List is not a number");
    assert!(
        !items.iter().any(|item| item["label"] == "Color"),
        "filteredTypes removes java.awt.*"
    );
    let type_pos = position_at_byte(source, source.find("        names.foo").unwrap() + 8);
    let type_completion = client.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uri}, "position": type_pos}),
    );
    let type_items = type_completion["items"].as_array().unwrap();
    let list_item = type_items
        .iter()
        .find(|item| item["label"] == "List")
        .expect("List type item");
    assert!(
        list_item["sortText"]
            .as_str()
            .is_some_and(|sort| sort.starts_with("300")),
        "{list_item}"
    );

    // The three java.util imports collapse to an on-demand import.
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}},
            "context": {"diagnostics": []}
        }),
    );
    let organize = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["kind"] == "source.organizeImports")
        .expect("organize imports action");
    let edits = &organize["edit"]["changes"][uri.as_str()];
    let new_text = edits[0]["newText"].as_str().unwrap();
    assert!(new_text.contains("import java.util.*;"), "{new_text}");
    assert!(!new_text.contains("import java.util.List;"), "{new_text}");
    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn inspections_report_warnings_and_can_be_disabled() {
    let root = project_dir("inspections");
    let path = root.join("Demo.java");
    let uri = file_uri(&path);
    let source = "package demo;\n\nimport java.util.List;\n\nclass Box<T> {}\n\nclass Demo implements java.io.Serializable {\n    @Deprecated\n    void old() {}\n\n    void run(List rawList, Box rawBox, int p) {\n        rawList.size();\n        p = 2;\n        old();\n        if (p > 0) { return; } else { p++; }\n        ;;\n        switch (p) { case 1: p++; case 2: break; default: break; }\n        try { p++; } catch (RuntimeException e) {} catch (Exception e2) {}\n        Object o = null;\n        o.toString();\n        new Object();\n        String a = \"x\";\n        if (a != null) { a.length(); }\n    }\n\n    public String toString() { return \"demo\"; }\n}\n";
    let mut client = Client::start();
    let enabled = [
        "rawTypeReference",
        "parameterAssignment",
        "deprecation",
        "missingOverrideAnnotation",
        "unnecessaryElse",
        "unnecessarySemicolon",
        "fallthroughCase",
        "hiddenCatchBlock",
        "nullReference",
        "unusedObjectAllocation",
        "redundantNullCheck",
        "missingSerialVersion",
        "unusedParameter",
        "unusedTypeParameter",
        "noEffectAssignment",
        "indirectStaticAccess",
        "uncheckedTypeOperation",
        "unnecessaryCast",
        "unusedLabel",
    ];
    let settings: serde_json::Map<String, Value> = enabled
        .iter()
        .map(|key| ((*key).to_owned(), json!("warning")))
        .collect();
    let result = client.request(
        "initialize",
        json!({
            "rootUri": file_uri(&root),
            "capabilities": {},
            "initializationOptions": {"inspections": settings}
        }),
    );
    assert_eq!(result["capabilities"]["definitionProvider"], true);
    client.notify("initialized", json!({}));
    client.wait_index_ready();
    let diagnostics = client.open(&uri, source);
    let items = diagnostics.as_array().unwrap();
    for item in items {
        assert_ne!(item["severity"], 1, "inspections are warnings: {item}");
    }
    let codes: Vec<&str> = items
        .iter()
        .filter_map(|item| item["code"].as_str())
        .collect();
    for expected in [
        "raw-type",
        "parameter-assignment",
        "deprecation",
        "missing-override",
        "unnecessary-else",
        "unnecessary-semicolon",
        "fallthrough-case",
        "hidden-catch",
        "null-reference",
        "unused-object-allocation",
        "redundant-null-check",
        "missing-serial-version",
        "unused-parameter",
    ] {
        assert!(
            codes.contains(&expected),
            "missing {expected}: {codes:?} in {items:#?}"
        );
    }
    client.close_document(&uri);
    client.shutdown();

    let mut client = Client::start();
    let result = client.request(
        "initialize",
        json!({
            "rootUri": file_uri(&root),
            "capabilities": {},
            "initializationOptions": {
                "inspections": {
                    "org.eclipse.jdt.core.compiler.problem.rawTypeReference": "ignore"
                }
            }
        }),
    );
    assert_eq!(result["capabilities"]["definitionProvider"], true);
    client.notify("initialized", json!({}));
    client.wait_index_ready();
    let diagnostics = client.open(&uri, source);
    assert!(
        !diagnostics
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["code"] == "raw-type"),
        "{diagnostics}"
    );
    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn module_info_and_module_import_completion_and_navigation() {
    let root = project_dir("module-info");
    std::fs::create_dir_all(root.join("demo/pkg")).unwrap();
    let package_file = root.join("demo/pkg/A.java");
    std::fs::write(&package_file, "package demo.pkg;\nclass A {}\n").unwrap();
    let module_path = root.join("module-info.java");
    let module_source = "module demo.mod {\n    requires java.sql;\n    exports demo.pkg;\n    opens demo.pkg to java.base;\n}\n";
    std::fs::write(&module_path, module_source).unwrap();
    let module_uri = file_uri(&module_path);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&module_uri, module_source);
    assert_eq!(diagnostics, json!([]), "module-info must be error free");
    if !explicit_modular_jdk_available() {
        eprintln!(
            "module_info test skipped: no modular JDK configured (set JAVA_HOME or ARRO_JLS_JDK_HOME)"
        );
        client.close_document(&module_uri);
        client.shutdown();
        return;
    }

    let complete = |client: &mut Client, needle: &str| -> Vec<String> {
        let needle_pos = module_source.find(needle).unwrap() + needle.len();
        let position = position_at_byte(module_source, needle_pos);
        let result = client.request(
            "textDocument/completion",
            json!({"textDocument": {"uri": module_uri}, "position": position}),
        );
        result["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["label"].as_str().map(str::to_owned))
            .collect()
    };
    let requires = complete(&mut client, "requires java.");
    assert!(
        requires.iter().any(|name| name == "java.sql"),
        "{requires:?}"
    );
    let exports = complete(&mut client, "exports demo.");
    assert!(exports.iter().any(|name| name == "demo.pkg"), "{exports:?}");
    let opens = complete(&mut client, "to java.");
    assert!(opens.iter().any(|name| name == "java.base"), "{opens:?}");

    let module_name_pos = module_source.find("java.sql").unwrap() + 2;
    let position = position_at_byte(module_source, module_name_pos);
    let definition = client.request(
        "textDocument/definition",
        json!({"textDocument": {"uri": module_uri}, "position": position}),
    );
    let definition = definition.as_array().expect("module definition");
    assert!(!definition.is_empty(), "{definition:?}");
    assert!(
        definition[0]["uri"]
            .as_str()
            .is_some_and(|uri| uri.ends_with(".jmod") || uri.ends_with("/modules")),
        "{definition:?}"
    );

    let uses_path = root.join("Uses.java");
    let uses_source =
        "import module java.sql;\nimport java.sql.Connection;\nclass Uses { Connection c; }\n";
    std::fs::write(&uses_path, uses_source).unwrap();
    let uses_uri = file_uri(&uses_path);
    client.open(&uses_uri, uses_source);
    let import_pos = uses_source.find("import module java.").unwrap() + "import module java.".len();
    let position = position_at_byte(uses_source, import_pos);
    let completion = client.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uses_uri}, "position": position}),
    );
    let labels: Vec<&str> = completion["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["label"].as_str())
        .collect();
    assert!(labels.contains(&"java.sql"), "{labels:?}");
    client.close_document(&module_uri);
    client.close_document(&uses_uri);
    client.shutdown();
}

#[test]
fn fake_jimage_jdk_resolves_modules_types_and_outlines() {
    let root = project_dir("fake-jimage-jdk");
    let fake_jdk = root.join("fake-jdk");
    std::fs::create_dir_all(fake_jdk.join("lib")).unwrap();
    let date_class = build_test_class(
        "java/time/FakeDate",
        None,
        "java/lang/Object",
        &[],
        &[
            ("<init>", "()V", None, &[], 0x0001),
            ("now", "()Ljava/time/FakeDate;", None, &[], 0x0009),
            ("getYear", "()I", None, &[], 0x0001),
            (
                "plusYears",
                "(J)Ljava/time/FakeDate;",
                None,
                &["years"],
                0x0001,
            ),
        ],
    );
    let image = build_test_jimage(&[
        ("java.base", "module-info.class", b"x"),
        ("java.sql", "module-info.class", b"x"),
        (
            "java.time",
            "java/time/FakeDate.class",
            date_class.as_slice(),
        ),
    ]);
    let modules_path = fake_jdk.join("lib/modules");
    std::fs::write(&modules_path, image).unwrap();

    let module_path = root.join("module-info.java");
    let module_source = "module demo.mod {\n    requires java.sql;\n}\n";
    std::fs::write(&module_path, module_source).unwrap();
    let module_uri = file_uri(&module_path);

    let uses_source = "package app;\n\nimport java.time.FakeDate;\n\nclass Use {\n    void run() {\n        FakeDate today = FakeDate.now();\n        int year = today.getYear();\n        var later = today.plusYears(1L);\n    }\n}\n";
    let uses_path = root.join("src/main/java/app/Use.java");
    std::fs::create_dir_all(uses_path.parent().unwrap()).unwrap();
    std::fs::write(&uses_path, uses_source).unwrap();
    let uses_uri = file_uri(&uses_path);

    let jdk_env = fake_jdk.to_string_lossy().into_owned();
    let mut client = Client::start_with_env(&[("ARRO_JLS_JDK_HOME", &jdk_env)]);
    client.initialize(&root);
    assert_eq!(client.open(&module_uri, module_source), json!([]));

    let needle_pos = module_source.find("requires java.").unwrap() + "requires java.".len();
    let completion = client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": module_uri},
            "position": position_at_byte(module_source, needle_pos)
        }),
    );
    let module_labels = labels(&completion);
    assert!(
        module_labels.contains(&"java.sql".to_owned())
            && module_labels.contains(&"java.base".to_owned()),
        "{module_labels:?}"
    );

    let module_name_pos = module_source.find("java.sql").unwrap() + 2;
    let definition = client.request(
        "textDocument/definition",
        json!({
            "textDocument": {"uri": module_uri},
            "position": position_at_byte(module_source, module_name_pos)
        }),
    );
    let definition = definition.as_array().expect("module definition");
    assert!(
        definition[0]["uri"]
            .as_str()
            .is_some_and(|uri| uri.ends_with("/lib/modules")),
        "{definition:?}"
    );

    assert_eq!(client.open(&uses_uri, uses_source), json!([]));

    let get_year = occurrence_byte_via_scan(uses_source, "today.getYear", 0) + "today.".len();
    let hover = client.request(
        "textDocument/hover",
        json!({
            "textDocument": {"uri": uses_uri},
            "position": position_at_byte(uses_source, get_year)
        }),
    );
    let hover_value = hover["contents"]["value"].as_str().unwrap_or_default();
    assert!(hover_value.contains("int getYear()"), "{hover_value}");

    let dot = occurrence_byte_via_scan(uses_source, "today.getYear", 0) + "today.".len();
    let completion = client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": uses_uri},
            "position": position_at_byte(uses_source, dot)
        }),
    );
    let member_labels = labels(&completion);
    assert!(
        member_labels.contains(&"getYear".to_owned())
            && member_labels.contains(&"plusYears".to_owned()),
        "{member_labels:?}"
    );

    let definition = client.request(
        "textDocument/definition",
        json!({
            "textDocument": {"uri": uses_uri},
            "position": position_at_byte(uses_source, get_year)
        }),
    );
    let uri_value = definition[0]["uri"].as_str().unwrap_or("");
    if uri_value.starts_with("jdt://") {
        let contents = client.request("java/classFileContents", json!({"uri": uri_value}));
        assert!(
            contents.as_str().unwrap_or("").contains("FakeDate"),
            "outline: {contents}"
        );
    } else {
        assert!(uri_value.ends_with("/lib/modules"), "{definition}");
    }

    let links = client.request(
        "textDocument/documentLink",
        json!({"textDocument": {"uri": uses_uri}}),
    );
    let targets: Vec<&str> = links
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|link| link["target"].as_str())
        .collect();
    assert!(
        targets
            .iter()
            .any(|target| target.ends_with("/lib/modules")),
        "missing jimage link: {links}"
    );

    client.close_document(&uses_uri);
    client.close_document(&module_uri);
    client.shutdown();
}

#[test]
fn legacy_rt_jar_module_completion_is_empty() {
    let root = project_dir("legacy-rt-modules");
    let fake_jdk = root.join("fake-jdk8");
    std::fs::create_dir_all(fake_jdk.join("jre/lib")).unwrap();
    std::fs::write(fake_jdk.join("jre/lib/rt.jar"), b"rt").unwrap();
    let module_path = root.join("module-info.java");
    let module_source = "module demo.mod {\n    requires java.sql;\n}\n";
    std::fs::write(&module_path, module_source).unwrap();
    let module_uri = file_uri(&module_path);
    let jdk_env = fake_jdk.to_string_lossy().into_owned();
    let mut client = Client::start_with_env(&[("ARRO_JLS_JDK_HOME", &jdk_env)]);
    client.initialize(&root);
    assert_eq!(client.open(&module_uri, module_source), json!([]));

    let needle_pos = module_source.find("requires java.").unwrap() + "requires java.".len();
    let completion = client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": module_uri},
            "position": position_at_byte(module_source, needle_pos)
        }),
    );
    assert_eq!(labels(&completion), Vec::<String>::new());
    let module_name_pos = module_source.find("java.sql").unwrap() + 2;
    let definition = client.request(
        "textDocument/definition",
        json!({
            "textDocument": {"uri": module_uri},
            "position": position_at_byte(module_source, module_name_pos)
        }),
    );
    assert!(
        definition.is_null() || definition.as_array().is_some_and(|items| items.is_empty()),
        "{definition:?}"
    );
    client.close_document(&module_uri);
    client.shutdown();
}

#[test]
fn syntax_and_local_diagnostics_arrive_without_a_workspace_index() {
    let mut client = Client::start();
    let result = client.request("initialize", json!({"rootUri": null, "capabilities": {}}));
    assert_eq!(result["capabilities"]["definitionProvider"], true);
    client.notify("initialized", json!({}));
    let uri = "file:///virtual/NoIndex.java";
    let text = "package demo;\nimport java.util.MissingList;\nclass LocalChecked extends Exception {}\nclass NoIndex {\n    void run() {\n        throw new LocalChecked();\n    }\n    int value = 1\n}\n";
    client.notify(
        "textDocument/didOpen",
        json!({"textDocument": {"uri": uri, "languageId": "java", "version": 1, "text": text}}),
    );
    let diagnostics = client.recv_diagnostics(uri, Some(1));
    let items = diagnostics.as_array().unwrap();
    assert!(
        items.iter().any(|item| item["message"] == "';' expected"),
        "missing syntax diagnostic: {diagnostics}"
    );
    let checked = items
        .iter()
        .find(|item| item["code"] == "checked-exception")
        .unwrap_or_else(|| panic!("missing local checked exception: {diagnostics}"));
    assert_eq!(
        checked["message"],
        "unreported exception LocalChecked; must be caught or declared to be thrown"
    );
    assert!(
        items.iter().all(|item| {
            let code = item["code"].as_str().unwrap_or("");
            !code.starts_with("unresolved-")
        }),
        "project-index diagnostics leaked before the index exists: {diagnostics}"
    );
    client.close_document(uri);
    client.shutdown();
}

#[test]
fn closed_document_diagnostics_follow_the_file_on_disk() {
    let root = project_dir("close-disk");
    let path = root.join("A.java");
    let disk_text = "package demo;\nclass A {\n    void broken() { int x = 1 }\n}\n";
    std::fs::write(&path, disk_text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    let clean = "package demo;\nclass A {\n    void ok() {}\n}\n";
    assert_eq!(client.open(&uri, clean), json!([]));
    let clean_two = "package demo;\nclass A {\n    int value = 1;\n}\n";
    assert_eq!(client.change(&uri, 2, clean_two), json!([]));
    client.close_document(&uri);
    let publication = loop {
        let notification = client.recv();
        assert_eq!(notification["method"], "textDocument/publishDiagnostics");
        if notification["params"]["uri"] == uri && notification["params"].get("version").is_none() {
            break notification;
        }
    };
    assert!(publication["params"].get("version").is_none());
    let items = publication["params"]["diagnostics"].as_array().unwrap();
    assert!(
        items.iter().any(|item| item["message"] == "';' expected"),
        "close did not publish disk diagnostics: {publication}"
    );
    client.shutdown();
}

#[test]
fn open_diagnostics_carry_increasing_document_versions() {
    let root = project_dir("versioned-diagnostics");
    let path = root.join("Versioned.java");
    let clean = "package demo;\nclass Versioned {\n    int value() { return 1; }\n}\n";
    let broken = "package demo;\nclass Versioned {\n    int value() { return \"bad\"; }\n}\n";
    std::fs::write(&path, clean).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&uri, clean);
    assert_eq!(diagnostics, json!([]));
    client.notify(
        "textDocument/didChange",
        json!({
            "textDocument": {"uri": uri, "version": 2},
            "contentChanges": [{"text": broken}]
        }),
    );
    client.notify(
        "textDocument/didChange",
        json!({
            "textDocument": {"uri": uri, "version": 3},
            "contentChanges": [{"text": clean}]
        }),
    );
    let mut publications = Vec::new();
    while publications
        .last()
        .and_then(|item: &Value| item["params"].get("version"))
        != Some(&json!(3))
    {
        let notification = client.recv();
        assert_eq!(notification["method"], "textDocument/publishDiagnostics");
        if notification["params"]["uri"] == uri {
            assert!(
                notification["params"].get("version").is_some(),
                "open publication without version: {notification}"
            );
            publications.push(notification);
        }
    }
    let versions: Vec<i64> = publications
        .iter()
        .map(|item| item["params"]["version"].as_i64().unwrap())
        .collect();
    assert_eq!(versions, vec![2, 3], "{publications:?}");
    assert!(
        !publications[0]["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .is_empty(),
        "{publications:?}"
    );
    assert_eq!(publications[1]["params"]["diagnostics"], json!([]));
    client.close_document(&uri);
    client.shutdown();
}

struct StressRng(u64);

impl StressRng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }

    fn shuffle(&mut self, items: &mut [usize]) {
        for index in (1..items.len()).rev() {
            let other = self.below(index + 1);
            items.swap(index, other);
        }
    }
}

fn stress_java_text(file: usize, variant: usize) -> String {
    let next = (file + 1) % 20;
    let field = match variant {
        0 => format!("    int value = {file};"),
        1 => "    int value = \"bad\";".to_owned(),
        _ => "    MissingType missing;".to_owned(),
    };
    let mut text = format!(
        "package demo;\npublic class StressFile{file} {{\n    StressFile{next} peer;\n{field}\n"
    );
    for method in 0..40 {
        text.push_str(&format!(
            "    int method{method}(int value) {{ return value + {method}; }}\n"
        ));
    }
    if variant == 2 {
        text.push_str("    void broken() { anyMissing(); }\n");
    }
    text.push_str("}\n");
    text
}

#[test]
fn diagnostics_stay_consistent_during_scan_and_background_edits() {
    let root = project_dir("publish-stress");
    let paths: Vec<PathBuf> = (0..20)
        .map(|index| root.join(format!("StressFile{index}.java")))
        .collect();
    let uris: Vec<String> = paths.iter().map(|path| file_uri(path)).collect();
    let mut disk: Vec<String> = (0..20).map(|index| stress_java_text(index, 0)).collect();
    for path in &paths {
        let index: usize = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap()
            .trim_start_matches("StressFile")
            .parse()
            .unwrap();
        std::fs::write(path, &disk[index]).unwrap();
    }
    let mut client = AsyncClient::start();
    let (initialized, _) = client.request(
        "initialize",
        json!({
            "rootUri": file_uri(&root),
            "capabilities": {
                "textDocument": {"documentSymbol": {"hierarchicalDocumentSymbolSupport": true}}
            }
        }),
    );
    assert_eq!(initialized["capabilities"]["definitionProvider"], true);
    client.notify("initialized", json!({}));

    let mut rng = StressRng(0x9E37_79B9_7F4A_7C15);
    let mut open = [false; 20];
    let mut buffer: Vec<String> = disk.clone();
    let mut version = [0i64; 20];
    let mut seen_change = [false; 20];
    let mut seen_save = [false; 20];
    let mut seen_close = [false; 20];
    let mut order: Vec<usize> = (0..20).collect();
    rng.shuffle(&mut order);
    for index in order {
        version[index] = 1;
        open[index] = true;
        client.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": uris[index],
                    "languageId": "java",
                    "version": version[index],
                    "text": buffer[index]
                }
            }),
        );
    }

    let mut steps = 0usize;
    while seen_change
        .iter()
        .zip(&seen_save)
        .zip(&seen_close)
        .any(|((change, save), close)| !*change || !*save || !*close)
    {
        steps += 1;
        assert!(
            steps < 500,
            "could not complete the random operation script"
        );
        let unfinished: Vec<usize> = (0..20)
            .filter(|&index| !(seen_change[index] && seen_save[index] && seen_close[index]))
            .collect();
        let index = unfinished[rng.below(unfinished.len())];
        if !open[index] {
            version[index] += 1;
            open[index] = true;
            client.notify(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": uris[index],
                        "languageId": "java",
                        "version": version[index],
                        "text": buffer[index]
                    }
                }),
            );
            continue;
        }
        if !seen_change[index] {
            version[index] += 1;
            let variant = 1 + rng.below(2);
            buffer[index] = stress_java_text(index, variant);
            seen_change[index] = true;
            client.notify(
                "textDocument/didChange",
                json!({
                    "textDocument": {"uri": uris[index], "version": version[index]},
                    "contentChanges": [{"text": buffer[index]}]
                }),
            );
        } else if !seen_save[index] {
            std::fs::write(&paths[index], &buffer[index]).unwrap();
            disk[index] = buffer[index].clone();
            seen_save[index] = true;
            client.notify(
                "textDocument/didSave",
                json!({"textDocument": {"uri": uris[index]}}),
            );
        } else {
            seen_close[index] = true;
            open[index] = false;
            client.notify(
                "textDocument/didClose",
                json!({"textDocument": {"uri": uris[index]}}),
            );
        }
    }

    for _ in 0..20 {
        let index = rng.below(20);
        if !open[index] {
            version[index] += 1;
            open[index] = true;
            client.notify(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": uris[index],
                        "languageId": "java",
                        "version": version[index],
                        "text": buffer[index]
                    }
                }),
            );
            continue;
        }
        match rng.below(3) {
            0 => {
                version[index] += 1;
                let variant = rng.below(3);
                buffer[index] = stress_java_text(index, variant);
                client.notify(
                    "textDocument/didChange",
                    json!({
                        "textDocument": {"uri": uris[index], "version": version[index]},
                        "contentChanges": [{"text": buffer[index]}]
                    }),
                );
            }
            1 => {
                std::fs::write(&paths[index], &buffer[index]).unwrap();
                disk[index] = buffer[index].clone();
                client.notify(
                    "textDocument/didSave",
                    json!({"textDocument": {"uri": uris[index]}}),
                );
            }
            _ => {
                open[index] = false;
                client.notify(
                    "textDocument/didClose",
                    json!({"textDocument": {"uri": uris[index]}}),
                );
            }
        }
    }

    let final_texts: Vec<String> = (0..20)
        .map(|index| {
            if open[index] {
                buffer[index].clone()
            } else {
                disk[index].clone()
            }
        })
        .collect();

    let mut published: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
    let record = |message: &Value, published: &mut std::collections::HashMap<String, Value>| {
        if message["method"] == "textDocument/publishDiagnostics"
            && let Some(uri) = message.pointer("/params/uri").and_then(Value::as_str)
        {
            published.insert(uri.to_owned(), message["params"]["diagnostics"].clone());
        }
    };

    let (_, notifications) =
        client.request("workspace/symbol", json!({"query": "__stress_ready__"}));
    for message in &notifications {
        record(message, &mut published);
    }

    // A sentinel file queued after every earlier background job marks the end
    // of the background pass without sleeping or polling.
    let sentinel_path = root.join("ZZStressSentinel.java");
    let sentinel_text =
        "package demo;\nclass ZZStressSentinel {\n    void broken() { int x = 1 }\n}\n";
    std::fs::write(&sentinel_path, sentinel_text).unwrap();
    let sentinel_uri = file_uri(&sentinel_path);
    client.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes": [{"uri": sentinel_uri, "type": 1}]}),
    );
    loop {
        let message = client.recv();
        record(&message, &mut published);
        if message["method"] == "textDocument/publishDiagnostics"
            && message["params"]["uri"] == sentinel_uri.as_str()
            && message["params"]["diagnostics"]
                .as_array()
                .is_some_and(|items| !items.is_empty())
        {
            break;
        }
    }
    client.shutdown();

    let fresh_root = project_dir("publish-stress-fresh");
    for (index, text) in final_texts.iter().enumerate() {
        std::fs::write(fresh_root.join(format!("StressFile{index}.java")), text).unwrap();
    }
    let mut fresh = Client::start();
    fresh.initialize(&fresh_root);
    for index in 0..20 {
        let fresh_path = fresh_root.join(format!("StressFile{index}.java"));
        let fresh_uri = file_uri(&fresh_path);
        let expected = fresh.open(&fresh_uri, &final_texts[index]);
        let actual = published
            .get(&uris[index])
            .cloned()
            .map(filter_reported_diagnostics)
            .unwrap_or_else(|| json!([]));
        assert_eq!(
            actual, expected,
            "published diagnostics differ for StressFile{index} with final text:\n{}",
            final_texts[index]
        );
        fresh.close_document(&fresh_uri);
    }
    fresh.shutdown();
}

#[test]
fn diagnostics_for_mutation_regression_programs() {
    let root = project_dir("mutation-regression");
    let programs = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tools")
        .join("javac-compare")
        .join("programs");
    if !programs.is_dir() {
        eprintln!("regression programs skipped: they are not part of this source tree");
        return;
    }
    let invalid_dir = root.join("invalid");
    let valid_dir = root.join("valid");
    std::fs::create_dir_all(&invalid_dir).unwrap();
    std::fs::create_dir_all(&valid_dir).unwrap();
    let mut invalid_files = Vec::new();
    for entry in std::fs::read_dir(programs.join("invalid")).unwrap() {
        let path = entry.unwrap().path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("Mut") || !name.ends_with(".java") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let target = invalid_dir.join(name);
        std::fs::write(&target, &text).unwrap();
        invalid_files.push((name.to_owned(), target, text));
    }
    let mut valid_files = Vec::new();
    for entry in std::fs::read_dir(programs.join("valid")).unwrap() {
        let path = entry.unwrap().path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("GoodMut") || !name.ends_with(".java") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let target = valid_dir.join(name);
        std::fs::write(&target, &text).unwrap();
        valid_files.push((name.to_owned(), target, text));
    }
    assert!(invalid_files.len() >= 15, "{}", invalid_files.len());
    assert!(valid_files.len() >= 13, "{}", valid_files.len());

    let mut client = Client::start();
    client.initialize(&root);
    let expected: &[(&str, &str)] = &[
        ("MutLambdaBlockVoidZero.java", "unexpected-return-value"),
        ("MutLambdaBlockVoidTwo.java", "unexpected-return-value"),
        ("MutLambdaValueNoReturn.java", "missing-return-value"),
        ("MutLambdaCallWrongReturn.java", "lambda-return"),
        ("MutLambdaCastableReturn.java", "lambda-return"),
        ("MutLambdaGenericAfterInference.java", "incompatible-types"),
        ("MutMethodRefGenericConstructor.java", "invalid-method-ref"),
        ("MutTryWithoutCatch.java", "try-without-catch"),
        ("MutOverrideMissing.java", "override-invalid"),
        ("MutNotStatement.java", "not-a-statement"),
        ("MutUnresolvedTypeAfterImport.java", "unresolved-type"),
        ("MutUnresolvedClassLiteral.java", "unresolved-type"),
        ("MutUnresolvedQualifiedType.java", "unresolved-type"),
        ("MutEnhancedForGeneric.java", "incompatible-types"),
        ("MutCastGenericAssignment.java", "incompatible-types"),
        ("MutSwapArgsWithLambda.java", "no-suitable-method"),
    ];
    for (name, target, text) in &invalid_files {
        let uri = file_uri(target);
        let diagnostics = client.open(&uri, text);
        let errors: Vec<&Value> = diagnostics
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["severity"] == 1)
            .collect();
        assert!(!errors.is_empty(), "no error for {name}: {diagnostics}");
        if let Some((_, code)) = expected.iter().find(|(file, _)| file == name) {
            assert!(
                errors.iter().any(|item| item["code"] == *code
                    || item["message"]
                        .as_str()
                        .is_some_and(|message| message.contains(code))),
                "missing {code} for {name}: {diagnostics}"
            );
        }
        client.close_document(&uri);
    }
    for (name, target, text) in &valid_files {
        let uri = file_uri(target);
        let diagnostics = client.open(&uri, text);
        let errors: Vec<&Value> = diagnostics
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["severity"] == 1)
            .collect();
        assert!(errors.is_empty(), "false errors for {name}: {diagnostics}");
        client.close_document(&uri);
    }
    client.shutdown();
}

#[test]
fn quickfixes_for_new_lambda_and_unresolved_type_errors() {
    let root = project_dir("mutation-quickfixes");
    let lambda_text = "import java.util.function.*; class MutLambdaCastableReturn { Function<Object, String> f = o -> o; }\n";
    let lambda_path = root.join("MutLambdaCastableReturn.java");
    std::fs::write(&lambda_path, lambda_text).unwrap();
    let lambda_uri = file_uri(&lambda_path);
    let unresolved_text = "import java.util.ArrayList; class MutUnresolvedTypeAfterImport { ArrayList<String> ok; List<String> missing; }\n";
    let unresolved_path = root.join("MutUnresolvedTypeAfterImport.java");
    std::fs::write(&unresolved_path, unresolved_text).unwrap();
    let unresolved_uri = file_uri(&unresolved_path);

    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&lambda_uri, lambda_text);
    let lambda_error = diagnostics
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["code"] == "lambda-return")
        .cloned()
        .unwrap_or_else(|| panic!("no lambda-return diagnostic: {diagnostics}"));
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": lambda_uri},
            "range": lambda_error["range"],
            "context": {"diagnostics": [lambda_error], "only": ["quickfix"]}
        }),
    );
    assert!(
        actions
            .as_array()
            .unwrap()
            .iter()
            .any(|action| action["title"] == "Cast to 'String'"),
        "missing lambda cast quickfix: {actions}"
    );
    client.close_document(&lambda_uri);

    let diagnostics = client.open(&unresolved_uri, unresolved_text);
    let type_error = diagnostics
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["code"] == "unresolved-type")
        .cloned()
        .unwrap_or_else(|| panic!("no unresolved-type diagnostic: {diagnostics}"));
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": unresolved_uri},
            "range": type_error["range"],
            "context": {"diagnostics": [type_error], "only": ["quickfix"]}
        }),
    );
    assert!(
        actions
            .as_array()
            .unwrap()
            .iter()
            .any(|action| { action["title"] == "Add import 'java.util.List'" }),
        "missing add import quickfix: {actions}"
    );
    client.close_document(&unresolved_uri);
    client.shutdown();
}
