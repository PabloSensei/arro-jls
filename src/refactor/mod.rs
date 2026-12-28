//! JDT-LS compatible protocol extensions used by the Arro IDE: code generation,
//! refactorings, moves, class-file outlines, source attachments and the
//! remaining small extension requests.

use super::*;

mod classfile;
pub(crate) use classfile::jdt_uri_for_fqn;
mod extract;
pub(crate) use extract::{
    caret_selection, extract_method, has_expression_record, infer_expression_spans,
};
mod generate;
mod misc;
mod move_ref;
mod refactoring;

#[derive(Clone)]
pub(super) struct Snapshot {
    pub uri: String,
    pub path: Option<PathBuf>,
    pub text: String,
    pub lines: LineIndex,
    pub model: Option<SemanticModel>,
    pub index: JavaIndex,
    pub line_ending: String,
}

impl Snapshot {
    pub fn offset(&self, params: &Value) -> Option<usize> {
        let position = params
            .pointer("/range/start")
            .or_else(|| params.get("position"))
            .and_then(|value| serde_json::from_value::<Position>(value.clone()).ok())?;
        Some(self.lines.offset(&self.text, position))
    }

    pub fn context_uri(params: &Value) -> Option<String> {
        params
            .pointer("/textDocument/uri")
            .or_else(|| params.pointer("/context/textDocument/uri"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    pub fn range(&self, start: usize, end: usize) -> Range {
        self.lines.range(&self.text, start, end)
    }

    pub fn edit(&self, start: usize, end: usize, text: impl Into<String>) -> Value {
        json!({"range": self.range(start, end), "newText": text.into()})
    }

    pub fn enclosing_type(&self, offset: usize) -> Option<&crate::model::TypeInfo> {
        let model = self.model.as_ref()?;
        model
            .types
            .iter()
            .filter(|ty| {
                ty.kind.is_type()
                    && !ty.name.starts_with('<')
                    && ty.span_start <= offset
                    && offset <= ty.span_end
            })
            .min_by_key(|ty| ty.span_end.saturating_sub(ty.span_start))
    }
}

pub(super) fn snapshot(server: &mut Server, uri: &str) -> Option<Snapshot> {
    if let Some(document) = server.open.get(uri) {
        let line_ending = line_ending_of(&document.text);
        return Some(Snapshot {
            uri: uri.to_owned(),
            path: document.path.clone(),
            text: document.text.clone(),
            lines: document.lines.clone(),
            model: document.model.clone(),
            index: document.index.clone(),
            line_ending,
        });
    }
    let path = uri_to_path(uri)?;
    let text = read_text_file(&path)?;
    let document = Document::new(uri, text, None, server.files.is_some());
    let line_ending = line_ending_of(&document.text);
    Some(Snapshot {
        uri: uri.to_owned(),
        path: Some(path),
        text: document.text,
        lines: document.lines,
        model: document.model,
        index: document.index,
        line_ending,
    })
}

pub(super) fn read_text_file(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    Some(text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned())
}

pub(super) fn line_ending_of(text: &str) -> String {
    if text.contains("\r\n") {
        "\r\n".to_owned()
    } else {
        "\n".to_owned()
    }
}

pub(super) fn text_edits(uri: &str, edits: Vec<Value>) -> Value {
    json!({"changes": {uri: edits}})
}

pub(super) fn workspace_edit_from_changes(changes: &[(String, Vec<Value>)]) -> Value {
    let mut map = serde_json::Map::new();
    for (uri, edits) in changes {
        if edits.is_empty() {
            continue;
        }
        let entry = map
            .entry(uri.clone())
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Value::Array(list) = entry {
            list.extend(edits.iter().cloned());
        }
    }
    json!({"changes": Value::Object(map)})
}

pub(super) fn error_reply(message: impl Into<String>) -> Value {
    json!({"errorMessage": message.into()})
}

pub(super) fn empty_edit() -> Value {
    json!({"changes": {}})
}

pub(super) fn reimport(server: &mut Server) {
    server.files = None;
    server.member_completion_cache.clear();
    server.code_lens_cache.clear();
    crate::semantic::clear();
    if let Some(root) = &server.root {
        crate::lombok::configure(root);
        let project = crate::project::detect(root);
        crate::builtins::configure_external(&project);
    }
    server.start_background_scan();
}

fn commands() -> Vec<&'static str> {
    vec![
        "java.apply.workspaceEdit",
        "java.action.applyRefactoringCommand",
        "java.action.rename",
        "java.project.import",
        "java.project.resolveSourceAttachment",
        "java.project.updateSourceAttachment",
        "vscode.java.startDebugSession",
        "vscode.java.resolveMainClass",
    ]
}

pub(super) fn advertised_commands() -> Vec<&'static str> {
    commands()
}

/// Handles one `java/*` request. `Err` is an LSP error code and message.
pub(super) fn handle_request(
    server: &mut Server,
    method: &str,
    params: &Value,
    send: &mut dyn FnMut(Value),
) -> Result<Value, (i64, String)> {
    let result = match method {
        "java/classFileContents" => classfile::class_file_contents(server, params),
        "java/findLinks" => misc::find_links(server, params),
        "java/buildWorkspace" => Value::Bool(true),
        "java/project.import" => {
            reimport(server);
            json!({"status": "OK"})
        }
        "java/listOverridableMethods" => generate::list_overridable_methods(server, params),
        "java/addOverridableMethods" => generate::add_overridable_methods(server, params),
        "java/checkConstructorsStatus" => generate::check_constructors_status(server, params),
        "java/generateConstructors" => generate::generate_constructors(server, params),
        "java/resolveUnimplementedAccessors" => {
            generate::resolve_unimplemented_accessors(server, params)
        }
        "java/generateAccessors" => generate::generate_accessors(server, params),
        "java/checkHashCodeEqualsStatus" => generate::check_hash_code_equals_status(server, params),
        "java/generateHashCodeEquals" => generate::generate_hash_code_equals(server, params),
        "java/checkToStringStatus" => generate::check_to_string_status(server, params),
        "java/generateToString" => generate::generate_to_string(server, params),
        "java/checkDelegateMethodsStatus" => {
            generate::check_delegate_methods_status(server, params)
        }
        "java/generateDelegateMethods" => generate::generate_delegate_methods(server, params),
        "java/inferSelection" => refactoring::infer_selection(server, params),
        "java/getRefactorEdit" => refactoring::get_refactor_edit(server, params, send),
        "java/checkExtractInterfaceStatus" => {
            refactoring::check_extract_interface_status(server, params)
        }
        "java/getChangeSignatureInfo" => refactoring::change_signature_info(server, params),
        "java/getMoveDestinations" => move_ref::move_destinations(server, params),
        "java/move" => move_ref::move_request(server, params),
        "java/project.resolveSourceAttachment" => misc::resolve_source_attachment(server, params),
        "java/project.updateSourceAttachment" => misc::update_source_attachment(server, params),
        _ => {
            return Err((-32601, format!("method not found: {method}")));
        }
    };
    Ok(result)
}

pub(super) fn execute_command(
    server: &mut Server,
    params: &Value,
    send: &mut dyn FnMut(Value),
) -> Result<Value, String> {
    let command = params
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let arguments = params
        .get("arguments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    match command {
        "java.apply.workspaceEdit" => {
            if let Some(edit) = arguments.first() {
                send(json!({
                    "jsonrpc": "2.0",
                    "method": "workspace/applyEdit",
                    "params": {"edit": edit}
                }));
            }
            Ok(Value::Null)
        }
        "java.action.applyRefactoringCommand" | "java.action.rename" => Ok(Value::Null),
        "java.project.import" => {
            reimport(server);
            Ok(json!({"status": "OK"}))
        }
        "java.project.resolveSourceAttachment" => {
            let argument = arguments.first().cloned().unwrap_or(Value::Null);
            Ok(misc::resolve_source_attachment(server, &argument))
        }
        "java.project.updateSourceAttachment" => {
            let argument = arguments.first().cloned().unwrap_or(Value::Null);
            Ok(misc::update_source_attachment(server, &argument))
        }
        _ => Err(format!("unknown command: {command}")),
    }
}

pub(super) fn complete_resolve(server: &mut Server, params: &Value) -> Value {
    misc::complete_resolve(server, params)
}

pub(super) fn edits_values(doc: &Snapshot, edits: &[(usize, usize, String)]) -> Vec<Value> {
    let mut sorted = edits.to_vec();
    sorted.sort_by_key(|edit| (edit.0, edit.1));
    sorted
        .into_iter()
        .map(|(start, end, text)| doc.edit(start, end, text))
        .collect()
}

pub(super) fn url_fqn(uri: &str) -> String {
    classfile::fqn_from_jdt_uri_public(uri).unwrap_or_default()
}

pub(super) fn relative_uri(fqn: &str) -> String {
    classfile::jdt_uri_for_fqn(fqn)
}

pub(super) fn class_contents_text(server: &mut Server, uri: &str) -> String {
    classfile::class_file_contents(server, &json!({"uri": uri}))
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

pub(super) fn outline_range(outline: &str, name: &str) -> Range {
    classfile::outline_declaration_range(outline, name)
}

pub(super) fn outline_for_fqn(fqn: &str) -> Option<String> {
    classfile::outline_for_fqn(fqn)
}

pub(super) fn range_formatting(server: &mut Server, params: &Value) -> Value {
    misc::range_formatting(server, params)
}

pub(super) fn on_type_formatting(server: &mut Server, params: &Value) -> Value {
    misc::on_type_formatting(server, params)
}

pub(super) fn will_rename_files(server: &mut Server, params: &Value) -> Value {
    misc::will_rename_files(server, params)
}

pub(super) fn code_action_extras(server: &mut Server, uri: &str, params: &Value) -> Vec<Value> {
    refactoring::code_action_extras(server, uri, params)
}
