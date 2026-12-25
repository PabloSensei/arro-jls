//! End-to-end smoke test over the real stdio framing.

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

#[test]
fn lsp_handles_initialize_open_navigation_and_shutdown() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let project = root.join("target").join("lsp-smoke-project");
    let _ = std::fs::remove_dir_all(&project);
    std::fs::create_dir_all(project.join("src/demo")).unwrap();
    let file = project.join("src/demo/Main.java");
    let text = "package demo;\n\npublic class Main {\n    private String name = \"x\";\n    public static void main(String[] args) {\n        Main m = new Main();\n        m.hello();\n    }\n    void hello() {}\n}\n";
    std::fs::write(&file, text).unwrap();
    let uri = format!(
        "file:///{}",
        file.to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches('/')
    );

    let exe = env!("CARGO_BIN_EXE_arro-jls");
    let mut child = Command::new(exe)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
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
                "rootUri": format!("file:///{}", project.to_string_lossy().replace('\\', "/").trim_start_matches('/')),
                "capabilities": {
                    "textDocument": {"documentSymbol": {"hierarchicalDocumentSymbolSupport": true}}
                }
            }
        }),
    );
    let init = recv(&mut reader);
    assert_eq!(init["id"], 1);
    assert!(init["result"]["capabilities"]["definitionProvider"].as_bool() == Some(true));
    send(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
    );
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {"textDocument": {"uri": uri, "languageId": "java", "version": 1, "text": text}}
        }),
    );
    let diagnostics = recv(&mut reader);
    assert_eq!(diagnostics["method"], "textDocument/publishDiagnostics");

    // A request that brings in the workspace index may publish fresh diagnostics for
    // open documents before its own response.
    fn recv_response(reader: &mut impl BufRead, id: i64) -> Value {
        loop {
            let message = recv(reader);
            if message.get("id").and_then(Value::as_i64) == Some(id) {
                return message;
            }
            assert_eq!(message["method"], "textDocument/publishDiagnostics");
        }
    }

    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "textDocument/documentSymbol",
            "params": {"textDocument": {"uri": uri}}
        }),
    );
    let symbols = recv_response(&mut reader, 2);
    let names: Vec<&str> = symbols["result"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["name"].as_str())
        .collect();
    assert!(names.contains(&"Main"), "{symbols}");

    // Position of `hello` inside `m.hello();` on line 6 (0-based 6), character 10.
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "textDocument/definition",
            "params": {"textDocument": {"uri": uri}, "position": {"line": 6, "character": 10}}
        }),
    );
    let definition = recv_response(&mut reader, 3);
    assert!(definition["result"].is_array(), "{definition}");

    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "textDocument/hover",
            "params": {"textDocument": {"uri": uri}, "position": {"line": 6, "character": 10}}
        }),
    );
    let hover = recv_response(&mut reader, 4);
    assert!(
        hover["result"]["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("hello")
    );

    send(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "id": 5, "method": "shutdown", "params": null}),
    );
    let shutdown = recv_response(&mut reader, 5);
    assert_eq!(shutdown["id"], 5);
    send(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    );
    let status = child.wait().unwrap();
    assert!(status.success(), "{status:?}");
}
