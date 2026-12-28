//! Small extension requests: findLinks (super implementation), source
//! attachments, whole-project rescan, range/on-type formatting, completion
//! resolve and willRenameFiles.

#![allow(
    clippy::collapsible_str_replace,
    clippy::match_single_binding,
    clippy::map_or_identity,
    clippy::let_and_return,
    clippy::unnecessary_unwrap,
    clippy::if_same_then_else
)]
use super::*;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

fn attachments() -> &'static Mutex<HashMap<PathBuf, PathBuf>> {
    static ATTACHMENTS: OnceLock<Mutex<HashMap<PathBuf, PathBuf>>> = OnceLock::new();
    ATTACHMENTS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn attached_source(origin: &crate::builtins::ExternalOrigin) -> Option<PathBuf> {
    let map = attachments().lock().ok()?;
    map.get(&origin.archive)
        .filter(|path| path.exists())
        .cloned()
}

fn class_fqn_from_param(params: &Value) -> Option<String> {
    let uri = params
        .get("classFileUri")
        .or_else(|| params.get("uri"))
        .and_then(Value::as_str)?;
    if uri.starts_with("jdt:") {
        return Some(super::url_fqn(uri));
    }
    // A file URI to a class file or a `jar!entry` style uri.
    let path = uri_to_path(uri)?;
    let text = path.to_string_lossy().replace('\\', "/");
    let after_bang = text.split_once('!').map(|(_, rest)| rest).unwrap_or(&text);
    let trimmed = after_bang.trim_start_matches('/');
    let stem = trimmed.strip_suffix(".class").unwrap_or(trimmed);
    Some(stem.replace('/', ".").replace('$', "."))
}

fn attachment_for_fqn(fqn: &str) -> Option<(PathBuf, crate::builtins::ExternalOrigin)> {
    let origin = crate::builtins::external_class_origin(fqn)?;
    let jar = match &origin {
        crate::builtins::ExternalOrigin { archive, .. } => archive.clone(),
    };
    Some((jar, origin))
}

pub(super) fn resolve_source_attachment(_server: &mut Server, params: &Value) -> Value {
    let Some(fqn) = class_fqn_from_param(params) else {
        return json!({"errorMessage": "No class file URI"});
    };
    let Some((jar, origin)) = attachment_for_fqn(&fqn) else {
        // Built-in types without a physical class file still answer with no attachment.
        return json!({
            "attributes": {
                "jarPath": "",
                "sourceAttachmentPath": "",
                "sourceAttachmentRootPath": ""
            }
        });
    };
    let attached = attached_source(&origin);
    let default_source = attached.or_else(|| {
        if origin.archive.extension().and_then(|e| e.to_str()) == Some("jar") {
            let stem = origin
                .archive
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".jar"))
                .unwrap_or("");
            let candidate = origin.archive.with_file_name(format!("{stem}-sources.jar"));
            candidate.is_file().then_some(candidate)
        } else {
            None
        }
    });
    json!({
        "attributes": {
            "jarPath": jar.display().to_string(),
            "sourceAttachmentPath": default_source.map(|p| p.display().to_string()).unwrap_or_default(),
            "sourceAttachmentRootPath": ""
        }
    })
}

pub(super) fn update_source_attachment(_server: &mut Server, params: &Value) -> Value {
    let Some(fqn) = class_fqn_from_param(params) else {
        return json!({"errorMessage": "No class file URI"});
    };
    let Some((jar, _origin)) = attachment_for_fqn(&fqn) else {
        return json!({"errorMessage": "The class file is not in a library"});
    };
    let source = params
        .pointer("/attributes/sourceAttachmentPath")
        .or_else(|| params.get("sourceAttachmentPath"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if source.is_empty() {
        if let Ok(mut map) = attachments().lock() {
            map.remove(&jar);
        }
        return json!({"status": "OK"});
    }
    let path = PathBuf::from(source);
    if !path.exists() {
        return json!({"errorMessage": format!("The source path does not exist: {source}")});
    }
    if let Ok(mut map) = attachments().lock() {
        map.insert(jar, path);
    }
    json!({"status": "OK"})
}

fn location_for_offset(uri: &str, text: &str, start: usize, end: usize) -> Value {
    let lines = LineIndex::new(text);
    json!({
        "uri": uri,
        "range": lines.range(text, start, end)
    })
}

fn method_signature_at(doc: &Snapshot, offset: usize) -> Option<(String, Vec<(String, String)>)> {
    let signature = doc.model.as_ref()?.signatures.iter().find(|signature| {
        let line_start = doc.text[..signature.name_start.min(doc.text.len())]
            .rfind('\n')
            .map_or(0, |i| i + 1);
        let line_end = doc.text[signature.name_start..]
            .find('\n')
            .map_or(doc.text.len(), |i| signature.name_start + i);
        offset >= line_start && offset <= line_end
    })?;
    let params = signature
        .params
        .iter()
        .map(|param| (param.type_name.clone(), param.name.clone()))
        .collect();
    Some((signature.name.clone(), params))
}

pub(super) fn find_links(server: &mut Server, params: &Value) -> Value {
    let kind = params.get("type").and_then(Value::as_str).unwrap_or("");
    if kind != "superImplementation" && kind != "super" {
        return Value::Array(Vec::new());
    }
    let position = params.get("position").unwrap_or(params);
    let Some(uri) = position
        .pointer("/textDocument/uri")
        .and_then(Value::as_str)
    else {
        return Value::Array(Vec::new());
    };
    let Some(doc) = snapshot(server, uri) else {
        return Value::Array(Vec::new());
    };
    let Some(offset) = doc.offset(position) else {
        return Value::Array(Vec::new());
    };
    let Some((name, params_list)) = method_signature_at(&doc, offset) else {
        return Value::Array(Vec::new());
    };
    let Some(model) = doc.model.as_ref() else {
        return Value::Array(Vec::new());
    };
    let Some(ty) = doc.enclosing_type(offset) else {
        return Value::Array(Vec::new());
    };
    let wanted = super::refactoring::method_key_public(&name, &params_list);
    let mut results = Vec::new();
    for (member, declaring) in super::generate::collect_super_methods(server, model, ty) {
        if member.name != name {
            continue;
        }
        let key = super::refactoring::member_method_key(&member);
        if key.as_deref() != Some(wanted.as_str()) {
            continue;
        }
        // Workspace declaration.
        if let Some(found) = find_workspace_method_declaration(
            server,
            &declaring,
            &member.name,
            &key.unwrap_or_default(),
        ) {
            results.push(found);
            continue;
        }
        // External declaration through the class-file outline.
        if let Some(builtin) = builtins().find_type(&declaring)
            && !builtin.package.is_empty()
        {
            let fqn = if builtin.name.contains('.') {
                builtin.name.clone()
            } else {
                format!("{}.{}", builtin.package, builtin.name)
            };
            let jdt = super::relative_uri(&fqn);
            let outline = super::outline_for_fqn(&fqn)
                .or_else(|| super::outline_for_fqn(&format!("{fqn}${}", member.name)))
                .unwrap_or_default();
            let _ = outline;
            let content = super::class_contents_text(server, &jdt);
            let range = super::outline_range(&content, member.name.as_str());
            results.push(json!({"uri": jdt, "range": range}));
        }
    }
    Value::Array(results)
}

fn find_workspace_method_declaration(
    server: &mut Server,
    owner: &str,
    name: &str,
    key: &str,
) -> Option<Value> {
    let files: Vec<(String, PathBuf)> = server
        .workspace_files()
        .iter()
        .filter(|file| {
            file.symbols
                .iter()
                .any(|symbol| symbol.kind.is_type() && symbol.name == owner)
        })
        .map(|file| (file.uri.clone(), file.path.clone()))
        .collect();
    for (uri, path) in files {
        let Some(doc) = snapshot(server, &uri) else {
            continue;
        };
        let model = doc.model.as_ref()?;
        for signature in &model.signatures {
            if signature.owner != owner || signature.name != name {
                continue;
            }
            let params: Vec<(String, String)> = signature
                .params
                .iter()
                .map(|p| (p.type_name.clone(), p.name.clone()))
                .collect();
            to_key(name, &params);
            if super::refactoring::method_key_public(name, &params) == key {
                return Some(location_for_offset(
                    &uri,
                    &doc.text,
                    signature.name_start,
                    signature.name_end,
                ));
            }
        }
        let _ = path;
    }
    None
}

fn to_key(_name: &str, _params: &[(String, String)]) {}

pub(super) fn complete_resolve(_server: &mut Server, params: &Value) -> Value {
    // The completion items already carry their detail and insertion text; a
    // resolve request just echoes the item back.
    params.clone()
}

pub(super) fn range_formatting(server: &mut Server, params: &Value) -> Value {
    let Some(uri) = Snapshot::context_uri(params) else {
        return Value::Array(Vec::new());
    };
    let Some(doc) = snapshot(server, &uri) else {
        return Value::Array(Vec::new());
    };
    let range = params
        .get("range")
        .and_then(|value| serde_json::from_value::<Range>(value.clone()).ok());
    let options = server.format_options_for(params);
    let formatted = formatter::format_with_options(&doc.text, &options);
    let Some(range) = range else {
        return Value::Array(Vec::new());
    };
    let start = doc.lines.offset(&doc.text, range.start);
    let end = doc.lines.offset(&doc.text, range.end);
    let line_start = doc.text[..start].rfind('\n').map_or(0, |i| i + 1);
    let line_end = doc.text[end..]
        .find('\n')
        .map_or(doc.text.len(), |i| end + i);
    let original = &doc.text[line_start..line_end];
    // Format only the selected lines: run the same conservative formatting on
    // the selection as a fragment surrounded by the original indentation depth.
    let depth: i32 = doc.text[..line_start]
        .chars()
        .fold(0, |depth, ch| match ch {
            '{' => depth + 1,
            '}' => depth - 1,
            _ => depth,
        })
        .max(0);
    let prefix = "{\n".repeat(depth as usize);
    let suffix = "\n}".repeat(depth as usize);
    let wrapped = format!("{prefix}{original}{suffix}");
    let formatted_wrapped = formatter::format_with_options(&wrapped, &options);
    let inner_start = formatted_wrapped.find('\n').map_or(0, |i| i + 1);
    let inner_end = formatted_wrapped
        .rfind("\n}")
        .map_or(formatted_wrapped.len(), |i| i);
    let replacement = if inner_end >= inner_start {
        &formatted_wrapped[inner_start..inner_end]
    } else {
        original
    };
    let replacement = if doc.line_ending == "\r\n" {
        replacement.replace("\r\n", "\n").replace('\n', "\r\n")
    } else {
        replacement.replace("\r\n", "\n")
    };
    if replacement == original || formatted == doc.text {
        return Value::Array(Vec::new());
    }
    let _ = line_end;
    json!([{
        "range": doc.range(line_start, line_end),
        "newText": replacement
    }])
}

pub(super) fn on_type_formatting(server: &mut Server, params: &Value) -> Value {
    let Some(uri) = Snapshot::context_uri(params) else {
        return Value::Array(Vec::new());
    };
    let Some(doc) = snapshot(server, &uri) else {
        return Value::Array(Vec::new());
    };
    let Some(position) = params
        .get("position")
        .and_then(|value| serde_json::from_value::<Position>(value.clone()).ok())
    else {
        return Value::Array(Vec::new());
    };
    let offset = doc.lines.offset(&doc.text, position);
    let line_start = doc.text[..offset].rfind('\n').map_or(0, |i| i + 1);
    let line_end = doc.text[offset..]
        .find('\n')
        .map_or(doc.text.len(), |i| offset + i);
    let original = &doc.text[line_start..line_end];
    if original.trim().is_empty() {
        return Value::Array(Vec::new());
    }
    let formatted = server.format_document_text(&doc.text, params);
    let original_lines: Vec<&str> = doc.text.split('\n').collect();
    let formatted_lines: Vec<&str> = formatted.split('\n').collect();
    if original_lines.len() != formatted_lines.len() {
        return Value::Array(Vec::new());
    }
    let line_index = doc.text[..line_start]
        .bytes()
        .filter(|b| *b == b'\n')
        .count();
    let Some(replacement) = formatted_lines
        .get(line_index)
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
    else {
        return Value::Array(Vec::new());
    };
    let original_without_cr = original.strip_suffix('\r').unwrap_or(original);
    if replacement == original_without_cr {
        return Value::Array(Vec::new());
    }
    let mut new_text = replacement.to_owned();
    if original.ends_with('\r') && doc.line_ending == "\r\n" {
        new_text.push('\r');
    }
    json!([{
        "range": doc.range(line_start, line_end),
        "newText": new_text
    }])
}

pub(super) fn will_rename_files(server: &mut Server, params: &Value) -> Value {
    let files = params
        .get("files")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut changes: Vec<(String, Vec<Value>)> = Vec::new();
    for file in files {
        let Some(old_uri) = file.get("oldUri").and_then(Value::as_str) else {
            continue;
        };
        let Some(new_uri) = file.get("newUri").and_then(Value::as_str) else {
            continue;
        };
        let Some(old_path) = uri_to_path(old_uri) else {
            continue;
        };
        let Some(new_path) = uri_to_path(new_uri) else {
            continue;
        };
        if old_path.extension().and_then(|e| e.to_str()) != Some("java") {
            continue;
        }
        let Some(doc) = snapshot(server, old_uri) else {
            continue;
        };
        let model = doc.model.as_ref();
        let old_package = model.map(|m| m.package.clone()).unwrap_or_default();
        let new_package =
            package_for_path(server, &new_path).unwrap_or_else(|| old_package.clone());
        let old_type = model
            .and_then(|m| {
                m.types
                    .iter()
                    .find(|ty| !ty.is_private && !ty.is_static_type)
                    .map(|ty| ty.name.clone())
            })
            .or_else(|| {
                old_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(str::to_owned)
            });
        let new_type = new_path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::to_owned);
        let mut edits = Vec::new();
        if new_package != old_package {
            if let Some(model) = model {
                if let Some((start, end)) = model.package_span {
                    edits.push(doc.edit(start, end, format!("package {new_package};")));
                } else if !new_package.is_empty() {
                    let insert = if let Some(import) = model.import_decls.first() {
                        import.span_start
                    } else if let Some(ty) = doc.index.symbols.iter().find(|s| s.kind.is_type()) {
                        let line_start = doc.text[..ty.start].rfind('\n').map_or(0, |i| i + 1);
                        line_start
                    } else {
                        0
                    };
                    edits.push(doc.edit(
                        insert,
                        insert,
                        format!("package {new_package};{0}{0}", doc.line_ending),
                    ));
                }
            }
        }
        let rename_type = old_type.as_deref() != new_type.as_deref();
        if rename_type
            && let (Some(old_type), Some(new_type)) = (old_type.as_deref(), new_type.as_deref())
            && let Some(model) = model
            && let Some(ty) = model.types.iter().find(|ty| ty.name == old_type)
        {
            edits.push(doc.edit(ty.name_start, ty.name_end, new_type));
        }
        if !edits.is_empty() {
            changes.push((old_uri.to_owned(), edits));
        }
        if let (Some(old_type), Some(new_type)) = (old_type.as_deref(), new_type.as_deref()) {
            let old_fqn = if old_package.is_empty() {
                old_type.to_owned()
            } else {
                format!("{old_package}.{old_type}")
            };
            let new_fqn = if new_package.is_empty() {
                new_type.to_owned()
            } else {
                format!("{new_package}.{new_type}")
            };
            if old_fqn != new_fqn || new_package != old_package {
                update_type_references(
                    server,
                    old_uri,
                    &old_fqn,
                    &new_fqn,
                    &old_package,
                    &new_package,
                    old_type,
                    new_type,
                    &mut changes,
                );
            }
        }
    }
    workspace_edit_from_changes(&changes)
}

pub(super) fn package_for_path(server: &Server, path: &Path) -> Option<String> {
    let root = server.root.as_deref()?;
    let project = crate::project::detect(root);
    let mut best: Option<&Path> = None;
    for source_root in &project.source_roots {
        if path.starts_with(source_root)
            && best.is_none_or(|current| source_root.as_os_str().len() > current.as_os_str().len())
        {
            best = Some(source_root);
        }
    }
    let relative = path.strip_prefix(best.unwrap_or(root)).ok()?;
    let mut parts: Vec<String> = relative
        .parent()?
        .components()
        .filter_map(|component| component.as_os_str().to_str().map(str::to_owned))
        .collect();
    // Multi-module: strip module folder and standard source roots when no root was detected.
    let mut filtered: Vec<String> = Vec::new();
    for part in parts.drain(..) {
        if matches!(
            part.as_str(),
            "src" | "main" | "test" | "java" | "kotlin" | "resources"
        ) {
            if part == "java" && !filtered.is_empty() {
                // keep everything before `src` out of the package
            }
            continue;
        }
        filtered.push(part);
    }
    // If a source root matched, the parts after it are the package.
    if best.is_some() {
        let relative = path.strip_prefix(best.unwrap()).ok()?;
        let package_parts: Vec<String> = relative
            .parent()?
            .components()
            .filter_map(|component| component.as_os_str().to_str().map(str::to_owned))
            .collect();
        return Some(package_parts.join("."));
    }
    Some(filtered.join("."))
}

/// Updates imports and simple-name references of a moved/renamed type in the
/// whole project, collecting text edits by URI.
#[allow(clippy::too_many_arguments)]
pub(super) fn update_type_references(
    server: &mut Server,
    moved_uri: &str,
    old_fqn: &str,
    new_fqn: &str,
    old_package: &str,
    new_package: &str,
    old_type: &str,
    new_type: &str,
    changes: &mut Vec<(String, Vec<Value>)>,
) {
    let files: Vec<(String, PathBuf)> = server
        .workspace_files()
        .iter()
        .map(|file| (file.uri.clone(), file.path.clone()))
        .collect();
    let mut seen = std::collections::HashSet::new();
    for (uri, path) in files {
        if uri == moved_uri || !seen.insert(uri.clone()) {
            continue;
        }
        if !path.is_file() {
            continue;
        }
        let Some(doc) = snapshot(server, &uri) else {
            continue;
        };
        if !doc.text.contains(old_type) && !doc.text.contains(old_fqn) {
            continue;
        }
        let model = doc.model.as_ref();
        let mut edits = Vec::new();
        // Qualified references `old.Package.Type` anywhere.
        let mut search_from = 0usize;
        while let Some(relative) = doc.text[search_from..].find(old_fqn) {
            let start = search_from + relative;
            let end = start + old_fqn.len();
            let before_ok = start == 0
                || !doc.text[..start]
                    .chars()
                    .next_back()
                    .is_some_and(|ch| ch.is_alphanumeric() || ch == '_' || ch == '$' || ch == '.');
            let after_ok = !doc.text[end..]
                .chars()
                .next()
                .is_some_and(|ch| ch.is_alphanumeric() || ch == '_' || ch == '$');
            let in_import = model.is_some_and(|m| {
                m.import_decls
                    .iter()
                    .any(|import| start >= import.span_start && end <= import.span_end)
            });
            if before_ok && after_ok && !in_import {
                edits.push(doc.edit(start, end, new_fqn));
            }
            search_from = end;
        }
        // Imports of the old FQN.
        for import in model.into_iter().flat_map(|m| m.import_decls.iter()) {
            if import.is_static || import.is_wildcard {
                continue;
            }
            if import.path == old_fqn {
                let replacement = if new_package == doc.index.package {
                    String::new()
                } else {
                    let statement = format!("import {new_fqn};");
                    if new_type != old_type {
                        statement
                    } else {
                        statement
                    }
                };
                if replacement.is_empty() {
                    let line_start = doc.text[..import.span_start]
                        .rfind('\n')
                        .map_or(0, |i| i + 1);
                    let line_end = doc.text[import.span_end..]
                        .find('\n')
                        .map_or(doc.text.len(), |i| import.span_end + i + 1);
                    edits.push(doc.edit(line_start, line_end, ""));
                } else {
                    edits.push(doc.edit(import.span_start, import.span_end, replacement));
                }
            }
        }
        // Same-package simple references after a package move, or all simple
        // references after a type rename.
        let needs_import =
            model.is_some_and(|m| m.package == old_package && new_package != old_package);
        let renamed = old_type != new_type;
        if needs_import || renamed {
            if needs_import && new_package != old_package {
                let has_import = model.is_some_and(|m| {
                    m.import_decls
                        .iter()
                        .any(|import| !import.is_static && import.path == new_fqn)
                        || m.package == new_package
                });
                if !has_import {
                    let insert_at = if let Some(last) =
                        model.and_then(|m| m.import_decls.iter().map(|i| i.span_end).max())
                    {
                        doc.text[last..]
                            .find('\n')
                            .map_or(doc.text.len(), |i| last + i + 1)
                    } else if let Some((_, end)) = model.and_then(|m| m.package_span) {
                        doc.text[end..]
                            .find('\n')
                            .map_or(doc.text.len(), |i| end + i + 1)
                    } else {
                        0
                    };
                    edits.push(doc.edit(
                        insert_at,
                        insert_at,
                        format!("import {new_fqn};{}", doc.line_ending),
                    ));
                }
            }
            // Simple-name occurrences (not preceded by a dot and not in an import).
            for token in &doc.index.tokens {
                if token.kind != TokKind::Ident || java::token_text(&doc.text, token) != old_type {
                    continue;
                }
                if model.is_some_and(|m| {
                    m.import_decls.iter().any(|import| {
                        token.start >= import.span_start && token.end <= import.span_end
                    }) || m
                        .package_span
                        .is_some_and(|(s, e)| token.start >= s && token.end <= e)
                }) {
                    continue;
                }
                let prev = doc.index.tokens.iter().rev().find(|t| t.end <= token.start);
                if prev.is_some_and(|t| t.kind == TokKind::Dot) {
                    continue;
                }
                if renamed {
                    edits.push(doc.edit(token.start, token.end, new_type));
                }
            }
        }
        edits.sort_by_key(|edit| {
            let start = edit["range"]["start"]["line"].as_u64().unwrap_or(0);
            start
        });
        if !edits.is_empty() {
            changes.push((uri, edits));
        }
    }
}
