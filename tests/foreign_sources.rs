//! Kotlin, Groovy and Scala declarations in a Java workspace: opaque types,
//! navigation, completion, workspace symbols and file watching.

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
        self.request_collect(method, params).0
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

    fn open(&mut self, uri: &str, text: &str) -> Value {
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument": {"uri": uri, "languageId": "java", "version": 1, "text": text}}),
        );
        loop {
            let message = self.recv();
            if message.get("method") == Some(&json!("textDocument/publishDiagnostics"))
                && message["params"]["uri"] == uri
                && message["params"].get("version").and_then(Value::as_i64) == Some(1)
            {
                return message["params"]["diagnostics"].clone();
            }
        }
    }

    fn close_document(&mut self, uri: &str) {
        self.notify(
            "textDocument/didClose",
            json!({"textDocument": {"uri": uri}}),
        );
        loop {
            let message = self.recv();
            if message.get("method") == Some(&json!("textDocument/publishDiagnostics"))
                && message["params"]["uri"] == uri
                && message["params"].get("version").is_none()
            {
                break;
            }
        }
    }

    fn shutdown(mut self) {
        let _ = self.request("shutdown", Value::Null);
        self.notify("exit", Value::Null);
        let status = self.child.wait().unwrap();
        assert!(status.success(), "{status:?}");
    }
}

fn file_uri(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let mut out = String::from("file://");
    if !text.starts_with('/') {
        out.push('/');
    }
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/' | b':' | b'@' | b'+')
        {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn project_dir(name: &str) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("lsp-foreign")
        .join(name);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn write_file(root: &Path, relative: &str, text: &str) -> PathBuf {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&path, text).unwrap();
    path
}

fn position_of(text: &str, needle: &str, shift: usize) -> Value {
    let offset = text.find(needle).unwrap() + shift;
    let before = &text[..offset];
    let line = before.matches('\n').count();
    let line_start = before.rfind('\n').map_or(0, |index| index + 1);
    let character = before[line_start..].encode_utf16().count();
    json!({"line": line, "character": character})
}

fn diagnostics_for(notifications: &[Value], uri: &str) -> Option<Vec<Value>> {
    notifications
        .iter()
        .rev()
        .find(|message| {
            message.get("method") == Some(&json!("textDocument/publishDiagnostics"))
                && message["params"]["uri"] == uri
        })
        .map(|message| {
            message["params"]["diagnostics"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
}

fn errors(diagnostics: Value) -> Vec<Value> {
    diagnostics
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter(|item| item["severity"] == 1)
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

fn file_symbols(symbols: &Value, name: &str) -> Vec<Value> {
    symbols
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter(|symbol| {
                    symbol["name"] == name
                        && symbol["location"]["uri"]
                            .as_str()
                            .is_some_and(|uri| uri.starts_with("file://"))
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

const DEMO_KT: &str = r#"@file:JvmName("Helpers")
package com.example

// class Commented
/* interface AlsoCommented { class Hidden } */
class Widget(val x: Int) {
    fun member() { val s = "class NotAType"; val t = "${foo("object Nope")}" }
    class Nested
    object InnerObject
}
interface Service
object Registry { val field = 1 }
enum class Color { RED, GREEN }
annotation class Marker
typealias Alias = Widget
class Outer {
    class Deep
}
fun topLevel(value: Int): Int = value
val topProp: String = "class Fake"
"#;

const GROOVY: &str = r#"
package com.example
// class Commented
@interface GroovyAnno {}
trait GroovyTrait {}
class GroovyThing {
    class Inner {}
    void run() { def s = "class Hidden"; }
}
enum GroovyEnum { A, B }
"#;

const SCALA: &str = r#"
package com.example
// class Commented
class ScalaThing(val x: Int) {
  class Inner
  def run(): Unit = { val s = "class Hidden" }
}
trait ScalaTrait
object ScalaObject { class Nested }
enum ScalaEnum { case A, B }
type ScalaAlias = ScalaThing
"#;

fn write_foreign_project(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let kt = write_file(root, "src/main/kotlin/com/example/Demo.kt", DEMO_KT);
    write_file(
        root,
        "src/main/kotlin/com/example/Plain.kt",
        "package com.example\nclass Plain\nfun ping(): Int = 1\n",
    );
    let groovy = write_file(
        root,
        "src/main/groovy/com/example/GroovyThings.groovy",
        GROOVY,
    );
    let scala = write_file(root, "src/main/scala/com/example/ScalaThings.scala", SCALA);
    (kt, groovy, scala)
}

#[test]
fn foreign_types_are_known_and_opaque_without_false_errors() {
    let root = project_dir("opaque");
    let (kt_path, groovy_path, scala_path) = write_foreign_project(&root);
    let use_text = r#"package com.example;

import com.example.Widget;
import com.example.Service;
import com.example.Registry;
import com.example.Color;
import com.example.Marker;
import com.example.Alias;
import com.example.Outer.Nested;
import com.example.Plain;
import com.example.GroovyAnno;
import com.example.GroovyTrait;
import com.example.GroovyThing;
import com.example.GroovyEnum;
import com.example.ScalaThing;
import com.example.ScalaTrait;
import com.example.ScalaObject;
import com.example.ScalaEnum;
import com.example.ScalaAlias;
import static com.example.Helpers.topLevel;
import static com.example.PlainKt.ping;

class Use {
    Widget w;
    Service s;
    Registry r;
    Color c;
    Marker m;
    Alias a;
    Nested n;
    Plain p;
    GroovyThing gt;
    GroovyThing.Inner gi;
    GroovyEnum ge;
    GroovyAnno ga;
    GroovyTrait gtr;
    ScalaThing st;
    ScalaTrait str;
    ScalaObject so;
    ScalaObject.Nested sn;
    ScalaEnum se;
    ScalaAlias sa;

    void run() {
        w.toString();
        new Widget();
        Widget cast = (Widget) s;
        Service converted = w;
        Object o = w;
        int x = topLevel(1);
        ping();
        try {
            if (o != null) {
                throw new Widget();
            }
        } catch (Widget e) {
        }
    }
}
"#;
    let sub_text = r#"package com.example;

class SubWidget extends Widget {
    @Override
    public String toString() {
        return "sub";
    }

    void use() {
        toString();
        missingOnSub();
        Widget w = this;
        SubWidget copy = w;
        SubWidget castCopy = (SubWidget) w;
        new SubWidget();
    }
}
"#;
    let same_package_text = r#"package com.example;

class SamePackage {
    Widget w;
    Color c = Color.RED;
    Registry r = Registry.INSTANCE;
    Outer.Nested n = new Outer.Nested();
    com.example.Plain qualified;
    int x = Helpers.topLevel(1);

    void fail() throws Widget {
        w.toString();
    }

    void run() {
        new SubWidget();
        SubWidget sw = (SubWidget) w;
    }
}
"#;
    let wildcard_text = r#"package other;

import com.example.*;

class WildcardUse {
    Widget w;
    Color c;
    GroovyThing g;
    ScalaThing s;
}
"#;
    let static_wildcard_text = r#"package other;

import static com.example.PlainKt.*;

class StaticWildcardUse {
    int x = ping();
}
"#;
    write_file(&root, "src/main/java/com/example/Use.java", use_text);
    write_file(&root, "src/main/java/com/example/SubWidget.java", sub_text);
    write_file(
        &root,
        "src/main/java/com/example/SamePackage.java",
        same_package_text,
    );
    write_file(&root, "src/main/java/other/WildcardUse.java", wildcard_text);
    write_file(
        &root,
        "src/main/java/other/StaticWildcardUse.java",
        static_wildcard_text,
    );

    let mut client = Client::start();
    client.initialize(&root);
    let use_uri = file_uri(&root.join("src/main/java/com/example/Use.java"));
    let sub_uri = file_uri(&root.join("src/main/java/com/example/SubWidget.java"));
    let same_uri = file_uri(&root.join("src/main/java/com/example/SamePackage.java"));
    let wildcard_uri = file_uri(&root.join("src/main/java/other/WildcardUse.java"));
    let static_wildcard_uri = file_uri(&root.join("src/main/java/other/StaticWildcardUse.java"));
    assert_eq!(errors(client.open(&use_uri, use_text)), Vec::<Value>::new());
    assert_eq!(errors(client.open(&sub_uri, sub_text)), Vec::<Value>::new());
    assert_eq!(
        errors(client.open(&same_uri, same_package_text)),
        Vec::<Value>::new()
    );
    assert_eq!(
        errors(client.open(&wildcard_uri, wildcard_text)),
        Vec::<Value>::new()
    );
    assert_eq!(
        errors(client.open(&static_wildcard_uri, static_wildcard_text)),
        Vec::<Value>::new()
    );
    client.close_document(&same_uri);
    client.close_document(&wildcard_uri);
    client.close_document(&static_wildcard_uri);

    let symbols = client.request("workspace/symbol", json!({"query": "Widget"}));
    assert!(
        symbols
            .as_array()
            .unwrap()
            .iter()
            .any(|symbol| symbol["name"] == "Widget"
                && symbol["location"]["uri"] == file_uri(&kt_path)),
        "{symbols}"
    );
    let symbols = client.request("workspace/symbol", json!({"query": "GroovyThing"}));
    assert!(
        symbols
            .as_array()
            .unwrap()
            .iter()
            .any(|symbol| symbol["name"] == "GroovyThing"
                && symbol["location"]["uri"] == file_uri(&groovy_path)),
        "{symbols}"
    );
    let symbols = client.request("workspace/symbol", json!({"query": "ScalaObject"}));
    assert!(
        symbols
            .as_array()
            .unwrap()
            .iter()
            .any(|symbol| symbol["name"] == "ScalaObject"
                && symbol["location"]["uri"] == file_uri(&scala_path)),
        "{symbols}"
    );
    for hidden in ["Commented", "AlsoCommented", "Hidden", "NotAType", "Nope"] {
        let symbols = client.request("workspace/symbol", json!({"query": hidden}));
        assert!(
            file_symbols(&symbols, hidden).is_empty(),
            "hidden declaration {hidden} was indexed: {symbols}"
        );
    }

    client.close_document(&use_uri);
    client.close_document(&sub_uri);
    client.shutdown();
}

#[test]
fn foreign_file_watchers_are_registered() {
    let root = project_dir("register");
    let mut client = Client::start();
    let _ = client.request(
        "initialize",
        json!({
            "rootUri": file_uri(&root),
            "capabilities": {
                "workspace": {
                    "didChangeWatchedFiles": {"dynamicRegistration": true}
                }
            }
        }),
    );
    client.notify("initialized", json!({}));
    let register = client.recv();
    assert_eq!(
        register["method"], "client/registerCapability",
        "{register}"
    );
    let watchers = register["params"]["registrations"][0]["registerOptions"]["watchers"]
        .as_array()
        .unwrap();
    let globs: Vec<&str> = watchers
        .iter()
        .filter_map(|watcher| watcher["globPattern"].as_str())
        .collect();
    for expected in ["*.java", "*.kt", "*.groovy", "*.scala"] {
        assert!(
            globs.iter().any(|glob| glob.contains(expected)),
            "missing watcher {expected}: {globs:?}"
        );
    }
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": register["id"],
        "result": null
    }));
    client.shutdown();
}

#[test]
fn foreign_definition_completion_imports_and_watching() {
    let root = project_dir("navigation");
    let (kt_path, _groovy, _scala) = write_foreign_project(&root);
    let use_text = r#"package com.example;

import com.example.Widget;
import com.example.Service;
import static com.example.Helpers.topLevel;

class Use {
    Widget w;
    void run() {
        topLevel(1);
        w.toString();
    }
}
"#;
    let use_path = write_file(&root, "src/main/java/com/example/Use.java", use_text);
    let use_uri = file_uri(&use_path);
    let mut client = Client::start();
    client.initialize(&root);
    assert_eq!(errors(client.open(&use_uri, use_text)), Vec::<Value>::new());

    // Definition from the import and from the type usage goes to the .kt file.
    let widget_line = DEMO_KT
        .lines()
        .position(|line| line.trim_start().starts_with("class Widget"))
        .unwrap() as u64;
    for needle in ["com.example.Widget;\n", "Widget w;"] {
        let shift = if needle.starts_with("com.") {
            needle.find("Widget").unwrap()
        } else {
            0
        };
        let definition = client.request(
            "textDocument/definition",
            json!({
                "textDocument": {"uri": use_uri},
                "position": position_of(use_text, needle, shift)
            }),
        );
        assert_eq!(definition[0]["uri"], file_uri(&kt_path), "{definition}");
        assert_eq!(
            definition[0]["range"]["start"]["line"].as_u64(),
            Some(widget_line),
            "{definition}"
        );
    }

    // Definition of a static-imported top-level function and of its facade.
    let top_line = DEMO_KT
        .lines()
        .position(|line| line.starts_with("fun topLevel"))
        .unwrap() as u64;
    for needle in ["topLevel(1)", "Helpers.topLevel"] {
        let shift = needle.find("topLevel").unwrap();
        let definition = client.request(
            "textDocument/definition",
            json!({
                "textDocument": {"uri": use_uri},
                "position": position_of(use_text, needle, shift)
            }),
        );
        assert_eq!(definition[0]["uri"], file_uri(&kt_path), "{definition}");
        assert_eq!(
            definition[0]["range"]["start"]["line"].as_u64(),
            Some(top_line),
            "{definition}"
        );
    }

    // Workspace symbol finds facade members and nested types.
    let symbols = client.request("workspace/symbol", json!({"query": "topLevel"}));
    assert!(
        symbols.as_array().unwrap().iter().any(|symbol| {
            symbol["name"] == "topLevel"
                && symbol["location"]["uri"] == file_uri(&kt_path)
                && symbol["containerName"] == "Helpers"
        }),
        "{symbols}"
    );
    let symbols = client.request("workspace/symbol", json!({"query": "Deep"}));
    assert!(
        symbols
            .as_array()
            .unwrap()
            .iter()
            .any(|symbol| symbol["name"] == "Deep"
                && symbol["location"]["uri"] == file_uri(&kt_path)),
        "{symbols}"
    );

    // Import completion and static import completion offer foreign names.
    let import_text = "package other;\nimport com.example.Wid\nclass C {}\n";
    let import_path = write_file(&root, "src/main/java/other/ImportUse.java", import_text);
    let import_uri = file_uri(&import_path);
    let _ = client.open(&import_uri, import_text);
    let completion = client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": import_uri},
            "position": {"line": 1, "character": "import com.example.Wid".len()}
        }),
    );
    let labels: Vec<&str> = completion["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["label"].as_str())
        .collect();
    assert!(labels.contains(&"com.example.Widget"), "{labels:?}");
    client.close_document(&import_uri);

    let static_text = "package other;\nimport static com.example.Helpers.\nclass C {}\n";
    let static_path = write_file(&root, "src/main/java/other/StaticUse.java", static_text);
    let static_uri = file_uri(&static_path);
    let _ = client.open(&static_uri, static_text);
    let completion = client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": static_uri},
            "position": {"line": 1, "character": "import static com.example.Helpers.".len()}
        }),
    );
    let labels: Vec<&str> = completion["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["label"].as_str())
        .collect();
    assert!(
        labels.contains(&"com.example.Helpers.topLevel"),
        "{labels:?}"
    );
    assert!(
        labels.contains(&"com.example.Helpers.topProp"),
        "{labels:?}"
    );
    client.close_document(&static_uri);

    // Prefix completion adds the import edit for a foreign type.
    let prefix_text = "package other;\nclass C { Widget }\n";
    let prefix_path = write_file(&root, "src/main/java/other/PrefixUse.java", prefix_text);
    let prefix_uri = file_uri(&prefix_path);
    let _ = client.open(&prefix_uri, prefix_text);
    let completion = client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": prefix_uri},
            "position": {"line": 1, "character": 17}
        }),
    );
    let item = completion["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["label"] == "Widget")
        .expect("foreign type completion");
    assert!(
        item.get("additionalTextEdits").is_some(),
        "missing import edit: {item}"
    );
    client.close_document(&prefix_uri);

    // Add-import quick fix and organize imports keep foreign imports.
    let fix_text = "package other;\nclass C {\n    Widget w;\n}\n";
    let fix_path = write_file(&root, "src/main/java/other/FixUse.java", fix_text);
    let fix_uri = file_uri(&fix_path);
    let diagnostics = errors(client.open(&fix_uri, fix_text));
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic["message"]
                .as_str()
                .is_some_and(|message| message.contains("Widget"))
        }),
        "{diagnostics:?}"
    );
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": fix_uri},
            "range": {"start": position_of(fix_text, "Widget", 0), "end": position_of(fix_text, "Widget", 6)},
            "context": {"diagnostics": []}
        }),
    );
    assert!(
        actions
            .as_array()
            .unwrap()
            .iter()
            .any(|action| action["title"] == "Add import 'com.example.Widget'"),
        "{actions}"
    );
    client.close_document(&fix_uri);

    let organize_text = "package other;\nimport com.example.Service;\nimport com.example.Widget;\nclass C { Widget w; }\n";
    let organize_path = write_file(&root, "src/main/java/other/OrganizeUse.java", organize_text);
    let organize_uri = file_uri(&organize_path);
    let _ = client.open(&organize_uri, organize_text);
    let actions = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": organize_uri},
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}},
            "context": {"diagnostics": [], "only": ["source.organizeImports"]}
        }),
    );
    let organize = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["kind"] == "source.organizeImports")
        .expect("organize imports action");
    let new_text = organize["edit"]["changes"][&organize_uri][0]["newText"]
        .as_str()
        .unwrap_or("");
    assert!(
        new_text.contains("import com.example.Widget;"),
        "{organize}"
    );
    assert!(
        !new_text.contains("import com.example.Service;"),
        "{organize}"
    );
    client.close_document(&organize_uri);

    client.close_document(&use_uri);
    client.shutdown();
}

#[test]
fn watched_foreign_files_update_symbols_diagnostics_and_navigation() {
    let root = project_dir("watch");
    let later_path = root.join("src/main/kotlin/com/example/Later.kt");
    let use_text = "package app;\nimport com.example.Later;\nclass Use { Later l; }\n";
    let use_path = write_file(&root, "src/main/java/app/Use.java", use_text);
    let use_uri = file_uri(&use_path);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = errors(client.open(&use_uri, use_text));
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic["message"]
                .as_str()
                .is_some_and(|message| message.contains("Later"))
        }),
        "{diagnostics:?}"
    );
    let symbols = client.request("workspace/symbol", json!({"query": "Later"}));
    assert!(file_symbols(&symbols, "Later").is_empty(), "{symbols}");

    std::fs::create_dir_all(later_path.parent().unwrap()).unwrap();
    std::fs::write(
        &later_path,
        "package com.example\nclass Later\nfun build(): Later = Later()\n",
    )
    .unwrap();
    let later_uri = file_uri(&later_path);
    client.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes": [{"uri": later_uri, "type": 1}]}),
    );
    let (symbols, notifications) =
        client.request_collect("workspace/symbol", json!({"query": "Later"}));
    assert!(
        file_symbols(&symbols, "Later")
            .iter()
            .any(|symbol| symbol["location"]["uri"] == later_uri),
        "{symbols}"
    );
    assert!(
        diagnostics_for(&notifications, &use_uri)
            .is_some_and(|diagnostics| errors(Value::Array(diagnostics)).is_empty()),
        "{notifications:?}"
    );
    let definition = client.request(
        "textDocument/definition",
        json!({
            "textDocument": {"uri": use_uri},
            "position": position_of(use_text, "Later l;", 0)
        }),
    );
    assert_eq!(definition[0]["uri"], later_uri, "{definition}");

    // Changing the file replaces its declarations.
    std::fs::write(&later_path, "package com.example\nclass Changed\n").unwrap();
    client.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes": [{"uri": later_uri, "type": 2}]}),
    );
    let (symbols, notifications) =
        client.request_collect("workspace/symbol", json!({"query": "Changed"}));
    assert!(
        file_symbols(&symbols, "Changed")
            .iter()
            .any(|symbol| symbol["location"]["uri"] == later_uri),
        "{symbols}"
    );
    assert!(
        diagnostics_for(&notifications, &use_uri)
            .is_some_and(|diagnostics| { !errors(Value::Array(diagnostics)).is_empty() }),
        "{notifications:?}"
    );
    let symbols = client.request("workspace/symbol", json!({"query": "Later"}));
    assert!(file_symbols(&symbols, "Later").is_empty(), "{symbols}");

    // Deleting the file removes it from the index.
    std::fs::remove_file(&later_path).unwrap();
    client.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes": [{"uri": later_uri, "type": 3}]}),
    );
    let symbols = client.request("workspace/symbol", json!({"query": "Changed"}));
    assert!(file_symbols(&symbols, "Changed").is_empty(), "{symbols}");

    client.close_document(&use_uri);
    client.shutdown();
}

#[test]
fn compiled_build_output_class_takes_precedence_for_members() {
    let root = project_dir("compiled");
    write_file(
        &root,
        "src/main/kotlin/com/example/Compiled.kt",
        "package com.example\nclass Compiled\n",
    );
    let class_path = root.join("build/classes/kotlin/main/com/example/Compiled.class");
    std::fs::create_dir_all(class_path.parent().unwrap()).unwrap();
    std::fs::write(&class_path, compiled_class_bytes()).unwrap();

    let use_text = r#"package com.example;

class Use {
    void run() {
        Compiled c = new Compiled();
        String s = c.real();
        c.missing();
    }
}
"#;
    let use_path = write_file(&root, "src/main/java/com/example/Use.java", use_text);
    let use_uri = file_uri(&use_path);
    let mut client = Client::start();
    client.initialize(&root);
    let items = errors(client.open(&use_uri, use_text));
    assert!(
        items.iter().all(|diagnostic| {
            let line = diagnostic["range"]["start"]["line"].as_u64().unwrap_or(0);
            line == 6
        }),
        "only the missing member may be reported: {items:?}"
    );
    assert!(
        items.iter().any(|diagnostic| {
            diagnostic["message"]
                .as_str()
                .is_some_and(|message| message.contains("missing"))
        }),
        "{items:?}"
    );
    let hover = client.request(
        "textDocument/hover",
        json!({
            "textDocument": {"uri": use_uri},
            "position": position_of(use_text, "real()", 0)
        }),
    );
    assert!(
        hover["contents"]["value"]
            .as_str()
            .is_some_and(|value| value.contains("real")),
        "{hover}"
    );
    client.close_document(&use_uri);
    client.shutdown();
}

fn push_u2(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn push_u4(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_be_bytes());
}

/// Minimal `public class com.example.Compiled` with a no-arg constructor and
/// `String real()` returning null.
fn cp_utf8(cp: &mut Vec<u8>, value: &str) {
    cp.push(1);
    push_u2(cp, value.len() as u16);
    cp.extend_from_slice(value.as_bytes());
}

fn cp_class(cp: &mut Vec<u8>, name_index: u16) {
    cp.push(7);
    push_u2(cp, name_index);
}

fn cp_name_and_type(cp: &mut Vec<u8>, name: u16, descriptor: u16) {
    cp.push(12);
    push_u2(cp, name);
    push_u2(cp, descriptor);
}

fn cp_methodref(cp: &mut Vec<u8>, class_index: u16, nat_index: u16) {
    cp.push(10);
    push_u2(cp, class_index);
    push_u2(cp, nat_index);
}

fn compiled_class_bytes() -> Vec<u8> {
    let mut cp = Vec::<u8>::new();
    cp_utf8(&mut cp, "com/example/Compiled"); // 1
    cp_class(&mut cp, 1); // 2
    cp_utf8(&mut cp, "java/lang/Object"); // 3
    cp_class(&mut cp, 3); // 4
    cp_utf8(&mut cp, "<init>"); // 5
    cp_utf8(&mut cp, "()V"); // 6
    cp_utf8(&mut cp, "Code"); // 7
    cp_name_and_type(&mut cp, 5, 6); // 8
    cp_methodref(&mut cp, 4, 8); // 9
    cp_utf8(&mut cp, "real"); // 10
    cp_utf8(&mut cp, "()Ljava/lang/String;"); // 11
    let cp_count = 12u16;

    let mut out = Vec::new();
    out.extend_from_slice(&[0xCA, 0xFE, 0xBA, 0xBE]);
    push_u2(&mut out, 0);
    push_u2(&mut out, 52);
    push_u2(&mut out, cp_count);
    out.extend_from_slice(&cp);
    push_u2(&mut out, 0x0021); // public super
    push_u2(&mut out, 2); // this
    push_u2(&mut out, 4); // super
    push_u2(&mut out, 0); // interfaces
    push_u2(&mut out, 0); // fields
    push_u2(&mut out, 2); // methods

    // <init>()V
    push_u2(&mut out, 0x0001);
    push_u2(&mut out, 5);
    push_u2(&mut out, 6);
    push_u2(&mut out, 1);
    push_u2(&mut out, 7);
    push_u4(&mut out, 17);
    push_u2(&mut out, 1);
    push_u2(&mut out, 1);
    push_u4(&mut out, 5);
    out.extend_from_slice(&[0x2A, 0xB7, 0x00, 0x09, 0xB1]);
    push_u2(&mut out, 0);
    push_u2(&mut out, 0);

    // String real()
    push_u2(&mut out, 0x0001);
    push_u2(&mut out, 10);
    push_u2(&mut out, 11);
    push_u2(&mut out, 1);
    push_u2(&mut out, 7);
    push_u4(&mut out, 14);
    push_u2(&mut out, 1);
    push_u2(&mut out, 1);
    push_u4(&mut out, 2);
    out.extend_from_slice(&[0x01, 0xB0]);
    push_u2(&mut out, 0);
    push_u2(&mut out, 0);

    push_u2(&mut out, 0); // class attributes
    out
}
