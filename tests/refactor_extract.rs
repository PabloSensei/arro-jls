//! LSP tests for Extract Method on expressions and for the refactoring menu
//! entries across caret and selection shapes.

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
        let exe = env!("CARGO_BIN_EXE_arro-jls");
        let mut command = Command::new(exe);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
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
            let _ = self.reader.read_line(&mut line).unwrap();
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
        assert!(result["capabilities"]["codeActionProvider"].is_object());
        self.notify("initialized", json!({}));
        let _ = self.request("workspace/symbol", json!({"query": "__ready__"}));
    }

    fn open(&mut self, uri: &str, text: &str) {
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument": {"uri": uri, "languageId": "java", "version": 1, "text": text}}),
        );
        loop {
            let message = self.recv();
            if message["method"] == "textDocument/publishDiagnostics"
                && message["params"]["uri"] == uri
            {
                break;
            }
        }
    }

    fn shutdown(mut self) {
        let _ = self.request("shutdown", Value::Null);
        self.notify("exit", Value::Null);
        let _ = self.child.wait();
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
        .join("refactor-extract-lsp")
        .join(name);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn position_at(text: &str, byte: usize) -> Value {
    let byte = byte.min(text.len());
    let before = &text[..byte];
    let line = before.bytes().filter(|b| *b == b'\n').count();
    let start = before.rfind('\n').map_or(0, |i| i + 1);
    json!({"line": line, "character": before[start..].encode_utf16().count()})
}

fn offset_at(text: &str, position: &Value) -> usize {
    let line = position["line"].as_u64().unwrap_or(0) as usize;
    let character = position["character"].as_u64().unwrap_or(0) as usize;
    let mut current_line = 0usize;
    let mut offset = 0usize;
    for (index, byte) in text.bytes().enumerate() {
        if byte == b'\n' {
            if current_line == line {
                break;
            }
            current_line += 1;
            offset = index + 1;
        }
    }
    let line_text = &text[offset..];
    let line_text = line_text.split('\n').next().unwrap_or("");
    let mut units = 0usize;
    let mut byte_offset = 0usize;
    for ch in line_text.chars() {
        if units >= character {
            break;
        }
        units += ch.len_utf16();
        byte_offset += ch.len_utf8();
    }
    offset + byte_offset
}

fn range_for_bytes(text: &str, start: usize, end: usize) -> Value {
    json!({
        "start": position_at(text, start),
        "end": position_at(text, end)
    })
}

fn range_for(text: &str, needle: &str, occurrence: usize, lead: usize, trail: usize) -> Value {
    let mut from = 0usize;
    let mut found = None;
    for index in 0..=occurrence {
        let at = text[from..]
            .find(needle)
            .unwrap_or_else(|| panic!("missing {needle:?} #{occurrence}"));
        let absolute = from + at;
        if index == occurrence {
            found = Some(absolute);
        } else {
            from = absolute + 1;
        }
    }
    let start = found.unwrap();
    range_for_bytes(
        text,
        start.saturating_sub(lead),
        (start + needle.len() + trail).min(text.len()),
    )
}

fn context(uri: &str, range: &Value) -> Value {
    json!({
        "textDocument": {"uri": uri},
        "range": range,
        "context": {"diagnostics": []}
    })
}

fn apply_edits(text: &str, edits: &[Value]) -> String {
    let mut ranges: Vec<(usize, usize, String)> = edits
        .iter()
        .map(|edit| {
            (
                offset_at(text, &edit["range"]["start"]),
                offset_at(text, &edit["range"]["end"]),
                edit["newText"].as_str().unwrap_or("").to_owned(),
            )
        })
        .collect();
    ranges.sort_by_key(|range| (range.0, range.1));
    let mut out = text.to_owned();
    for (start, end, new_text) in ranges.into_iter().rev() {
        out.replace_range(start..end.min(out.len()), &new_text);
    }
    out
}

fn edits_for<'a>(edit: &'a Value, uri: &str) -> &'a Vec<Value> {
    edit["changes"][uri]
        .as_array()
        .or_else(|| {
            edit["documentChanges"]
                .as_array()?
                .iter()
                .find(|operation| {
                    operation
                        .pointer("/textDocument/uri")
                        .and_then(Value::as_str)
                        == Some(uri)
                })?
                .get("edits")?
                .as_array()
        })
        .unwrap_or_else(|| panic!("no edits for {uri}: {edit}"))
}

fn extract_edit(client: &mut Client, uri: &str, text: &str, range: Value, command: &str) -> Value {
    let reply = client.request(
        "java/getRefactorEdit",
        json!({
            "command": command,
            "commandArguments": [],
            "context": context(uri, &range),
            "options": {"tabSize": 4, "insertSpaces": true}
        }),
    );
    let _ = text;
    reply
}

fn extract_method_text(client: &mut Client, uri: &str, text: &str, range: Value) -> String {
    let reply = extract_edit(client, uri, text, range, "extractMethod");
    assert!(reply.get("errorMessage").is_none(), "{reply}");
    apply_edits(text, edits_for(&reply["edit"], uri))
}

fn action_titles(actions: &Value) -> Vec<String> {
    actions
        .as_array()
        .into_iter()
        .flatten()
        .map(|action| {
            format!(
                "{}|{}",
                action["kind"].as_str().unwrap_or(""),
                action["title"].as_str().unwrap_or("")
            )
        })
        .collect()
}

fn has_action(actions: &Value, kind: &str, title_part: &str) -> bool {
    actions.as_array().into_iter().flatten().any(|action| {
        action["kind"].as_str().is_some_and(|k| k.starts_with(kind))
            && action["title"]
                .as_str()
                .is_some_and(|t| t.contains(title_part))
    })
}

fn refactor_actions(client: &mut Client, uri: &str, range: &Value) -> Value {
    client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": range,
            "context": {"diagnostics": [], "only": ["refactor"]}
        }),
    )
}

#[test]
fn extract_method_from_expression_code_action_edit_and_selections() {
    let root = project_dir("expression");
    let source = "package demo;\n\npublic class OwnerController {\n    String findPaginatedForOwnersLastName(int page, String lastName) { return lastName + page; }\n\n    String processFindForm(int page, String lastName) {\n        String result =  findPaginatedForOwnersLastName(page, lastName) ;\n        return result;\n    }\n\n    String nested(int a, String b) {\n        return String.valueOf(inner(a + 1, b));\n    }\n\n    String inner(int a, String b) { return b + a; }\n}\n";
    let path = root.join("OwnerController.java");
    std::fs::write(&path, source).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    client.open(&uri, source);

    let expr = "findPaginatedForOwnersLastName(page, lastName)";
    let range = range_for(source, expr, 0, 0, 0);
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": range,
            "context": {"diagnostics": [], "only": ["refactor.extract"]}
        }),
    );
    let action = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["kind"] == "refactor.extract.function")
        .unwrap_or_else(|| panic!("no extract method action: {actions}"));
    assert!(action["title"].as_str().unwrap().contains("Extract method"));
    let uri_edits = edits_for(&action["edit"], &uri);
    let updated = apply_edits(source, uri_edits);
    assert!(
        updated.contains("private String extracted(int page, String lastName) {"),
        "{updated}"
    );
    assert!(
        updated.contains("return findPaginatedForOwnersLastName(page, lastName);"),
        "{updated}"
    );
    assert!(updated.contains("extracted(page, lastName)"), "{updated}");
    assert!(updated.contains("private ") && updated.contains("extracted("));

    // A selection with spaces around the expression asks for the same method.
    let spaced = " findPaginatedForOwnersLastName(page, lastName) ";
    let spaced_range = range_for(source, spaced, 0, 0, 0);
    let updated = extract_method_text(&mut client, &uri, source, spaced_range);
    assert!(updated.contains("extracted(page, lastName)"), "{updated}");
    let reply = extract_edit(&mut client, &uri, source, range.clone(), "extractMethod");
    assert_eq!(reply["command"]["command"], "java.action.rename");
    assert!(reply.get("errorMessage").is_none(), "{reply}");

    // With only a caret the enclosing expressions are listed, innermost first.
    let caret_at = source.find("inner(a + 1, b)").unwrap() + "inner(".len() + 1;
    let caret =
        json!({"start": position_at(source, caret_at), "end": position_at(source, caret_at)});
    let listed = client.request(
        "java/inferSelection",
        json!({"command": "extractMethod", "context": context(&uri, &caret)}),
    );
    let listed = listed.as_array().unwrap();
    let texts: Vec<&str> = listed
        .iter()
        .map(|entry| {
            let offset = entry["offset"].as_u64().unwrap() as usize;
            let length = entry["length"].as_u64().unwrap() as usize;
            &source[offset..offset + length]
        })
        .collect();
    assert!(texts.contains(&"inner(a + 1, b)"), "{texts:?}");
    assert!(
        texts.contains(&"String.valueOf(inner(a + 1, b))"),
        "{texts:?}"
    );
    let inner_pos = texts
        .iter()
        .position(|text| *text == "inner(a + 1, b)")
        .unwrap();
    let outer_pos = texts
        .iter()
        .position(|text| *text == "String.valueOf(inner(a + 1, b))")
        .unwrap();
    assert!(inner_pos < outer_pos, "{texts:?}");

    // Refactor This at a caret inside the expression still offers the action.
    let caret_range =
        json!({"start": position_at(source, caret_at), "end": position_at(source, caret_at)});
    let actions = refactor_actions(&mut client, &uri, &caret_range);
    assert!(
        has_action(&actions, "refactor.extract.function", "Extract method"),
        "{:?}",
        action_titles(&actions)
    );

    // The old `extract` test shape also lists variable expressions at a caret.
    let call_at = source.find("findPaginatedForOwnersLastName(page").unwrap() + 2;
    let caret = json!({"start": position_at(source, call_at), "end": position_at(source, call_at)});
    let listed = client.request(
        "java/inferSelection",
        json!({"command": "extractVariable", "context": context(&uri, &caret)}),
    );
    assert!(
        listed.as_array().unwrap().iter().any(|entry| {
            let offset = entry["offset"].as_u64().unwrap() as usize;
            let length = entry["length"].as_u64().unwrap() as usize;
            &source[offset..offset + length] == expr
        }),
        "{listed}"
    );
    client.shutdown();
}

#[test]
fn extract_method_generics_imports_type_variables_and_name_conflicts() {
    let root = project_dir("generics");
    let source = "package demo;\n\npublic class Generic {\n    java.util.List<String> make(int page, String last) { return java.util.List.of(last + page); }\n\n    Object run(int page, String last) {\n        java.util.List<String> xs = make(page, last);\n        return xs.get(0);\n    }\n\n    <U extends Number> U pick(U a, U b) { return a; }\n\n    <U extends Number> U run2(U value) {\n        return pick(value, value);\n    }\n}\n";
    let path = root.join("Generic.java");
    std::fs::write(&path, source).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    client.open(&uri, source);

    let updated = extract_method_text(
        &mut client,
        &uri,
        source,
        range_for(source, "make(page, last)", 0, 0, 0),
    );
    assert!(updated.contains("import java.util.List;"), "{updated}");
    assert!(
        updated.contains("private List<String> extracted(int page, String last) {"),
        "{updated}"
    );
    assert!(updated.contains("return make(page, last);"), "{updated}");
    assert!(
        updated.contains("java.util.List<String> xs = extracted(page, last);"),
        "{updated}"
    );

    let updated = extract_method_text(
        &mut client,
        &uri,
        source,
        range_for(source, "pick(value, value)", 0, 0, 0),
    );
    assert!(
        updated.contains("private <U extends Number> U extracted(U value) {"),
        "{updated}"
    );
    assert!(updated.contains("return pick(value, value);"), "{updated}");
    client.shutdown();
}

#[test]
fn extract_method_name_conflict_uses_next_free_name() {
    let root = project_dir("conflict");
    let source = "package demo;\n\npublic class Conflict {\n    int conflict(int value) {\n        int extracted = 4;\n        return extracted + value;\n    }\n\n    void extracted() {}\n}\n";
    let path = root.join("Conflict.java");
    std::fs::write(&path, source).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    client.open(&uri, source);
    let updated = extract_method_text(
        &mut client,
        &uri,
        source,
        range_for(source, "extracted + value", 0, 0, 0),
    );
    assert!(
        updated.contains("private int extracted2(int value, int extracted) {"),
        "{updated}"
    );
    assert!(updated.contains("return extracted + value;"), "{updated}");
    assert!(
        updated.contains("return extracted2(value, extracted);"),
        "{updated}"
    );
    client.shutdown();
}

#[test]
fn extract_method_static_context_lambda_field_and_constructor() {
    let root = project_dir("context");
    let source = "package demo;\n\nimport java.util.function.Supplier;\n\npublic class Context {\n    static int statField = 3;\n    int instField = 4;\n    static int scompute(int n) { return n + 1; }\n    int compute(int n) { return n + 2; }\n    String format(String name) { return name + instField; }\n    static int sinit = scompute(1);\n    int init = compute(2);\n    Supplier<String> instSup = () -> format(\"x\");\n    Context(int n) { this(scompute(n), n); }\n    Context(int a, int b) {}\n\n    static void stat(int n) {\n        System.out.println(statField + n);\n    }\n\n    void inst(String name) {\n        Runnable r = () -> System.out.println(name);\n        r.run();\n    }\n\n    static Supplier<Integer> sup = () -> scompute(3);\n}\n";
    let path = root.join("Context.java");
    std::fs::write(&path, source).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    client.open(&uri, source);

    let updated = extract_method_text(
        &mut client,
        &uri,
        source,
        range_for(source, "scompute(1)", 0, 0, 0),
    );
    assert!(
        updated.contains("private static int extracted() {"),
        "{updated}"
    );
    assert!(
        updated.contains("static int sinit = extracted();"),
        "{updated}"
    );

    let updated = extract_method_text(
        &mut client,
        &uri,
        source,
        range_for(source, "compute(2)", 0, 0, 0),
    );
    assert!(updated.contains("private int extracted() {"), "{updated}");
    assert!(updated.contains("int init = extracted();"), "{updated}");

    let updated = extract_method_text(
        &mut client,
        &uri,
        source,
        range_for(source, "scompute(n)", 0, 0, 0),
    );
    assert!(
        updated.contains("private static int extracted(int n) {"),
        "{updated}"
    );
    assert!(updated.contains("this(extracted(n), n);"), "{updated}");

    let updated = extract_method_text(
        &mut client,
        &uri,
        source,
        range_for(source, "statField + n", 0, 0, 0),
    );
    assert!(
        updated.contains("private static int extracted(int n) {"),
        "{updated}"
    );
    assert!(updated.contains("return statField + n;"), "{updated}");

    let updated = extract_method_text(
        &mut client,
        &uri,
        source,
        range_for(source, "System.out.println(name)", 0, 0, 0),
    );
    assert!(
        updated.contains("private void extracted(String name) {"),
        "{updated}"
    );
    assert!(updated.contains("() -> extracted(name)"), "{updated}");

    let updated = extract_method_text(
        &mut client,
        &uri,
        source,
        range_for(source, "scompute(3)", 0, 0, 0),
    );
    assert!(
        updated.contains("private static int extracted() {"),
        "{updated}"
    );
    assert!(updated.contains("() -> extracted()"), "{updated}");

    let updated = extract_method_text(
        &mut client,
        &uri,
        source,
        range_for(source, "format(\"x\")", 0, 0, 0),
    );
    assert!(
        updated.contains("private String extracted() {"),
        "{updated}"
    );
    assert!(updated.contains("() -> extracted()"), "{updated}");
    client.shutdown();
}

#[test]
fn extract_method_checked_exceptions_and_imports() {
    let root = project_dir("throws");
    let source = "package demo;\n\npublic class Throws {\n    static String load(String name) throws java.io.IOException { return name; }\n\n    static String run(String name) throws java.io.IOException {\n        return load(name);\n    }\n\n    static String caught(String name) {\n        try {\n            return load(name);\n        } catch (java.io.IOException e) {\n            return \"\";\n        }\n    }\n\n    static class Box {\n        Box(String name) throws java.io.IOException {}\n    }\n\n    static Box make(String name) throws java.io.IOException {\n        return new Box(name);\n    }\n}\n";
    let path = root.join("Throws.java");
    std::fs::write(&path, source).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    client.open(&uri, source);

    let updated = extract_method_text(
        &mut client,
        &uri,
        source,
        range_for(source, "load(name)", 0, 0, 0),
    );
    assert!(updated.contains("import java.io.IOException;"), "{updated}");
    assert!(
        updated.contains("private static String extracted(String name) throws IOException {"),
        "{updated}"
    );
    assert!(updated.contains("return extracted(name);"), "{updated}");

    let updated = extract_method_text(
        &mut client,
        &uri,
        source,
        range_for(source, "load(name)", 1, 0, 0),
    );
    assert!(
        updated.contains("private static String extracted(String name) throws IOException {"),
        "{updated}"
    );
    assert!(
        updated.contains("try {\n            return extracted(name);"),
        "{updated}"
    );

    let updated = extract_method_text(
        &mut client,
        &uri,
        source,
        range_for(source, "new Box(name)", 0, 0, 0),
    );
    assert!(
        updated.contains("private static Box extracted(String name) throws IOException {"),
        "{updated}"
    );
    assert!(updated.contains("return new Box(name);"), "{updated}");
    assert!(updated.contains("return extracted(name);"), "{updated}");
    client.shutdown();
}

#[test]
fn extract_method_refuses_impossible_selections() {
    let root = project_dir("refuse");
    let source = "package demo;\n\npublic class Refuse {\n    int field = 1;\n\n    void bad(int x) {\n        x = 3;\n        System.out.println(x = 4);\n        System.out.println(x++);\n    }\n\n    @SuppressWarnings(\"x\")\n    void ann() {}\n\n    void sw(int x) {\n        switch (x) {\n            case 1: break;\n            default: break;\n        }\n    }\n\n    void ret(int x) {\n        return;\n    }\n}\n";
    let path = root.join("Refuse.java");
    std::fs::write(&path, source).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    client.open(&uri, source);

    let error_for = |client: &mut Client, range: Value| -> String {
        let reply = extract_edit(client, &uri, source, range, "extractMethod");
        reply
            .get("errorMessage")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("expected refusal: {reply}"))
            .to_owned()
    };

    let at = source.find("x = 3").unwrap();
    let error = error_for(&mut client, range_for_bytes(source, at, at + 1));
    assert!(error.to_lowercase().contains("assignment"), "{error}");

    let error = error_for(&mut client, range_for(source, "x = 4", 0, 0, 0));
    assert!(error.to_lowercase().contains("local"), "{error}");

    let error = error_for(&mut client, range_for(source, "x++", 0, 0, 0));
    assert!(error.to_lowercase().contains("local"), "{error}");

    let error = error_for(&mut client, range_for(source, "\"x\"", 0, 0, 0));
    assert!(error.to_lowercase().contains("annotation"), "{error}");

    let at = source.find("case 1").unwrap() + "case ".len();
    let error = error_for(&mut client, range_for_bytes(source, at, at + 1));
    assert!(error.to_lowercase().contains("case"), "{error}");

    let error = error_for(&mut client, range_for(source, "int field = 1;", 0, 0, 0));
    assert!(
        error.to_lowercase().contains("method") || error.to_lowercase().contains("statement"),
        "{error}"
    );
    let actions = refactor_actions(
        &mut client,
        &uri,
        &range_for(source, "int field = 1;", 0, 0, 0),
    );
    assert!(
        !has_action(&actions, "refactor.extract.function", "Extract method"),
        "{:?}",
        action_titles(&actions)
    );

    let error = error_for(&mut client, range_for(source, "return;", 0, 0, 0));
    assert!(error.to_lowercase().contains("return"), "{error}");
    client.shutdown();
}

#[test]
fn refactor_menu_entries_on_caret_expression_statement_and_spaced_selections() {
    let root = project_dir("menu");
    let source = "package demo;\n\npublic class Menu {\n    private static final int LIMIT = 40 + 2;   \n    private int field;\n\n    int add(int a, int b) { return a + b; }\n\n    void log(String message) {\n        System.out.println(message);\n    }\n\n    int run(int page, String name) {\n        int total =  page + 1 ;\n        String message = name + total;\n        System.out.println(message);\n        int doubled = total * 2;\n        System.out.println(\"value: \" + doubled);\n        log(message) ;\n        int copy = LIMIT + 1;\n        return  5 ;\n    }\n\n    static class Inner {\n        int f() { return 1; }\n    }\n}\n";
    let path = root.join("Menu.java");
    std::fs::write(&path, source).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    client.open(&uri, source);

    let expr_range = range_for(source, "page + 1", 0, 0, 0);
    let expr_spaced = range_for(source, " page + 1 ", 0, 0, 0);
    let expr_caret_at = source.find("page + 1").unwrap() + 1;
    let expr_caret = range_for_bytes(source, expr_caret_at, expr_caret_at);

    for (label, range) in [
        ("caret", expr_caret.clone()),
        ("selection", expr_range.clone()),
        ("spaced selection", expr_spaced.clone()),
    ] {
        let actions = refactor_actions(&mut client, &uri, &range);
        let titles = action_titles(&actions);
        assert!(
            has_action(&actions, "refactor.extract.variable", "Extract variable"),
            "{label}: {titles:?}"
        );
        assert!(
            has_action(&actions, "refactor.extract.variable", "all occurrences"),
            "{label}: {titles:?}"
        );
        assert!(
            has_action(&actions, "refactor.extract.function", "Extract method"),
            "{label}: {titles:?}"
        );
        assert!(
            has_action(
                &actions,
                "refactor.introduce.parameter",
                "Introduce Parameter"
            ),
            "{label}: {titles:?}"
        );
        assert!(
            has_action(&actions, "refactor.extract.field", "Extract Field"),
            "{label}: {titles:?}"
        );
    }

    // Statement selection and a selection padded with spaces.
    let statement_range = range_for(source, "System.out.println(message);", 1, 0, 0);
    let statement_line_at = source.find("System.out.println(message);").unwrap();
    let statement_line_start = source[..statement_line_at].rfind('\n').unwrap() + 1;
    let statement_padded = range_for_bytes(
        source,
        statement_line_start,
        source.find("System.out.println(message);").unwrap() + "System.out.println(message);".len(),
    );
    for (label, range) in [
        ("statement", statement_range.clone()),
        ("padded statement", statement_padded.clone()),
    ] {
        let actions = refactor_actions(&mut client, &uri, &range);
        assert!(
            has_action(&actions, "refactor.extract.function", "Extract method"),
            "{label}: {:?}",
            action_titles(&actions)
        );
    }

    // Several statements.
    let several = "int doubled = total * 2;\n        System.out.println(\"value: \" + doubled);";
    let several_range = range_for(source, several, 0, 0, 0);
    let actions = refactor_actions(&mut client, &uri, &several_range);
    assert!(
        has_action(&actions, "refactor.extract.function", "Extract method"),
        "{:?}",
        action_titles(&actions)
    );
    let updated = extract_method_text(&mut client, &uri, source, several_range);
    assert!(
        updated.contains("private void extracted(int total) {"),
        "{updated}"
    );

    // Literal selection, literal with spaces, and caret on a literal.
    let literal_range = range_for(source, "5", 0, 0, 0);
    let literal_spaced = range_for(source, " 5 ", 0, 0, 0);
    let literal_caret_at = source.find(" 5 ").unwrap() + 1;
    let literal_caret = range_for_bytes(source, literal_caret_at, literal_caret_at);
    for (label, range) in [
        ("literal", literal_range.clone()),
        ("spaced literal", literal_spaced.clone()),
        ("literal caret", literal_caret.clone()),
    ] {
        let actions = refactor_actions(&mut client, &uri, &range);
        assert!(
            has_action(&actions, "refactor.extract.constant", "Extract constant"),
            "{label}: {:?}",
            action_titles(&actions)
        );
        assert!(
            has_action(&actions, "refactor.extract.variable", "Extract variable"),
            "{label}: {:?}",
            action_titles(&actions)
        );
        assert!(
            has_action(&actions, "refactor.extract.function", "Extract method"),
            "{label}: {:?}",
            action_titles(&actions)
        );
    }

    let literal_listed = client.request(
        "java/inferSelection",
        json!({"command": "extractConstant", "context": context(&uri, &literal_caret)}),
    );
    assert!(
        literal_listed.as_array().unwrap().iter().any(|entry| {
            let offset = entry["offset"].as_u64().unwrap() as usize;
            let length = entry["length"].as_u64().unwrap() as usize;
            &source[offset..offset + length] == "5"
        }),
        "{literal_listed}"
    );
    let spaced_listed = client.request(
        "java/inferSelection",
        json!({"command": "extractMethod", "context": context(&uri, &expr_spaced)}),
    );
    let spaced_entries = spaced_listed.as_array().unwrap();
    assert!(!spaced_entries.is_empty(), "{spaced_listed}");
    let trimmed_offset = spaced_entries[0]["offset"].as_u64().unwrap() as usize;
    let trimmed_length = spaced_entries[0]["length"].as_u64().unwrap() as usize;
    assert_eq!(
        &source[trimmed_offset..trimmed_offset + trimmed_length],
        "page + 1"
    );

    // Local variable declaration: Extract Method keeps the declaration and
    // returns the initializer's value, alongside Inline Variable and Convert to field.
    let decl = "int total =  page + 1 ;";
    let decl_range = range_for(source, decl, 0, 0, 0);
    let actions = refactor_actions(&mut client, &uri, &decl_range);
    assert!(
        has_action(&actions, "refactor.extract.function", "Extract method"),
        "{:?}",
        action_titles(&actions)
    );
    let updated = extract_method_text(&mut client, &uri, source, decl_range.clone());
    assert!(
        updated.contains("int total =  extracted(page)"),
        "{updated}"
    );
    assert!(
        updated.contains("private int extracted(int page) {"),
        "{updated}"
    );
    assert!(updated.contains("return page + 1;"), "{updated}");
    let name_at = source.find("int total").unwrap() + "int ".len() + 1;
    let name_caret = range_for_bytes(source, name_at, name_at);
    for (label, range) in [
        ("declaration", decl_range.clone()),
        (
            "declaration spaces",
            range_for(source, " int total =  page + 1 ;", 0, 0, 0),
        ),
        ("declaration caret", name_caret),
    ] {
        let actions = refactor_actions(&mut client, &uri, &range);
        assert!(
            has_action(&actions, "refactor.inline", "Inline variable 'total'"),
            "{label}: {:?}",
            action_titles(&actions)
        );
        let convert = actions.as_array().unwrap().iter().any(|action| {
            action["kind"] == "refactor.extract.field"
                && action["title"]
                    .as_str()
                    .is_some_and(|title| title.contains("Convert to field"))
                && action["command"]["arguments"][0] == "convertVariableToField"
        });
        assert!(convert, "{label}: {:?}", action_titles(&actions));
    }

    // Call expression and call statement: inline method and extract method.
    let call_caret_at = source.find("log(message)").unwrap() + 1;
    let call_caret = range_for_bytes(source, call_caret_at, call_caret_at);
    let call_range = range_for(source, "log(message)", 0, 0, 0);
    let call_spaced = range_for(source, " log(message) ", 0, 0, 0);
    let call_statement = range_for(source, "log(message) ;", 0, 0, 0);
    for (label, range) in [
        ("call caret", call_caret),
        ("call expression", call_range),
        ("call spaced", call_spaced),
        ("call statement", call_statement),
    ] {
        let actions = refactor_actions(&mut client, &uri, &range);
        assert!(
            has_action(&actions, "refactor.inline", "Inline method 'log'"),
            "{label}: {:?}",
            action_titles(&actions)
        );
        assert!(
            has_action(&actions, "refactor.extract.function", "Extract method"),
            "{label}: {:?}",
            action_titles(&actions)
        );
    }

    // Method signature with spaces around the selection offers Change Signature.
    let sig_line = "    int add(int a, int b) { return a + b; }\n";
    let sig_start = source.find(sig_line).unwrap();
    let sig_range = range_for_bytes(source, sig_start, sig_start + sig_line.len() - 1);
    let sig_spaced = range_for(source, " int add(int a, int b) ", 0, 0, 0);
    for (label, range) in [("signature", sig_range), ("signature spaces", sig_spaced)] {
        let actions = refactor_actions(&mut client, &uri, &range);
        assert!(
            has_action(&actions, "refactor.change.signature", "Change Signature"),
            "{label}: {:?}",
            action_titles(&actions)
        );
        let info = client.request("java/getChangeSignatureInfo", context(&uri, &range));
        assert_eq!(info["methodName"], "add", "{label}: {info}");
    }

    // Class declaration with spaces around the selection offers Extract Interface.
    let inner_line = "    static class Inner {\n";
    let inner_start = source.find(inner_line).unwrap();
    let inner_header_end = source.find("static class Inner").unwrap() + "static class Inner".len();
    let inner_spaced = range_for_bytes(
        source,
        source.find("static class Inner").unwrap() - 1,
        inner_header_end + 1,
    );
    let _ = inner_start;
    let actions = refactor_actions(&mut client, &uri, &inner_spaced);
    assert!(
        has_action(&actions, "refactor.extract.interface", "Extract Interface"),
        "{:?}",
        action_titles(&actions)
    );
    let status = client.request(
        "java/checkExtractInterfaceStatus",
        context(&uri, &inner_spaced),
    );
    assert_eq!(status["subTypeName"], "Inner", "{status}");

    // Constant field declarations: inline constant and no bogus Extract Method.
    let field_decl = "private static final int LIMIT = 40 + 2;   ";
    let field_range = range_for(source, field_decl, 0, 0, 0);
    let field_name_at = source.find("LIMIT =").unwrap() + 1;
    let field_caret = range_for_bytes(source, field_name_at, field_name_at);
    for (label, range) in [
        ("field declaration", field_range.clone()),
        (
            "field declaration spaces",
            range_for(source, " private static final int LIMIT = 40 + 2;", 0, 0, 0),
        ),
        ("field name caret", field_caret),
    ] {
        let actions = refactor_actions(&mut client, &uri, &range);
        assert!(
            has_action(&actions, "refactor.inline", "Inline constant 'LIMIT'"),
            "{label}: {:?}",
            action_titles(&actions)
        );
        assert!(
            !has_action(&actions, "refactor.extract.function", "Extract method"),
            "{label}: {:?}",
            action_titles(&actions)
        );
    }

    // The other extract refactorings accept selection ranges with spaces.
    let var_reply = extract_edit(
        &mut client,
        &uri,
        source,
        expr_spaced.clone(),
        "extractVariable",
    );
    assert!(var_reply.get("errorMessage").is_none(), "{var_reply}");
    let updated = apply_edits(source, edits_for(&var_reply["edit"], &uri));
    assert!(updated.contains("var extracted = page + 1;"), "{updated}");

    let literal_reply = extract_edit(
        &mut client,
        &uri,
        source,
        literal_spaced.clone(),
        "extractConstant",
    );
    assert!(
        literal_reply.get("errorMessage").is_none(),
        "{literal_reply}"
    );
    let updated = apply_edits(source, edits_for(&literal_reply["edit"], &uri));
    assert!(
        updated.contains("private static final int CONSTANT = 5;"),
        "{updated}"
    );

    let field_reply = extract_edit(
        &mut client,
        &uri,
        source,
        expr_spaced.clone(),
        "extractField",
    );
    assert!(field_reply.get("errorMessage").is_none(), "{field_reply}");
    let updated = apply_edits(source, edits_for(&field_reply["edit"], &uri));
    assert!(updated.contains("private int extracted;"), "{updated}");
    assert!(updated.contains("(this.extracted = page + 1)"), "{updated}");

    let param_reply = extract_edit(
        &mut client,
        &uri,
        source,
        expr_spaced.clone(),
        "introduceParameter",
    );
    assert!(param_reply.get("errorMessage").is_none(), "{param_reply}");
    let updated = apply_edits(source, edits_for(&param_reply["edit"], &uri));
    assert!(updated.contains("int param"), "{updated}");

    let convert_reply = extract_edit(
        &mut client,
        &uri,
        source,
        range_for(source, " int total =  page + 1 ;", 0, 0, 0),
        "convertVariableToField",
    );
    assert!(
        convert_reply.get("errorMessage").is_none(),
        "{convert_reply}"
    );
    let updated = apply_edits(source, edits_for(&convert_reply["edit"], &uri));
    assert!(updated.contains("private int total;"), "{updated}");
    assert!(updated.contains("this.total = page + 1;"), "{updated}");

    client.shutdown();
}
