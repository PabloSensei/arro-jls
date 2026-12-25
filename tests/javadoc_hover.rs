//! Integration test for Javadoc shown in hover.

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

fn request(
    stdin: &mut impl Write,
    reader: &mut impl BufRead,
    id: u64,
    method: &str,
    params: Value,
) -> Value {
    send(
        stdin,
        &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
    );
    loop {
        let message = recv(reader);
        if message["id"] == id {
            return message["result"].clone();
        }
    }
}

fn file_uri(path: &std::path::Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    if text.starts_with('/') {
        format!("file://{text}")
    } else {
        format!("file:///{text}")
    }
}

#[test]
fn hover_shows_javadoc_for_types_fields_and_methods() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("javadoc-hover-project");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src/demo")).unwrap();
    let text = "package demo;\n\n/**\n * Main API for {@link Documented}s, see {@linkplain java.util.List list}.\n * Uses {@code value + 41} and {@literal <T>}.\n * @since 1.0\n */\npublic class Documented {\n    /** Stored value. */\n    private int value = 1;\n\n    /**\n     * Computes the answer.\n     * @param unused ignored value\n     * @return answer value\n     */\n    int answer(int unused) {\n        return value + 41;\n    }\n}\n";
    let path = root.join("src/demo/Documented.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let root_uri = file_uri(&root);

    let exe = env!("CARGO_BIN_EXE_arro-jls");
    let mut child = Command::new(exe)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    let init = request(
        &mut stdin,
        &mut reader,
        1,
        "initialize",
        json!({"rootUri": root_uri, "capabilities": {}}),
    );
    assert_eq!(init["capabilities"]["hoverProvider"], true);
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
    let _ = recv(&mut reader);

    let position_of = |needle: &str, occurrence: usize| -> Value {
        let mut cursor = 0usize;
        let mut found = 0usize;
        for _ in 0..=occurrence {
            found = text[cursor..].find(needle).unwrap() + cursor;
            cursor = found + needle.len();
        }
        let before = &text[..found];
        let line = before.bytes().filter(|byte| *byte == b'\n').count();
        let line_start = before.rfind('\n').map_or(0, |index| index + 1);
        let character = before[line_start..].encode_utf16().count();
        json!({"line": line, "character": character})
    };

    // Hover on field usage.
    let value_pos = position_of("value +", 1);
    let hover = request(
        &mut stdin,
        &mut reader,
        2,
        "textDocument/hover",
        json!({"textDocument": {"uri": uri}, "position": value_pos}),
    );
    let hover_value = hover["contents"]["value"].as_str().unwrap();
    assert!(hover_value.contains("Stored value."), "{hover_value}");
    assert!(hover_value.contains("private int value"), "{hover_value}");
    assert!(!hover_value.contains("= 1"), "{hover_value}");

    // Hover on method declaration.
    let answer_idx = text.find("answer(").unwrap();
    let before = &text[..answer_idx + 1];
    let line = before.bytes().filter(|byte| *byte == b'\n').count();
    let line_start = before.rfind('\n').map_or(0, |index| index + 1);
    let character = before[line_start..].encode_utf16().count();
    let answer_pos = json!({"line": line, "character": character});
    let hover = request(
        &mut stdin,
        &mut reader,
        3,
        "textDocument/hover",
        json!({"textDocument": {"uri": uri}, "position": answer_pos}),
    );
    let hover_value = hover["contents"]["value"].as_str().unwrap();
    assert!(
        hover_value.contains("Computes the answer."),
        "{hover_value}"
    );
    assert!(
        hover_value.contains("**Returns:** answer value"),
        "{hover_value}"
    );
    assert!(
        hover_value.contains("- `unused` — ignored value"),
        "{hover_value}"
    );
    assert!(!hover_value.contains("@return"), "{hover_value}");
    assert!(!hover_value.contains("@param"), "{hover_value}");

    // Hover on type name inside the declaration body (resolution to class symbol).
    let type_pos = position_of("Documented", 1);
    let hover = request(
        &mut stdin,
        &mut reader,
        4,
        "textDocument/hover",
        json!({"textDocument": {"uri": uri}, "position": type_pos}),
    );
    let hover_value = hover["contents"]["value"].as_str().unwrap();
    assert!(hover_value.contains("Main API"), "{hover_value}");
    assert!(
        hover_value.contains("[Documented](Documented)s"),
        "{hover_value}"
    );
    assert!(
        hover_value.contains("[list](java.util.List)"),
        "{hover_value}"
    );
    assert!(hover_value.contains("`value + 41`"), "{hover_value}");
    assert!(hover_value.contains("**Since:** 1.0"), "{hover_value}");
    assert!(!hover_value.contains("{@"), "{hover_value}");
    assert!(!hover_value.contains("@since"), "{hover_value}");

    send(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "id": 5, "method": "shutdown", "params": null}),
    );
    let _ = recv(&mut reader);
    send(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    );
    assert!(child.wait().unwrap().success());
}
