//! Integration tests for Lombok expansion, generated source folders,
//! module-info/package-info handling and multi-release project layout.

use std::fs;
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
        self.request("initialize", json!({
            "rootUri": uri(root),
            "capabilities": {"textDocument": {"completion": {"completionItem": {"snippetSupport": false}}}}
        }));
        self.notify("initialized", json!({}));
        let _ = self.request("workspace/symbol", json!({"query": "zzzzzz-no-match"}));
    }
    fn open(&mut self, uri: &str, text: &str) -> Vec<Value> {
        self.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": {"uri": uri, "languageId": "java", "version": 1, "text": text}
            }),
        );
        loop {
            let message = self.recv();
            if message.get("method").and_then(Value::as_str)
                == Some("textDocument/publishDiagnostics")
                && message.pointer("/params/uri").and_then(Value::as_str) == Some(uri)
            {
                return message
                    .pointer("/params/diagnostics")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
            }
        }
    }
    fn change(&mut self, uri: &str, text: &str, version: i64) {
        self.notify(
            "textDocument/didChange",
            json!({
                "textDocument": {"uri": uri, "version": version},
                "contentChanges": [{"text": text}]
            }),
        );
    }
    fn shutdown(mut self) {
        let _ = self.request("shutdown", Value::Null);
        self.notify("exit", Value::Null);
        let _ = self.child.wait();
    }
}

fn uri(path: &Path) -> String {
    format!("file:///{}", path.to_string_lossy().replace('\\', "/"))
}

fn temp_project(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("arro-jls-lombok-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

fn write(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

fn write_lombok_stubs(root: &Path) {
    for name in [
        "Getter",
        "Setter",
        "Data",
        "Value",
        "With",
        "ToString",
        "EqualsAndHashCode",
        "NoArgsConstructor",
        "RequiredArgsConstructor",
        "AllArgsConstructor",
        "Accessors",
        "NonNull",
        "Slf4j",
        "SuperBuilder",
        "SneakyThrows",
    ] {
        write(
            root,
            &format!("src/lombok/{name}.java"),
            &format!(
                "package lombok; public @interface {name} {{ AccessLevel value() default AccessLevel.PUBLIC; String staticName() default \"\"; boolean fluent() default false; boolean chain() default false; boolean toBuilder() default false; String builderClassName() default \"\"; String builderMethodName() default \"builder\"; String buildMethodName() default \"build\"; }}"
            ),
        );
    }
    write(
        root,
        "src/org/slf4j/Logger.java",
        "package org.slf4j; public interface Logger { void info(String message); }",
    );
    write(
        root,
        "src/lombok/AccessLevel.java",
        "package lombok; public enum AccessLevel { PUBLIC, PROTECTED, PACKAGE, PRIVATE, NONE }",
    );
    write(
        root,
        "src/lombok/Builder.java",
        "package lombok; public @interface Builder { @interface Default {} String builderClassName() default \"\"; String builderMethodName() default \"builder\"; String buildMethodName() default \"build\"; boolean toBuilder() default false; }",
    );
}

fn errors(diagnostics: &[Value]) -> Vec<&Value> {
    diagnostics.iter().filter(|d| d["severity"] == 1).collect()
}

#[test]
fn lombok_generates_members_for_completion_hover_and_definition() {
    let root = temp_project("core");
    write_lombok_stubs(&root);
    write(
        &root,
        "lombok.config",
        "lombok.accessors.fluent = true\nlombok.accessors.chain = true\nlombok.log.fieldName = logger\n",
    );
    let source = r#"package app;
import lombok.*;
@Getter @Setter @With @Slf4j
class Person {
    private String name;
    private boolean active;
}
@Data @Builder
class Box {
    private String label;
}
public class Main {
    void run() {
        Person p = new Person();
        p.name("bob");
        String n = p.name();
        boolean a = p.active();
        Person q = p.withName("x");
        Box b = Box.builder().label("x").build();
        String l = b.label();
        String t = b.toString();
        Person.logger.info("x");
    }
}
"#;
    let file = root.join("src/app/Main.java");
    write(&root, "src/app/Main.java", source);
    let file_uri = uri(&file);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&file_uri, source);
    let errors = errors(&diagnostics);
    assert!(errors.is_empty(), "unexpected errors: {errors:?}");
    let lines: Vec<&str> = source.lines().collect();
    let hover_line = lines
        .iter()
        .position(|line| line.contains("String n = p.name();"))
        .unwrap();
    let hover = client.request(
        "textDocument/hover",
        json!({
            "textDocument": {"uri": file_uri},
            "position": {"line": hover_line, "character": 24}
        }),
    );
    let hover_text = hover["contents"]["value"].as_str().unwrap_or("");
    assert!(hover_text.contains("String name()"), "{hover_text}");
    let definition = client.request(
        "textDocument/definition",
        json!({
            "textDocument": {"uri": file_uri},
            "position": {"line": hover_line, "character": 22}
        }),
    );
    assert!(
        definition.as_array().is_some_and(|items| !items.is_empty()),
        "{definition}"
    );
    let logger_line = lines
        .iter()
        .position(|line| line.contains("Person.logger.info"))
        .unwrap();
    let modified = source.replace(
        "        Person.logger.info(\"x\");",
        "        Person.logger.info(\"x\", \"y\");",
    );
    client.change(&file_uri, &modified, 2);
    let completion = client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": file_uri},
            "position": {"line": logger_line, "character": "        Person.logger.".len()}
        }),
    );
    let labels: Vec<String> = completion["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["label"].as_str().map(str::to_owned))
        .collect();
    assert!(
        labels.iter().any(|l| l == "info"),
        "labels={labels:?} completion={completion}"
    );
    let modified = source.replace("        String n = p.name();", "        String n = p.");
    client.change(&file_uri, &modified, 3);
    let completion = client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": file_uri},
            "position": {"line": hover_line, "character": "        String n = p.".len()}
        }),
    );
    let labels: Vec<String> = completion["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["label"].as_str().map(str::to_owned))
        .collect();
    assert!(labels.iter().any(|l| l == "name"), "{labels:?}");
    assert!(labels.iter().any(|l| l == "withName"), "{labels:?}");
    assert!(labels.iter().any(|l| l == "active"), "{labels:?}");
    client.shutdown();
}

#[test]
fn generated_sources_are_indexed_and_missing_generated_types_are_silent() {
    let root = temp_project("generated");
    write(
        &root,
        "target/generated-sources/annotations/gen/Generated.java",
        "package gen; public class Generated { public static String value() { return \"ok\"; } }",
    );
    let source = "package app;\nimport gen.Generated;\npublic class Main { String run() { return Generated.value(); } }\n";
    write(&root, "src/app/Main.java", source);
    let main_file = root.join("src/app/Main.java");
    let main_uri = uri(&main_file);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&main_uri, source);
    assert!(errors(&diagnostics).is_empty(), "{diagnostics:?}");
    let definition = client.request(
        "textDocument/definition",
        json!({
            "textDocument": {"uri": main_uri},
            "position": {"line": 2, "character": 53}
        }),
    );
    let definition_text = definition.to_string();
    assert!(
        definition_text.contains("Generated.java"),
        "{definition_text}"
    );
    client.shutdown();

    let root = temp_project("missing-generated");
    fs::create_dir_all(root.join("build/generated")).unwrap();
    write(
        &root,
        "pom.xml",
        "<project><dependencies><dependency><artifactId>mapstruct</artifactId></dependency></dependencies></project>",
    );
    let source = "package app;\nimport gen.MissingGenerated;\npublic class Main { MissingGenerated value; }\n";
    write(&root, "src/app/Main.java", source);
    let main_file = root.join("src/app/Main.java");
    let main_uri = uri(&main_file);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&main_uri, source);
    assert!(errors(&diagnostics).is_empty(), "{diagnostics:?}");
    client.shutdown();
}

#[test]
fn module_info_package_info_are_handled() {
    let root = temp_project("modules");
    write(
        &root,
        "src/module-info.java",
        "module demo.app { requires java.base; exports app; }\n",
    );
    write(
        &root,
        "src/app/package-info.java",
        "/** Package docs. */\npackage app;\n",
    );
    let source = "package app;\npublic class Main { String value() { return \"x\"; } }\n";
    write(&root, "src/app/Main.java", source);
    let module_file = root.join("src/module-info.java");
    let main_file = root.join("src/app/Main.java");
    let module_uri = uri(&module_file);
    let main_uri = uri(&main_file);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&module_uri, &fs::read_to_string(&module_file).unwrap());
    assert!(errors(&diagnostics).is_empty(), "{diagnostics:?}");
    let diagnostics = client.open(&main_uri, source);
    assert!(errors(&diagnostics).is_empty(), "{diagnostics:?}");
    let hover = client.request(
        "textDocument/hover",
        json!({
            "textDocument": {"uri": main_uri},
            "position": {"line": 1, "character": 28}
        }),
    );
    assert!(
        hover["contents"]["value"]
            .as_str()
            .unwrap_or("")
            .contains("String value()"),
        "{hover}"
    );
    client.shutdown();
}

#[test]
fn plain_typos_are_reported_even_with_empty_generated_dirs() {
    let root = temp_project("plain-typos");
    fs::create_dir_all(root.join("target/generated-sources/annotations")).unwrap();
    fs::create_dir_all(root.join("build/generated")).unwrap();
    let source = "package app;\nimport com.example.MissingType;\npublic class Main {\n  MissingType field;\n  void f() { absentMethod(); int x = absentField; }\n}\n";
    write(&root, "src/app/Main.java", source);
    let main_file = root.join("src/app/Main.java");
    let main_uri = uri(&main_file);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&main_uri, source);
    let messages: Vec<String> = errors(&diagnostics)
        .iter()
        .filter_map(|d| d["message"].as_str().map(str::to_owned))
        .collect();
    assert!(
        messages
            .iter()
            .any(|m| m.contains("com.example.MissingType")),
        "{messages:?}"
    );
    assert!(
        messages.iter().any(|m| m.contains("MissingType")),
        "{messages:?}"
    );
    assert!(
        messages.iter().any(|m| m.contains("absentMethod")),
        "{messages:?}"
    );
    assert!(
        messages.iter().any(|m| m.contains("absentField")),
        "{messages:?}"
    );
    client.shutdown();

    // With real generated output, only packages of generated sources are
    // treated as plausible; typos elsewhere are still reported.
    let root = temp_project("generated-plausible");
    write(
        &root,
        "target/generated-sources/openapi/src/main/java/gen/api/GeneratedApi.java",
        "package gen.api; public class GeneratedApi {}",
    );
    let source = "package app;\nimport gen.api.MissingApi;\nimport com.typo.Missing;\npublic class Main { MissingApi a; Missing b; }\n";
    write(&root, "src/app/Main.java", source);
    let main_file = root.join("src/app/Main.java");
    let main_uri = uri(&main_file);
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&main_uri, source);
    let messages: Vec<String> = errors(&diagnostics)
        .iter()
        .filter_map(|d| d["message"].as_str().map(str::to_owned))
        .collect();
    assert!(
        !messages.iter().any(|m| m.contains("MissingApi")),
        "{messages:?}"
    );
    assert!(
        messages.iter().any(|m| m.contains("com.typo.Missing")),
        "{messages:?}"
    );
    assert!(
        messages.iter().all(|m| !m.contains("MissingApi")),
        "{messages:?}"
    );
    client.shutdown();
}

#[test]
fn duplicate_type_copy_prefers_normal_source_root() {
    let root = temp_project("duplicate-source");
    let src_copy = "package p;\npublic class Thing { public static int value() { return 1; } }\n";
    let target_copy =
        "package p;\npublic class Thing { public static int value() { return 2; } }\n";
    write(&root, "src/p/Thing.java", src_copy);
    write(
        &root,
        "target/generated-sources/openapi/src/main/java/p/Thing.java",
        target_copy,
    );
    let use_source = "package p;\npublic class Use { int x = Thing.value(); }\n";
    write(&root, "src/p/Use.java", use_source);
    let use_uri = uri(&root.join("src/p/Use.java"));
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&use_uri, use_source);
    assert!(errors(&diagnostics).is_empty(), "{diagnostics:?}");
    let char = use_source
        .lines()
        .nth(1)
        .and_then(|line| line.find("Thing"))
        .unwrap();
    let definition = client.request(
        "textDocument/definition",
        json!({
            "textDocument": {"uri": use_uri},
            "position": {"line": 1, "character": char}
        }),
    );
    let text = definition.to_string();
    assert!(text.contains("/src/p/Thing.java"), "{text}");
    assert!(!text.contains("target/generated-sources"), "{text}");
    client.shutdown();
}

#[test]
fn duplicate_generated_copies_prefer_build_output_copy() {
    let root = temp_project("duplicate-generated");
    let source = "package p;
public class Thing { public static int value() { return 1; } int f() { return value(); } }
";
    write(
        &root,
        "apollo-portal/generated-sources/openapi/src/main/java/p/Thing.java",
        source,
    );
    write(
        &root,
        "apollo-portal/target/generated-sources/openapi/src/main/java/p/Thing.java",
        source,
    );
    let non_target_uri =
        uri(&root.join("apollo-portal/generated-sources/openapi/src/main/java/p/Thing.java"));
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&non_target_uri, source);
    assert!(errors(&diagnostics).is_empty(), "{diagnostics:?}");
    let char = source
        .lines()
        .nth(1)
        .and_then(|line| line.find("value();"))
        .unwrap();
    let definition = client.request(
        "textDocument/definition",
        json!({
            "textDocument": {"uri": non_target_uri},
            "position": {"line": 1, "character": char}
        }),
    );
    let text = definition.to_string();
    assert!(
        text.contains("/target/generated-sources/openapi/src/main/java/p/Thing.java"),
        "{text}"
    );
    client.shutdown();
}

#[test]
fn sneaky_throws_only_silences_its_method() {
    let root = temp_project("sneaky-scope");
    write_lombok_stubs(&root);
    let source = "package app;
import lombok.SneakyThrows;
public class Main {
  @SneakyThrows
  void annotated() {
    throw new java.io.IOException();
  }
  void plain() {
    throw new java.io.IOException();
  }
  @SneakyThrows
  Main() {
    throw new java.io.IOException();
  }
}
";
    write(&root, "src/app/Main.java", source);
    let main_uri = uri(&root.join("src/app/Main.java"));
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&main_uri, source);
    let error_lines: Vec<i64> = errors(&diagnostics)
        .iter()
        .filter_map(|d| d.pointer("/range/start/line").and_then(Value::as_i64))
        .collect();
    assert!(error_lines.contains(&8), "{diagnostics:?}");
    assert!(!error_lines.contains(&5), "{diagnostics:?}");
    assert!(!error_lines.contains(&13), "{diagnostics:?}");
    client.shutdown();
}

#[test]
fn accessors_annotation_prefix_is_applied_to_generated_accessors() {
    let root = temp_project("accessors-prefix");
    write_lombok_stubs(&root);
    let source = "package app;
import lombok.Getter;
import lombok.Setter;
import lombok.Accessors;
@Getter @Setter @Accessors(prefix = \"f\")
class Person {
  private String fName;
  private int fAge;
}
@Getter @Setter
@Accessors(prefix = {\"m\", \"s\"})
class Measure {
  private int mValue;
  private String sLabel;
}
class Use {
  String run(Person p, Measure m) {
    p.setName(\"x\");
    int age = p.getAge();
    m.setValue(1);
    String label = m.getLabel();
    return p.getName() + age + label;
  }
}
";
    write(&root, "src/app/Person.java", source);
    let main_uri = uri(&root.join("src/app/Person.java"));
    let mut client = Client::start();
    client.initialize(&root);
    let diagnostics = client.open(&main_uri, source);
    assert!(errors(&diagnostics).is_empty(), "{diagnostics:?}");
    client.shutdown();
}
