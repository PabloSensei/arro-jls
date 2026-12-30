//! Incremental re-analysis keeps diagnostics and completion correct while
//! diagnostics are computed off the completion path.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

fn send(stdin: &mut impl Write, message: &Value) {
    let body = serde_json::to_vec(message).unwrap();
    write!(stdin, "Content-Length: {}\r\n\r\n", body.len()).unwrap();
    stdin.write_all(&body).unwrap();
    stdin.flush().unwrap();
}

fn recv(reader: &mut impl BufRead) -> Value {
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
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

fn uri_of(path: &std::path::Path) -> String {
    format!(
        "file:///{}",
        path.to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches('/')
    )
}

#[test]
fn incremental_edit_keeps_completion_and_diagnostics_consistent() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("incremental-lsp-project");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src/demo")).unwrap();
    let path = root.join("src/demo/Incremental.java");
    let clean = "package demo;\nclass Incremental {\n    int first() { return 1; }\n    int second() {\n        int value = first();\n        String label = \"a\";\n        return value + label.length();\n    }\n}\n";
    std::fs::write(&path, clean).unwrap();
    let uri = uri_of(&path);

    let exe = env!("CARGO_BIN_EXE_arro-jls");
    let mut child = Command::new(exe)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "rootUri": uri_of(&root),
                "capabilities": {},
                "initializationOptions": {"backgroundDiagnostics": false}
            }
        }),
    );
    let mut next_id = 1i64;
    loop {
        let message = recv(&mut reader);
        if message.get("id").and_then(Value::as_i64) == Some(1) {
            break;
        }
    }
    send(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
    );
    next_id += 1;
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": next_id,
            "method": "workspace/symbol",
            "params": {"query": "__ready__"}
        }),
    );
    loop {
        let message = recv(&mut reader);
        if message.get("id").and_then(Value::as_i64) == Some(next_id) {
            break;
        }
    }

    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {"textDocument": {"uri": uri, "languageId": "java", "version": 1, "text": clean}}
        }),
    );
    loop {
        let message = recv(&mut reader);
        if message["method"] == "textDocument/publishDiagnostics"
            && message["params"]["version"] == 1
        {
            assert_eq!(message["params"]["diagnostics"], json!([]));
            break;
        }
    }

    let broken = "package demo;\nclass Incremental {\n    int first() { return 1; }\n    int second() {\n        String value = 1;\n        String label = \"a\";\n        return value + label.length();\n    }\n}\n";
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": {"uri": uri, "version": 2},
                "contentChanges": [{"text": broken}]
            }
        }),
    );
    next_id += 1;
    let completion_id = next_id;
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": completion_id,
            "method": "textDocument/completion",
            "params": {
                "textDocument": {"uri": uri},
                "position": {"line": 4, "character": 15}
            }
        }),
    );
    let mut completion: Option<Value> = None;
    let mut broken_diagnostics: Option<Value> = None;
    while completion.is_none() || broken_diagnostics.is_none() {
        let message = recv(&mut reader);
        if message.get("id").and_then(Value::as_i64) == Some(completion_id) {
            completion = Some(message["result"].clone());
        } else if message["method"] == "textDocument/publishDiagnostics"
            && message["params"]["version"] == 2
        {
            broken_diagnostics = Some(message["params"]["diagnostics"].clone());
        }
    }
    let items = completion.unwrap()["items"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        items.iter().any(|item| item["label"]
            .as_str()
            .is_some_and(|label| label.starts_with('v') || label == "value")),
        "completion after edit returned no locals: {items:?}"
    );
    let diagnostics = broken_diagnostics.unwrap();
    assert!(
        diagnostics.as_array().unwrap().iter().any(|item| {
            item["message"]
                .as_str()
                .is_some_and(|message| message.contains("incompatible types"))
        }),
        "missing type error after edit: {diagnostics}"
    );

    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": {"uri": uri, "version": 3},
                "contentChanges": [{"text": clean}]
            }
        }),
    );
    loop {
        let message = recv(&mut reader);
        if message["method"] == "textDocument/publishDiagnostics"
            && message["params"]["version"] == 3
        {
            assert_eq!(message["params"]["diagnostics"], json!([]));
            break;
        }
    }

    // Same-length token replacement must not reuse the old document model.
    let same_length = clean.replacen("String label", "Number label", 1);
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": {"uri": uri, "version": 4},
                "contentChanges": [{"text": same_length}]
            }
        }),
    );
    loop {
        let message = recv(&mut reader);
        if message["method"] == "textDocument/publishDiagnostics"
            && message["params"]["version"] == 4
        {
            let diagnostics = message["params"]["diagnostics"].clone();
            assert!(
                diagnostics.as_array().unwrap().iter().any(|item| {
                    item["message"]
                        .as_str()
                        .is_some_and(|message| message.contains("incompatible types"))
                }),
                "same-length edit kept stale diagnostics: {diagnostics}"
            );
            break;
        }
    }
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": {"uri": uri, "version": 5},
                "contentChanges": [{"text": clean}]
            }
        }),
    );
    loop {
        let message = recv(&mut reader);
        if message["method"] == "textDocument/publishDiagnostics"
            && message["params"]["version"] == 5
        {
            assert_eq!(message["params"]["diagnostics"], json!([]));
            break;
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}
