//! LSP tests for unfinished code: resilient parsing keeps the rest of the
//! document semantically alive while reporting the real syntax error.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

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
        self.notify("initialized", json!({}));
        let _ = self.request("workspace/symbol", json!({"query": "__index_ready__"}));
    }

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
                return notification["params"]["diagnostics"].clone();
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
        let _ = self.recv_diagnostics(uri, None);
    }

    fn shutdown(mut self) {
        let result = self.request("shutdown", Value::Null);
        assert!(result.is_null());
        self.notify("exit", Value::Null);
        assert!(self.child.wait().unwrap().success());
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
        .join("resilient-tests")
        .join(name);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn position_at_byte(text: &str, byte: usize) -> Value {
    let byte = byte.min(text.len());
    let before = &text[..byte];
    let line = before.bytes().filter(|byte| *byte == b'\n').count();
    let line_start = before.rfind('\n').map_or(0, |index| index + 1);
    let character = before[line_start..].encode_utf16().count();
    json!({"line": line, "character": character})
}

fn byte_after(text: &str, needle: &str, occurrence: usize) -> usize {
    let mut cursor = 0usize;
    for _ in 0..=occurrence {
        let found = text[cursor..].find(needle).unwrap() + cursor;
        cursor = found + needle.len();
    }
    cursor
}

fn labels(response: &Value) -> Vec<String> {
    response["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["label"].as_str().map(str::to_owned))
        .collect()
}

fn completion_at(client: &mut Client, uri: &str, text: &str, byte: usize) -> Vec<String> {
    let response = client.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uri}, "position": position_at_byte(text, byte)}),
    );
    labels(&response)
}

const RESILIENT_SOURCE: &str = "package demo;\n\nimport java.util.List;\n\npublic class Owner {\n    private String lastName;\n    private List<Pet> pets;\n    public String getLastName() { return lastName; }\n    public List<Pet> getPets() { return pets; }\n    public static class Pet { public String getName() { return \"\"; } }\n}\n\nclass Use {\n    private Owner owner;\n    private String label = owner.getLastName().\n    void callChain() {\n        owner.getLastName().\n    }\n    void streamChain() {\n        owner.getPets().stream().\n    }\n    void trimTo(String lastName) {\n        lastName.trim().to\n    }\n    void withVar() {\n        var ps = owner.getPets();\n        ps.\n    }\n    void withLambda(List<String> names) {\n        names.stream().map(x -> x.\n    }\n    void withArg() {\n        foo(owner.getPets().\n    }\n    void foo(List<Owner.Pet> pets, String extra) {}\n    void withSignature() {\n        foo(owner.getPets(), \n    }\n    void withCondition() {\n        if (owner.getPets().) {}\n    }\n    String withReturn() {\n        return owner.getLastName().\n    }\n    String withConcat() {\n        return \"x\" + owner.getLastName().\n    }\n    void withNested() {\n        class Inner {\n            void inner() {\n                owner.getLastName().\n            }\n        }\n    }\n    void withAnonymous() {\n        Runnable r = new Runnable() {\n            public void run() {\n                owner.getLastName().\n            }\n        };\n    }\n    String alive() {\n        return owner.getLastName();\n    }\n}\n";

#[test]
fn unfinished_expressions_keep_types_and_member_completion() {
    let root = project_dir("completion");
    let path = root.join("Use.java");
    std::fs::write(&path, RESILIENT_SOURCE).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&uri, RESILIENT_SOURCE);
    let items = diagnostics.as_array().unwrap();
    let is_syntax_error = |item: &Value| {
        item["message"].as_str().is_some_and(|message| {
            message.starts_with("syntax error:")
                || message == "';' expected"
                || message == "')' expected"
        })
    };
    assert!(items.iter().any(is_syntax_error), "{diagnostics}");
    let real_error = items.iter().find(|item| is_syntax_error(item)).unwrap();
    assert!(
        real_error["range"]["start"]["line"].as_u64().unwrap()
            >= position_at_byte(
                RESILIENT_SOURCE,
                byte_after(RESILIENT_SOURCE, "private String label", 0)
            )["line"]
                .as_u64()
                .unwrap(),
        "{diagnostics}"
    );
    assert!(
        items.iter().all(|item| {
            let code = item["code"].as_str().unwrap_or("");
            !code.starts_with("unresolved-")
                && code != "not-initialized"
                && code != "checked-exception"
                && !item["message"]
                    .as_str()
                    .unwrap()
                    .contains("incompatible types")
        }),
        "follow-up semantic diagnostics from repair: {diagnostics}"
    );

    let cases: &[(&str, usize, &[&str])] = &[
        (
            "private String label = owner.getLastName().",
            0,
            &["toUpperCase", "length"],
        ),
        (
            "void callChain() {\n        owner.getLastName().",
            0,
            &["toUpperCase", "isEmpty", "length"],
        ),
        (
            "void streamChain() {\n        owner.getPets().stream().",
            0,
            &["map", "filter", "count"],
        ),
        ("lastName.trim().to", 0, &["toUpperCase", "toLowerCase"]),
        (
            "owner.getPets();\n        ps.",
            0,
            &["size", "get", "stream"],
        ),
        ("names.stream().map(x -> x.", 0, &["toUpperCase", "length"]),
        ("foo(owner.getPets().", 0, &["size", "get"]),
        ("if (owner.getPets().", 0, &["size", "get"]),
        ("return owner.getLastName().", 0, &["toUpperCase", "length"]),
        (
            "return \"x\" + owner.getLastName().",
            0,
            &["toUpperCase", "length"],
        ),
        (
            "void inner() {\n                owner.getLastName().",
            0,
            &["toUpperCase", "length"],
        ),
        (
            "public void run() {\n                owner.getLastName().",
            0,
            &["toUpperCase", "length"],
        ),
    ];
    for (needle, occurrence, expected) in cases {
        let byte = byte_after(RESILIENT_SOURCE, needle, *occurrence);
        // Position right after the trailing dot (or after `to`).
        let completion = completion_at(&mut client, &uri, RESILIENT_SOURCE, byte);
        for member in *expected {
            assert!(
                completion.iter().any(|label| label == member),
                "missing {member} after {needle:?}: {completion:?}"
            );
        }
    }

    let sig_byte = byte_after(RESILIENT_SOURCE, "foo(owner.getPets(), ", 0);
    let help = client.request(
        "textDocument/signatureHelp",
        json!({"textDocument": {"uri": uri}, "position": position_at_byte(RESILIENT_SOURCE, sig_byte)}),
    );
    let signatures: Vec<&str> = help["signatures"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|signature| signature["label"].as_str())
        .collect();
    assert!(
        signatures.iter().any(|label| label.contains("foo")),
        "{help}"
    );
    assert_eq!(help["activeParameter"], 1, "{help}");

    // Hover and definition on valid code after the broken statements still
    // resolve against the real source offsets.
    let alive_owner = RESILIENT_SOURCE
        .find("return owner.getLastName();")
        .unwrap()
        + "return ".len()
        + 1;
    let hover = client.request(
        "textDocument/hover",
        json!({"textDocument": {"uri": uri}, "position": position_at_byte(RESILIENT_SOURCE, alive_owner)}),
    );
    let hover_value = hover["contents"]["value"].as_str().unwrap_or("");
    assert!(hover_value.contains("Owner owner"), "{hover}");
    let definition = client.request(
        "textDocument/definition",
        json!({"textDocument": {"uri": uri}, "position": position_at_byte(RESILIENT_SOURCE, alive_owner)}),
    );
    let owner_decl =
        RESILIENT_SOURCE.find("private Owner owner;").unwrap() + "private Owner ".len();
    assert_eq!(
        definition[0]["range"]["start"],
        position_at_byte(RESILIENT_SOURCE, owner_decl),
        "{definition}"
    );

    // Hover and definition inside a broken statement keep original offsets.
    let broken_call = RESILIENT_SOURCE
        .find("private String label = owner.getLastName().")
        .unwrap()
        + "private String label = owner.".len()
        + 1;
    let broken_hover = client.request(
        "textDocument/hover",
        json!({"textDocument": {"uri": uri}, "position": position_at_byte(RESILIENT_SOURCE, broken_call)}),
    );
    let broken_hover_value = broken_hover["contents"]["value"].as_str().unwrap_or("");
    assert!(
        broken_hover_value.contains("String getLastName()"),
        "{broken_hover}"
    );
    let broken_definition = client.request(
        "textDocument/definition",
        json!({"textDocument": {"uri": uri}, "position": position_at_byte(RESILIENT_SOURCE, broken_call)}),
    );
    let get_last_name_decl = RESILIENT_SOURCE
        .find("public String getLastName()")
        .unwrap()
        + "public String ".len();
    assert_eq!(
        broken_definition[0]["range"]["start"],
        position_at_byte(RESILIENT_SOURCE, get_last_name_decl),
        "{broken_definition}"
    );

    let symbols = client.request(
        "textDocument/documentSymbol",
        json!({"textDocument": {"uri": uri}}),
    );
    let all_symbols = symbols.to_string();
    for expected in ["Owner", "Use", "callChain", "alive"] {
        assert!(all_symbols.contains(expected), "{symbols}");
    }
    let alive_pos = position_at_byte(
        RESILIENT_SOURCE,
        RESILIENT_SOURCE.find("String alive()").unwrap() + "String ".len(),
    );
    let alive_symbol = symbols
        .as_array()
        .unwrap()
        .iter()
        .find(|symbol| symbol["name"] == "Use")
        .and_then(|symbol| {
            symbol["children"]
                .as_array()
                .and_then(|children| children.iter().find(|child| child["name"] == "alive"))
        })
        .unwrap_or_else(|| panic!("no alive symbol: {symbols}"));
    assert_eq!(
        alive_symbol["selectionRange"]["start"], alive_pos,
        "{alive_symbol}"
    );

    let semantic = client.request(
        "textDocument/semanticTokens/full",
        json!({"textDocument": {"uri": uri}}),
    );
    assert!(
        !semantic["data"].as_array().unwrap().is_empty(),
        "{semantic}"
    );

    let hints = client.request(
        "textDocument/inlayHint",
        json!({"textDocument": {"uri": uri}, "range": {
            "start": {"line": 0, "character": 0},
            "end": position_at_byte(RESILIENT_SOURCE, RESILIENT_SOURCE.len())
        }}),
    );
    let hint_text = hints.to_string();
    assert!(
        hints.as_array().unwrap().iter().any(|hint| hint["label"]
            .as_str()
            .is_some_and(|label| label.contains("List"))),
        "{hints} (all: {hint_text})"
    );

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn quickfixes_use_original_offsets_and_prefer_add_import() {
    let root = project_dir("quickfixes");
    let model_path = root.join("model").join("Person.java");
    std::fs::create_dir_all(model_path.parent().unwrap()).unwrap();
    std::fs::write(&model_path, "package model;\n\npublic class Person {}\n").unwrap();
    let use_path = root.join("app").join("Use.java");
    std::fs::create_dir_all(use_path.parent().unwrap()).unwrap();
    let text = "package app;\n\nimport java.util.List;\n\npublic class Use {\n    Person person;\n    void run() {\n        Map<String, String> s = null\n        person.\n    }\n}\n";
    std::fs::write(&use_path, text).unwrap();
    let uri = file_uri(&use_path);
    let mut client = Client::start();
    client.initialize(&root);
    let _ = client.open(&uri, text);
    let _ = client.request("workspace/symbol", json!({"query": ""}));
    let diagnostics = client.change(&uri, 2, text);
    let items = diagnostics.as_array().unwrap();
    assert!(
        items.iter().any(|item| item["code"] == "unresolved-type"),
        "{diagnostics}"
    );
    assert!(
        items.iter().all(|item| {
            let code = item["code"].as_str().unwrap_or("");
            !code.starts_with("unresolved-name") && code != "unresolved-method"
        }),
        "repair introduced follow-up unresolved diagnostics: {diagnostics}"
    );

    let person_byte = text.find("    Person person;").unwrap() + 5;
    let person_pos = position_at_byte(text, person_byte);
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": person_pos, "end": person_pos},
            "context": {"diagnostics": [], "only": ["quickfix"]}
        }),
    );
    let actions = actions.as_array().unwrap();
    let add_index = actions
        .iter()
        .position(|action| action["title"] == "Add import 'model.Person'")
        .unwrap_or_else(|| panic!("no add import: {actions:?}"));
    let create_index = actions
        .iter()
        .position(|action| {
            action["title"]
                .as_str()
                .is_some_and(|title| title.starts_with("Create class 'Person'"))
        })
        .unwrap_or_else(|| panic!("no create class: {actions:?}"));
    assert!(
        add_index < create_index,
        "Add import must come before Create class: {actions:?}"
    );
    assert_eq!(
        actions[add_index]["isPreferred"], true,
        "{:?}",
        actions[add_index]
    );

    // Add-import edits are anchored at the real import end, not shifted by
    // inserted repair tokens.
    let list_byte = text.find("Map<String, String>").unwrap() + 1;
    let list_pos = position_at_byte(text, list_byte);
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": list_pos, "end": list_pos},
            "context": {"diagnostics": [], "only": ["quickfix"]}
        }),
    );
    let edit = &actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["title"] == "Add import 'java.util.Map'")
        .unwrap_or_else(|| panic!("no java.util.Map import action: {actions:?}"))["edit"]["changes"]
        [&uri][0];
    assert_eq!(edit["newText"], "\nimport java.util.Map;");
    assert_eq!(edit["range"]["start"]["line"], 2);
    assert_eq!(
        edit["range"]["start"]["character"],
        "import java.util.List;".len()
    );

    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn closed_file_with_syntax_error_keeps_semantics() {
    let root = project_dir("closed-error");
    let broken_path = root.join("Broken.java");
    let broken_text = "package demo;\npublic class Broken {\n    public String label() { return \"x\"; }\n    void half() { other.call(). }\n}\n";
    std::fs::write(&broken_path, broken_text).unwrap();
    let use_path = root.join("Use.java");
    let use_text = "package demo;\npublic class Use {\n    Broken broken;\n    String run() { return broken.label().trim(); }\n}\n";
    std::fs::write(&use_path, use_text).unwrap();
    let uri = file_uri(&use_path);
    let mut client = Client::start();
    client.initialize(&root);
    // Wait until the background workspace scan has parsed the closed file.
    let _ = client.request("workspace/symbol", json!({"query": "Broken"}));
    let _ = client.open(&uri, use_text);
    let labels = completion_at(
        &mut client,
        &uri,
        use_text,
        byte_after(use_text, "broken.", 0),
    );
    assert!(
        labels.iter().any(|label| label == "label"),
        "closed file with a syntax error lost its semantic model: {labels:?}"
    );
    let labels = completion_at(
        &mut client,
        &uri,
        use_text,
        byte_after(use_text, "broken.label().", 0),
    );
    assert!(
        labels.iter().any(|label| label == "toUpperCase"),
        "closed file return types were lost: {labels:?}"
    );
    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn missing_semicolon_and_paren_report_at_previous_token() {
    let root = project_dir("missing-token-positions");
    let mut client = Client::start();
    client.initialize(&root);

    let semicolon_text = "package demo;\npublic class MissingSemicolon {\n    void run() {\n        String s = \"ok\".trim()\n        return;\n    }\n}\n";
    let semicolon_path = root.join("MissingSemicolon.java");
    std::fs::write(&semicolon_path, semicolon_text).unwrap();
    let diagnostics = client.open(&file_uri(&semicolon_path), semicolon_text);
    let errors: Vec<&Value> = diagnostics
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["severity"] == 1)
        .collect();
    assert_eq!(
        errors.len(),
        1,
        "one missing token is one error: {diagnostics}"
    );
    assert_eq!(errors[0]["message"], "';' expected", "{diagnostics}");
    let semicolon_end = byte_after(semicolon_text, ".trim()", 0);
    assert_eq!(
        errors[0]["range"]["start"],
        position_at_byte(semicolon_text, semicolon_end - 1),
        "{diagnostics}"
    );
    assert_eq!(
        errors[0]["range"]["end"],
        position_at_byte(semicolon_text, semicolon_end),
        "{diagnostics}"
    );

    let paren_text = "package demo;\npublic class MissingParen {\n    void run(boolean flag) {\n        if (flag\n            System.out.println(flag);\n    }\n}\n";
    let paren_path = root.join("MissingParen.java");
    std::fs::write(&paren_path, paren_text).unwrap();
    let diagnostics = client.open(&file_uri(&paren_path), paren_text);
    let errors: Vec<&Value> = diagnostics
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["severity"] == 1)
        .collect();
    assert_eq!(
        errors.len(),
        1,
        "one missing token is one error: {diagnostics}"
    );
    assert_eq!(errors[0]["message"], "')' expected", "{diagnostics}");
    let paren_end = byte_after(paren_text, "if (flag", 0);
    assert_eq!(
        errors[0]["range"]["start"],
        position_at_byte(paren_text, paren_end - 1),
        "{diagnostics}"
    );
    assert_eq!(
        errors[0]["range"]["end"],
        position_at_byte(paren_text, paren_end),
        "{diagnostics}"
    );

    client.close_document(&file_uri(&semicolon_path));
    client.close_document(&file_uri(&paren_path));
    client.shutdown();
}

#[test]
fn semantic_diagnostics_are_suppressed_only_for_the_broken_statement() {
    let root = project_dir("statement-scope");
    let path = root.join("Use.java");
    let text = "package demo;\npublic class Use {\n    void run(String owner) { String bad = 1; owner.getLastName(). }\n}\n";
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&uri, text);
    let items = diagnostics.as_array().unwrap();
    assert!(
        items.iter().any(|item| item["message"]
            .as_str()
            .unwrap()
            .starts_with("syntax error:")),
        "{diagnostics}"
    );
    let bad_pos = position_at_byte(text, text.find("bad").unwrap());
    assert!(
        items.iter().any(|item| {
            item["message"]
                .as_str()
                .unwrap()
                .contains("incompatible types")
                && item["range"]["start"]["line"] == bad_pos["line"]
        }),
        "semantic diagnostic on the same line was suppressed: {diagnostics}"
    );
    assert!(
        items.iter().all(|item| {
            let code = item["code"].as_str().unwrap_or("");
            !code.starts_with("unresolved-")
                && code != "not-initialized"
                && code != "checked-exception"
        }),
        "repair introduced follow-up semantic diagnostics: {diagnostics}"
    );
    client.close_document(&uri);
    client.shutdown();
}

#[test]
fn large_file_with_error_is_bounded_and_keeps_positions() {
    let root = project_dir("large");
    let path = root.join("Large.java");
    let mut text = String::from("package demo;\n\npublic class Large {\n");
    let methods = 5000usize;
    for index in 0..methods {
        if index == 2500 {
            text.push_str("    void broken(String owner) {\n        owner.getLastName().\n    }\n");
        } else {
            text.push_str(&format!(
                "    int method{index}(int value) {{ return value + {index}; }}\n"
            ));
        }
    }
    text.push_str("}\n");
    assert!(text.lines().count() > 5000);
    std::fs::write(&path, &text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    let started = Instant::now();
    let diagnostics = client.open(&uri, &text);
    let open_elapsed = started.elapsed();
    assert!(
        open_elapsed < Duration::from_millis(2000),
        "opening a large unfinished file took {open_elapsed:?}"
    );
    assert!(
        diagnostics
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["message"]
                .as_str()
                .unwrap()
                .starts_with("syntax error:")),
        "{diagnostics}"
    );
    let symbols = client.request(
        "textDocument/documentSymbol",
        json!({"textDocument": {"uri": uri}}),
    );
    let last_pos = position_at_byte(
        &text,
        byte_after(&text, "int method4999", 0) - "method4999".len(),
    );
    let last = symbols
        .as_array()
        .unwrap()
        .iter()
        .find(|symbol| symbol["name"] == "Large")
        .and_then(|symbol| {
            symbol["children"]
                .as_array()
                .and_then(|children| children.iter().find(|child| child["name"] == "method4999"))
        })
        .unwrap_or_else(|| panic!("missing last method"));
    assert_eq!(last["selectionRange"]["start"], last_pos, "{last}");
    client.close_document(&uri);
    client.shutdown();
}

const MODERN_JAVA_SOURCE: &str = r#"package modern;

import java.util.List;
import java.util.function.Function;
import module java.sql;
import static java.lang.Math.max;

record Point(int x, int y) {}
record Line(Point a, Point b) {}

sealed interface Shape permits Circle, Rect {}
record Circle(double r) implements Shape {}
record Rect(double w, double h) implements Shape {}
sealed interface Root permits OpenShape {}
non-sealed interface OpenShape extends Root {}
class Square implements OpenShape {
    private final int side;
    Square(int side) {
        if (side < 0) throw new IllegalArgumentException();
        super();
        this.side = side;
    }
}

class Features {
    String text = """
        hello
        world
        """;
    int f(Object o, Shape s) {
        var _ = text;
        int _ = 1;
        Runnable r = () -> { int _ = 2; };
        if (o instanceof Point(int x, int _)) {
            return max(x, 0);
        }
        int y = switch (s) {
            case Circle c when (c.r() > 0) -> 1;
            case Rect(double w, double h) when w > h -> 2;
            case Circle _ -> 3;
            case Rect _ -> 4;
        };
        int z = switch (o) {
            case Point p when p.x() > p.y() -> p.x();
            case java.lang.String q -> q.length();
            case int[] _ -> 0;
            case null -> -1;
            default -> 0;
        };
        List<String> names = List.of("a", "b");
        Function<String, Integer> len = String::length;
        return y + z + names.size() + len.apply("x");
    }
}
"#;

#[test]
fn modern_java_features_parse_without_syntax_errors() {
    let root = project_dir("modern");
    let path = root.join("Features.java");
    std::fs::write(&path, MODERN_JAVA_SOURCE).unwrap();
    let uri = file_uri(&path);
    let fake_jdk = root.join("builtin-only-jdk");
    std::fs::create_dir_all(fake_jdk.join("lib")).unwrap();
    std::fs::write(fake_jdk.join("lib/modules"), b"not a jimage").unwrap();
    let fake_jdk_env = fake_jdk.to_string_lossy().into_owned();
    let mut client = Client::start_with_env(&[("ARRO_JLS_JDK_HOME", &fake_jdk_env)]);
    client.initialize(&root);
    let _ = client.request("workspace/symbol", json!({"query": "__probe_404__"}));
    let diagnostics = client.open(&uri, MODERN_JAVA_SOURCE);
    let errors: Vec<&Value> = diagnostics
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["severity"].as_u64() == Some(1))
        .collect();
    assert!(errors.is_empty(), "{diagnostics}");
    let hover = client.request(
        "textDocument/hover",
        json!({"textDocument": {"uri": uri}, "position": position_at_byte(
            MODERN_JAVA_SOURCE,
            MODERN_JAVA_SOURCE.find("c.r() > 0").unwrap() + 1
        )}),
    );
    let hover_value = hover["contents"]["value"].as_str().unwrap_or("");
    assert!(hover_value.contains("Circle c"), "{hover}");
}

#[test]
fn compact_source_file_and_module_import_have_no_errors() {
    let root = project_dir("compact");
    let compact_source = "void main() {\n    System.out.println(\"hello\");\n}\n";
    let path = root.join("Main.java");
    std::fs::write(&path, compact_source).unwrap();
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&file_uri(&path), compact_source);
    assert!(
        diagnostics
            .as_array()
            .unwrap()
            .iter()
            .all(|d| d["severity"].as_u64() != Some(1)),
        "{diagnostics}"
    );
    let module_source =
        "import module java.base;\n\nclass UsesModule {\n    java.util.List<String> values;\n}\n";
    let module_path = root.join("UsesModule.java");
    std::fs::write(&module_path, module_source).unwrap();
    let diagnostics = client.open(&file_uri(&module_path), module_source);
    assert!(
        diagnostics
            .as_array()
            .unwrap()
            .iter()
            .all(|d| d["severity"].as_u64() != Some(1)),
        "{diagnostics}"
    );
}

#[test]
fn frequent_real_semantic_errors_are_reported() {
    let root = project_dir("errors");
    let mut client = Client::start();
    client.initialize(&root);
    let _ = client.request("workspace/symbol", json!({"query": "__probe_404__"}));
    let cases: &[(&str, &str, &str)] = &[
        (
            "Ambiguous.java",
            "class Ambiguous { void h(int a, long b) {} void h(long a, int b) {} void f() { h(1, 1); } }",
            "ambiguous",
        ),
        (
            "PatternScope.java",
            "class PatternScope { void f(Object o) { if (o instanceof String s || s.isEmpty()) {} } }",
            "s",
        ),
        (
            "PatternElse.java",
            "class PatternElse { void f(Object o) { if (o instanceof String s) {} else { s.length(); } } }",
            "s",
        ),
        (
            "SwitchNull.java",
            "class SwitchNull { int f(Object o) { return switch (o) { case null -> 0; case String s -> 1; }; } }",
            "does not cover",
        ),
        (
            "WildcardAdd.java",
            "import java.util.*; class WildcardAdd { List<? super Integer> l; void f() { l.add(new Object()); } }",
            "no suitable",
        ),
        (
            "InnerEnclosing.java",
            "class Outer { class Inner {} } class InnerEnclosing { Outer.Inner i = new Outer.Inner(); }",
            "enclosing instance",
        ),
        (
            "AnonGeneric.java",
            "class Box<T> {} class AnonGeneric { Box<String> x = new Box<Integer>() {}; }",
            "incompatible",
        ),
        (
            "MethodBound.java",
            "class MethodBound { <T extends Number> void f() {} void g() { this.<String>f(); } }",
            "not within bounds",
        ),
        (
            "IntersectionBound.java",
            "interface I {} class A {} class IntersectionBound { <T extends A & I> void f(T t) {} void g() { f(new A()); } }",
            "no suitable",
        ),
    ];
    for (name, source, expected) in cases {
        let path = root.join(name);
        std::fs::write(&path, source).unwrap();
        let diagnostics = client.open(&file_uri(&path), source);
        let messages: Vec<&str> = diagnostics
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["severity"].as_u64() == Some(1))
            .filter_map(|d| d["message"].as_str())
            .collect();
        assert!(
            messages.iter().any(|message| message.contains(expected)),
            "{name}: {diagnostics}"
        );
    }
}
