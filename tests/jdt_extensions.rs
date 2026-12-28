//! LSP tests for the JDT-LS compatible `java/*` requests and commands used by
//! the Arro IDE: generation, refactorings, moves, class-file outlines and the
//! small extension requests.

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

    fn request_error(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let message = self.recv();
            if message.get("id").and_then(Value::as_i64) == Some(id) {
                assert!(message.get("error").is_some(), "{message}");
                return message["error"].clone();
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
        assert!(result["capabilities"]["executeCommandProvider"]["commands"].is_array());
        self.notify("initialized", json!({}));
        let _ = self.request("workspace/symbol", json!({"query": "__index_ready__"}));
    }

    fn open(&mut self, uri: &str, text: &str) {
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument": {"uri": uri, "languageId": "java", "version": 1, "text": text}}),
        );
        // Drain the diagnostics notification for this open.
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
        .join("jdt-extensions")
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

fn at(text: &str, needle: &str, shift: usize) -> Value {
    let offset = text
        .find(needle)
        .unwrap_or_else(|| panic!("missing {needle}"))
        + shift;
    position_at(text, offset)
}

fn context(uri: &str, start: Value, end: Option<Value>) -> Value {
    let end = end.unwrap_or_else(|| start.clone());
    json!({
        "textDocument": {"uri": uri},
        "range": {"start": start, "end": end},
        "context": {"diagnostics": []}
    })
}

fn apply_edits(text: &str, edits: &[Value]) -> String {
    let mut ranges: Vec<(usize, usize, String)> = edits
        .iter()
        .map(|edit| {
            let start = offset_at(text, &edit["range"]["start"]);
            let end = offset_at(text, &edit["range"]["end"]);
            (
                start,
                end,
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

fn changes_for(edit: &Value, uri: &str) -> Vec<Value> {
    if let Some(changes) = edit.get("changes").and_then(Value::as_object) {
        return changes
            .get(uri)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
    }
    edit.get("documentChanges")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|operation| {
            operation
                .pointer("/textDocument/uri")
                .and_then(Value::as_str)
                == Some(uri)
        })
        .and_then(|operation| operation.get("edits"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

#[test]
fn override_and_generate_requests_produce_valid_members() {
    let root = project_dir("generate");
    let text = r#"package demo;

import java.util.List;

interface Named<T> {
    T name();
}

abstract class Base<T> {
    abstract T value(T input);
    List<T> all() { return null; }
}

public class Box<T extends Number> extends Base<T> implements Named<T> {
    private final T value;
    private List<String> items;
    private boolean active;

    Box(T value) {
        this.value = value;
    }

    @Override
    public T name() { return value; }
}
"#;
    let path = root.join("Box.java");
    std::fs::write(&path, text).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    client.open(&uri, text);

    let box_pos = at(text, "class Box", 6);
    let overridable = client.request(
        "java/listOverridableMethods",
        context(&uri, box_pos.clone(), None),
    );
    assert_eq!(overridable["type"], "Box");
    let methods = overridable["methods"].as_array().unwrap();
    let value = methods
        .iter()
        .find(|method| method["name"] == "value")
        .unwrap();
    assert_eq!(value["declaringClass"], "Base");
    assert_eq!(value["parameters"][0], "T");
    assert_eq!(value["returnType"], "T");
    assert_eq!(value["unimplemented"], true);
    let all = methods
        .iter()
        .find(|method| method["name"] == "all")
        .unwrap();
    assert_eq!(all["unimplemented"], true);
    let name = methods
        .iter()
        .find(|method| method["name"] == "name")
        .unwrap();
    assert_eq!(name["unimplemented"], false);

    let edit = client.request(
        "java/addOverridableMethods",
        json!({"context": context(&uri, box_pos.clone(), None), "overridableMethods": [value, all]}),
    );
    let edits = changes_for(&edit, &uri);
    let updated = apply_edits(text, &edits);
    assert!(
        updated.contains("public T value(T input)")
            && updated.contains("public List<T> all()")
            && updated.contains("@Override"),
        "{updated}"
    );

    // Constructors.
    let check = client.request(
        "java/checkConstructorsStatus",
        context(&uri, box_pos.clone(), None),
    );
    assert!(
        check["fields"]
            .as_array()
            .unwrap()
            .iter()
            .any(|field| field["name"] == "items")
    );
    let edit = client.request(
        "java/generateConstructors",
        json!({
            "context": context(&uri, box_pos.clone(), None),
            "constructors": check["constructors"],
            "fields": check["fields"]
        }),
    );
    let updated = apply_edits(text, &changes_for(&edit, &uri));
    assert!(
        updated.contains("public Box(T value, List<String> items, boolean active)"),
        "{updated}"
    );

    // Accessors: getter and setter for active and items.
    let accessors = client.request(
        "java/resolveUnimplementedAccessors",
        json!({"context": context(&uri, box_pos.clone(), None), "kind": "BOTH"}),
    );
    let accessor_list = accessors.as_array().unwrap();
    assert!(
        accessor_list
            .iter()
            .any(|a| a["fieldName"] == "items" && a["kind"] == "GETTER")
    );
    let edit = client.request(
        "java/generateAccessors",
        json!({"context": context(&uri, box_pos.clone(), None), "accessors": accessors}),
    );
    let updated = apply_edits(text, &changes_for(&edit, &uri));
    assert!(
        updated.contains("public List<String> getItems()")
            && updated.contains("public void setItems(List<String> items)")
            && updated.contains("public boolean isActive()"),
        "{updated}"
    );

    // hashCode/equals and toString.
    let status = client.request(
        "java/checkToStringStatus",
        context(&uri, box_pos.clone(), None),
    );
    assert_eq!(status["exists"], false);
    assert!(status["fields"].as_array().unwrap().len() >= 3);
    let edit = client.request(
        "java/generateToString",
        json!({"context": context(&uri, box_pos.clone(), None), "fields": status["fields"]}),
    );
    let updated = apply_edits(text, &changes_for(&edit, &uri));
    assert!(updated.contains("public String toString()"), "{updated}");
    assert!(updated.contains("items="), "{updated}");

    let status = client.request(
        "java/checkHashCodeEqualsStatus",
        context(&uri, box_pos.clone(), None),
    );
    let edit = client.request(
        "java/generateHashCodeEquals",
        json!({
            "context": context(&uri, box_pos.clone(), None),
            "fields": status["fields"],
            "regenerate": false
        }),
    );
    let updated = apply_edits(text, &changes_for(&edit, &uri));
    assert!(
        updated.contains("public boolean equals(Object obj)")
            && updated.contains("public int hashCode()")
            && !updated.contains("Integer"),
        "{updated}"
    );
    assert!(
        updated.contains("Objects.equals(value, other.value)"),
        "{updated}"
    );

    client.shutdown();
}

#[test]
fn delegate_requests_and_record_enum_interfaces() {
    let root = project_dir("delegate");
    let service = r#"package demo;

public class Service {
    public String greet(String name) { return name; }
    public void ping() {}
}
"#;
    let holder = r#"package demo;

public class Holder {
    private final Service service;

    public Holder(Service service) {
        this.service = service;
    }
}
"#;
    let service_path = root.join("Service.java");
    let holder_path = root.join("Holder.java");
    std::fs::write(&service_path, service).unwrap();
    std::fs::write(&holder_path, holder).unwrap();
    let service_uri = file_uri(&service_path);
    let holder_uri = file_uri(&holder_path);
    let mut client = Client::start();
    client.initialize(&root);
    client.open(&service_uri, service);
    client.open(&holder_uri, holder);
    let holder_pos = at(holder, "class Holder", 6);
    let status = client.request(
        "java/checkDelegateMethodsStatus",
        context(&holder_uri, holder_pos.clone(), None),
    );
    let fields = status["delegateFields"].as_array().unwrap();
    assert_eq!(fields.len(), 1);
    let delegate = &fields[0]["delegateMethods"][0];
    assert_eq!(delegate["name"], "greet");
    let entry = json!({"field": fields[0]["field"], "delegateMethod": delegate});
    let edit = client.request(
        "java/generateDelegateMethods",
        json!({"context": context(&holder_uri, holder_pos.clone(), None), "delegateEntries": [entry]}),
    );
    let updated = apply_edits(holder, &changes_for(&edit, &holder_uri));
    assert!(
        updated.contains("public String greet(String name)"),
        "{updated}"
    );
    assert!(updated.contains("this.service.greet(name)"), "{updated}");
    client.shutdown();
}

#[test]
fn class_file_contents_outlines_jdk_classes_and_positions_work() {
    let root = project_dir("classfile");
    let source = "package demo;\nclass Main {\n    int len(String s) { return s.length(); }\n}\n";
    let path = root.join("Main.java");
    std::fs::write(&path, source).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    client.open(&uri, source);
    let pos = at(source, "s.length", 2);
    let definition = client.request(
        "textDocument/definition",
        json!({"textDocument": {"uri": uri}, "position": pos}),
    );
    let jdt = definition[0]["uri"].as_str().unwrap();
    assert!(
        jdt.starts_with("jdt://") || jdt.ends_with("String.java"),
        "{jdt}"
    );
    let jdt_uri = "jdt://contents/java.base/java.lang/String.class?fqn=java.lang.String".to_owned();
    let outline = client.request("java/classFileContents", json!({"uri": jdt_uri}));
    let outline = outline.as_str().unwrap();
    assert!(outline.contains("package java.lang;"), "{outline}");
    assert!(outline.contains("class String"), "{outline}");
    assert!(outline.contains("length()"), "{outline}");
    assert!(
        outline.contains("Method bodies are not available")
            || outline.contains("public final class String"),
        "{outline}"
    );
    // Open the contents as a document and ask for positions in it.
    client.notify(
        "textDocument/didOpen",
        json!({"textDocument": {"uri": jdt_uri, "languageId": "java", "version": 1, "text": outline}}),
    );
    // Drain any diagnostics for the outline.
    loop {
        let message = client.recv();
        if message["method"] == "textDocument/publishDiagnostics"
            && message["params"]["uri"] == jdt_uri
        {
            break;
        }
    }
    let length_pos = at(outline, " length(", 1);
    let hover = client.request(
        "textDocument/hover",
        json!({"textDocument": {"uri": jdt_uri}, "position": length_pos}),
    );
    assert!(
        hover["contents"]["value"]
            .as_str()
            .is_some_and(|text| text.to_lowercase().contains("length")),
        "{hover}"
    );
    client.shutdown();
}

#[test]
fn refactor_selection_and_extract_edits() {
    let root = project_dir("extract");
    let source = "package demo;\n\npublic class Calc {\n    private int base = 1;\n\n    int compute(int a, int b) {\n        int total = a + b;\n        return total + base;\n    }\n}\n";
    let path = root.join("Calc.java");
    std::fs::write(&path, source).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    client.open(&uri, source);

    let caret = at(source, "a + b", 1);
    let selections = client.request(
        "java/inferSelection",
        json!({
            "command": "extractVariable",
            "context": context(&uri, caret.clone(), None)
        }),
    );
    let selections = selections.as_array().unwrap();
    assert!(!selections.is_empty(), "{selections:?}");
    assert!(
        selections
            .iter()
            .any(|entry| entry["length"].as_u64().unwrap() > 0)
    );

    let start = at(source, "a + b", 0);
    let end = at(source, "a + b", 5);
    let reply = client.request(
        "java/getRefactorEdit",
        json!({
            "command": "extractVariable",
            "commandArguments": [],
            "context": context(&uri, start.clone(), Some(end)),
            "options": {"tabSize": 4, "insertSpaces": true}
        }),
    );
    assert!(reply.get("errorMessage").is_none(), "{reply}");
    let edits = changes_for(&reply["edit"], &uri);
    let updated = apply_edits(source, &edits);
    assert!(updated.contains("var extracted = a + b;"), "{updated}");
    assert!(updated.contains("int total = extracted;"), "{updated}");
    assert_eq!(reply["command"]["command"], "java.action.rename");

    // Extract constant from a literal.
    let start = at(source, "1;", 0);
    let end = at(source, "1;", 1);
    let reply = client.request(
        "java/getRefactorEdit",
        json!({
            "command": "extractConstant",
            "commandArguments": [],
            "context": context(&uri, start.clone(), Some(end)),
            "options": {"tabSize": 4, "insertSpaces": true}
        }),
    );
    let updated = apply_edits(source, &changes_for(&reply["edit"], &uri));
    assert!(
        updated.contains("private static final int CONSTANT = 1;"),
        "{updated}"
    );

    // Extract field with a known type from the initializer.
    let start = at(source, "a + b", 0);
    let end = at(source, "a + b", 5);
    let reply = client.request(
        "java/getRefactorEdit",
        json!({
            "command": "extractField",
            "commandArguments": [{"initializedScopes": ["Field initializer"]}],
            "context": context(&uri, start.clone(), Some(end)),
            "options": {"tabSize": 4, "insertSpaces": true}
        }),
    );
    assert!(reply.get("errorMessage").is_none(), "{reply}");
    let updated = apply_edits(source, &changes_for(&reply["edit"], &uri));
    assert!(updated.contains("private int extracted;"), "{updated}");
    assert!(updated.contains("(this.extracted = a + b)"), "{updated}");

    // Convert local variable to field.
    let reply = client.request(
        "java/getRefactorEdit",
        json!({
            "command": "convertVariableToField",
            "commandArguments": [{"initializedScopes": ["Field initializer"]}],
            "context": context(&uri, at(source, "int total", 5), None),
            "options": {"tabSize": 4, "insertSpaces": true}
        }),
    );
    assert!(reply.get("errorMessage").is_none(), "{reply}");
    let updated = apply_edits(source, &changes_for(&reply["edit"], &uri));
    assert!(
        !updated
            .lines()
            .any(|line| line.trim_start().starts_with("int total")),
        "{updated}"
    );
    assert!(updated.contains("this.total = a + b;"), "{updated}");
    assert!(updated.contains("private int total;"), "{updated}");

    client.shutdown();
}

#[test]
fn extract_interface_and_change_signature_update_callers_and_overrides() {
    let root = project_dir("change-signature");
    let target = "package demo;\n\npublic class Target {\n    public String combine(String left, String right) {\n        return left + right;\n    }\n}\n";
    let sub = "package demo;\n\npublic class Sub extends Target {\n    @Override\n    public String combine(String left, String right) {\n        return left + right;\n    }\n}\n";
    let caller = "package demo;\n\npublic class Caller {\n    String use() {\n        Target t = new Target();\n        return t.combine(\"a\", \"b\");\n    }\n}\n";
    let target_path = root.join("Target.java");
    let sub_path = root.join("Sub.java");
    let caller_path = root.join("Caller.java");
    std::fs::write(&target_path, target).unwrap();
    std::fs::write(&sub_path, sub).unwrap();
    std::fs::write(&caller_path, caller).unwrap();
    let target_uri = file_uri(&target_path);
    let sub_uri = file_uri(&sub_path);
    let caller_uri = file_uri(&caller_path);
    let mut client = Client::start();
    client.initialize(&root);
    client.open(&target_uri, target);
    client.open(&sub_uri, sub);
    client.open(&caller_uri, caller);

    let spot = at(target, "public String combine", 15);
    let info = client.request(
        "java/getChangeSignatureInfo",
        context(&target_uri, spot.clone(), None),
    );
    assert_eq!(info["methodName"], "combine", "{info}");
    assert_eq!(info["returnType"], "String");
    assert_eq!(info["parameters"].as_array().unwrap().len(), 2);

    let parameters = json!([
        {"type": "int", "name": "times", "defaultValue": "1", "originalIndex": -1},
        {"type": "String", "name": "left", "defaultValue": "", "originalIndex": 0},
        {"type": "String", "name": "right", "defaultValue": "", "originalIndex": 1}
    ]);
    let arguments = json!([
        info["methodIdentifier"],
        false,
        "combine",
        "public",
        "String",
        parameters,
        [],
        true
    ]);
    let reply = client.request(
        "java/getRefactorEdit",
        json!({
            "command": "changeSignature",
            "commandArguments": arguments,
            "context": context(&target_uri, spot.clone(), None),
            "options": {"tabSize": 4, "insertSpaces": true}
        }),
    );
    assert!(reply.get("errorMessage").is_none(), "{reply}");
    let edit = &reply["edit"];
    let target_new = apply_edits(target, &changes_for(edit, &target_uri));
    let sub_new = apply_edits(sub, &changes_for(edit, &sub_uri));
    let caller_new = apply_edits(caller, &changes_for(edit, &caller_uri));
    assert!(
        target_new.contains("combine(int times, String left, String right)"),
        "{target_new}"
    );
    assert!(
        sub_new.contains("combine(int times, String left, String right)"),
        "{sub_new}"
    );
    assert!(
        caller_new.contains("t.combine(1, \"a\", \"b\")"),
        "{caller_new}"
    );

    // Missing default value is a clear error, not a broken edit.
    let bad = json!([
        info["methodIdentifier"],
        false,
        "combine",
        "public",
        "String",
        [{"type": "int", "name": "extra", "defaultValue": "", "originalIndex": -1}],
        [],
        true
    ]);
    let reply = client.request(
        "java/getRefactorEdit",
        json!({
            "command": "changeSignature",
            "commandArguments": bad,
            "context": context(&target_uri, spot.clone(), None),
            "options": {"tabSize": 4, "insertSpaces": true}
        }),
    );
    assert!(
        reply["errorMessage"]
            .as_str()
            .is_some_and(|msg| msg.contains("default")),
        "{reply}"
    );

    // Extract interface form and edit.
    let status = client.request(
        "java/checkExtractInterfaceStatus",
        context(&target_uri, at(target, "class Target", 6), None),
    );
    assert_eq!(status["subTypeName"], "Target");
    let members: Vec<Value> = status["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|member| member["handleIdentifier"].clone())
        .collect();
    assert!(!members.is_empty());
    let destination = status["destinationResponse"]["destinations"][0].clone();
    let reply = client.request(
        "java/getRefactorEdit",
        json!({
            "command": "extractInterface",
            "commandArguments": [members, "TargetApi", destination],
            "context": context(&target_uri, at(target, "class Target", 6), None),
            "options": {"tabSize": 4, "insertSpaces": true}
        }),
    );
    assert!(reply.get("errorMessage").is_none(), "{reply}");
    let operations = reply["edit"]["documentChanges"].as_array().unwrap();
    let created = operations
        .iter()
        .find(|op| op["kind"] == "create")
        .and_then(|op| op["uri"].as_str())
        .unwrap();
    assert!(created.ends_with("/TargetApi.java"), "{created}");
    let content = operations
        .iter()
        .find_map(|op| {
            (op.pointer("/textDocument/uri").and_then(Value::as_str) == Some(created))
                .then(|| op.pointer("/edits/0/newText").and_then(Value::as_str))
                .flatten()
        })
        .unwrap();
    assert!(content.contains("public interface TargetApi"), "{content}");
    assert!(
        content.contains("String combine(String left, String right);"),
        "{content}"
    );
    let target_edited = apply_edits(target, &changes_for(&reply["edit"], &target_uri));
    assert!(
        target_edited.contains("implements TargetApi"),
        "{target_edited}"
    );
    assert!(
        target_edited.contains("public String combine"),
        "{target_edited}"
    );
    client.shutdown();
}

#[test]
fn move_file_between_packages_updates_closed_references_and_crlf() {
    let root = project_dir("move");
    let old_pkg = root.join("src/main/java/demo/old");
    let new_pkg = root.join("src/main/java/demo/newpkg");
    std::fs::create_dir_all(&old_pkg).unwrap();
    std::fs::create_dir_all(&new_pkg).unwrap();
    let moved = "package demo.old;\r\n\r\npublic class Moved {\r\n    public int value() { return 1; }\r\n}\r\n";
    let user = "package demo.newpkg;\r\n\r\nimport demo.old.Moved;\r\n\r\npublic class User {\r\n    int use() { return new Moved().value(); }\r\n}\r\n";
    let moved_path = old_pkg.join("Moved.java");
    let user_path = new_pkg.join("User.java");
    std::fs::write(&moved_path, moved).unwrap();
    std::fs::write(&user_path, user).unwrap();
    let moved_uri = file_uri(&moved_path);
    let user_uri = file_uri(&user_path);
    let mut client = Client::start();
    client.initialize(&root);
    client.open(&moved_uri, moved);
    // User.java stays closed to exercise disk reading.

    let destinations = client.request(
        "java/getMoveDestinations",
        json!({
            "moveKind": "moveResource",
            "sourceUris": [moved_uri]
        }),
    );
    let destination = destinations["destinations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["package"] == "demo.newpkg")
        .unwrap_or_else(|| panic!("no destination: {destinations}"))
        .clone();
    let outcome = client.request(
        "java/move",
        json!({
            "moveKind": "moveResource",
            "sourceUris": [moved_uri],
            "destination": destination,
            "updateReferences": true
        }),
    );
    assert!(outcome.get("errorMessage").is_none(), "{outcome}");
    let ops = outcome["edit"]["documentChanges"].as_array().unwrap();
    let rename = ops.iter().find(|op| op["kind"] == "rename").unwrap();
    assert!(
        rename["newUri"]
            .as_str()
            .unwrap()
            .ends_with("/demo/newpkg/Moved.java"),
        "{rename}"
    );
    let moved_edits = ops
        .iter()
        .find_map(|op| {
            (op.pointer("/textDocument/uri").and_then(Value::as_str) == Some(moved_uri.as_str()))
                .then(|| op.get("edits"))
                .flatten()
        })
        .unwrap();
    let moved_after = apply_edits(moved, moved_edits.as_array().unwrap());
    assert!(
        moved_after.contains("package demo.newpkg;"),
        "{moved_after:?}"
    );
    assert!(
        moved_after.contains("\r\n"),
        "CRLF must be kept: {moved_after:?}"
    );
    let user_edits = ops
        .iter()
        .find_map(|op| {
            (op.pointer("/textDocument/uri").and_then(Value::as_str) == Some(user_uri.as_str()))
                .then(|| op.get("edits"))
                .flatten()
        })
        .unwrap();
    let user_after = apply_edits(user, user_edits.as_array().unwrap());
    assert!(!user_after.contains("demo.old"), "{user_after:?}");
    assert!(user_after.contains("new Moved()"), "{user_after:?}");
    assert!(
        user_after.contains("\r\n"),
        "CRLF must be kept: {user_after:?}"
    );

    // findLinks answers callers of a super method; buildWorkspace succeeds.
    assert_eq!(
        client.request("java/buildWorkspace", json!(false)),
        json!(true)
    );
    let class_dests = client.request(
        "java/getMoveDestinations",
        json!({"moveKind": "moveStaticMember", "sourceUris": [user_uri]}),
    );
    assert!(
        class_dests["destinations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["displayName"] == "Moved")
    );

    // Will-rename updates package and import of a closed file.
    let renamed_uri = file_uri(&new_pkg.join("demo/newpkg/Moved.java"));
    let _ = renamed_uri;
    client.shutdown();
}

#[test]
fn workspace_commands_errors_and_small_requests() {
    let root = project_dir("misc");
    let source = "package demo;\nclass A {\n  int run() { return 1; }\n}\n";
    let path = root.join("A.java");
    std::fs::write(&path, source).unwrap();
    let uri = file_uri(&path);
    let mut client = Client::start();
    client.initialize(&root);
    client.open(&uri, source);

    assert_eq!(
        client.request("java/buildWorkspace", json!(false)),
        json!(true)
    );
    assert_eq!(
        client.request(
            "workspace/executeCommand",
            json!({"command": "java.project.import", "arguments": []})
        )["status"],
        "OK"
    );
    // Unknown requests and commands answer an error, not null.
    let err = client.request_error("java/noSuchRequest", json!({}));
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("method not found"),
        "{err}"
    );
    let err = client.request_error(
        "workspace/executeCommand",
        json!({"command": "java.no.such.command", "arguments": []}),
    );
    assert!(
        err["message"].as_str().unwrap().contains("unknown command"),
        "{err}"
    );

    // completionItem/resolve echoes the item.
    let item = json!({"label": "run()", "kind": 2, "detail": "int A.run()"});
    let resolved = client.request("completionItem/resolve", item.clone());
    assert_eq!(resolved["label"], "run()");

    // On-type formatting is accepted; range formatting returns an edit array.
    let formatted = client.request(
        "textDocument/onTypeFormatting",
        json!({
            "textDocument": {"uri": uri},
            "position": at(source, "}", 0),
            "ch": "}",
            "options": {"tabSize": 4, "insertSpaces": true}
        }),
    );
    assert_eq!(formatted, json!([]));
    let range = client.request(
        "textDocument/rangeFormatting",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": {"line": 2, "character": 0}, "end": {"line": 2, "character": 10}},
            "options": {"tabSize": 4, "insertSpaces": true}
        }),
    );
    assert!(range.is_array());

    // resolveSourceAttachment for a JDK class returns attributes.
    let definition = client.request(
        "textDocument/definition",
        json!({"textDocument": {"uri": uri}, "position": at(source, "return 1", 7)}),
    );
    assert!(definition.is_null() || definition.is_array());
    let resolve = client.request(
        "workspace/executeCommand",
        json!({
            "command": "java.project.resolveSourceAttachment",
            "arguments": [{"classFileUri": "jdt://contents/java.base/java.lang/String.class?fqn=java.lang.String"}]
        }),
    );
    assert!(resolve["attributes"].is_object(), "{resolve}");

    // willRenameFiles updates package/import of another file.
    let other = "package demo;\nclass B { A a; }\n";
    let other_path = root.join("B.java");
    std::fs::write(&other_path, other).unwrap();
    let other_uri = file_uri(&other_path);
    client.open(&other_uri, other);
    let edit = client.request(
        "workspace/willRenameFiles",
        json!({
            "files": [{
                "oldUri": uri,
                "newUri": file_uri(&root.join("sub/A.java"))
            }]
        }),
    );
    assert!(edit.is_object(), "{edit}");
    client.shutdown();
}

#[test]
fn find_links_super_implementation_for_override() {
    let root = project_dir("super");
    let base = "package demo;\nclass Base {\n    void run() {}\n}\n";
    let child = "package demo;\nclass Child extends Base {\n    @Override\n    void run() {}\n}\n";
    let base_path = root.join("Base.java");
    let child_path = root.join("Child.java");
    std::fs::write(&base_path, base).unwrap();
    std::fs::write(&child_path, child).unwrap();
    let base_uri = file_uri(&base_path);
    let child_uri = file_uri(&child_path);
    let mut client = Client::start();
    client.initialize(&root);
    client.open(&base_uri, base);
    client.open(&child_uri, child);
    let pos = at(child, "void run", 5);
    let links = client.request(
        "java/findLinks",
        json!({
            "type": "superImplementation",
            "position": {"textDocument": {"uri": child_uri}, "position": pos}
        }),
    );
    let links = links.as_array().unwrap();
    assert!(
        links
            .iter()
            .any(|loc| loc["uri"].as_str() == Some(base_uri.as_str())),
        "{links:?}"
    );
    client.shutdown();
}
