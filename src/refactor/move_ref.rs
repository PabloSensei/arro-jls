//! `java/getMoveDestinations` and `java/move`: moving files/classes to other
//! packages, types to another file/type, and static or instance members to
//! another type, updating references across the project.

#![allow(clippy::map_identity)]
use super::*;
use crate::model::{MemberType, TypeInfo};
use std::collections::HashSet;

fn project_name(server: &Server, path: &Path) -> String {
    let root = server.root.as_deref().unwrap_or(Path::new(""));
    path.strip_prefix(root)
        .ok()
        .and_then(|relative| relative.components().next())
        .and_then(|component| component.as_os_str().to_str())
        .map(str::to_owned)
        .filter(|first| {
            let candidate = root.join(first);
            if candidate.is_file() {
                return false;
            }
            // Only treat the first folder as a module when the root is a multi-module build.
            candidate.join("pom.xml").is_file()
                || candidate.join("build.gradle").is_file()
                || candidate.join("build.gradle.kts").is_file()
        })
        .unwrap_or_default()
}

fn source_roots(server: &Server) -> Vec<PathBuf> {
    let Some(root) = &server.root else {
        return Vec::new();
    };
    let project = crate::project::detect(root);
    if project.source_roots.is_empty() {
        vec![root.clone()]
    } else {
        project.source_roots
    }
}

pub(super) fn move_destinations(server: &mut Server, params: &Value) -> Value {
    let kind = params
        .get("moveKind")
        .and_then(Value::as_str)
        .unwrap_or("moveResource");
    match kind {
        "moveInstanceMethod" => {
            let Some((doc, offset)) = params
                .get("params")
                .and_then(|ctx| {
                    let uri = Snapshot::context_uri(ctx)?;
                    let doc = snapshot(server, &uri)?;
                    let offset = doc.offset(ctx)?;
                    Some((doc, offset))
                })
                .or(None)
            else {
                return json!({"destinations": []});
            };
            let Some(ty) = doc.enclosing_type(offset) else {
                return json!({"destinations": []});
            };
            let _ = server.workspace_files();
            let mut names = std::collections::HashSet::new();
            let mut destinations = Vec::new();
            for member in &ty.members {
                if member.kind == SymbolKind::Field && !member.is_static {
                    let (base, _) = split_type_display(&member.type_display);
                    if is_workspace_type(server, base) && names.insert(member.name.clone()) {
                        destinations.push(json!({
                            "displayName": member.name,
                            "name": member.name,
                            "type": base,
                            "isField": true,
                        }));
                    }
                }
            }
            // Parameters of the method at the caret whose type is a workspace type.
            if let Some(model) = doc.model.as_ref()
                && let Some(signature) = model.signatures.iter().find(|signature| {
                    let in_body = signature
                        .body_span
                        .is_some_and(|(start, end)| offset >= start && offset <= end);
                    let in_header = offset >= signature.name_start.saturating_sub(256)
                        && offset <= signature.params_span.1;
                    in_body || in_header
                })
            {
                for param in &signature.params {
                    let (base, _) = split_type_display(&param.type_name);
                    if is_workspace_type(server, base) && names.insert(param.name.clone()) {
                        destinations.push(json!({
                            "displayName": param.name,
                            "name": param.name,
                            "type": base,
                            "isParameter": true,
                        }));
                    }
                }
            }
            json!({"destinations": destinations})
        }
        "moveStaticMember" | "moveMember" => {
            let _ = server.workspace_files();
            let mut seen = HashSet::new();
            let mut destinations = Vec::new();
            let files: Vec<(String, String)> = server
                .files
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .filter_map(|file| {
                    file.symbols
                        .iter()
                        .find(|symbol| symbol.kind.is_type())
                        .map(|symbol| (file.package.clone(), symbol.name.clone()))
                })
                .collect();
            for (package, name) in files {
                let handle = if package.is_empty() {
                    name.clone()
                } else {
                    format!("{package}.{name}")
                };
                if !seen.insert(handle.clone()) {
                    continue;
                }
                destinations.push(json!({
                    "displayName": name,
                    "name": name,
                    "type": package,
                    "handle": handle,
                    "package": package,
                }));
            }
            destinations.sort_by(|a, b| a["displayName"].as_str().cmp(&b["displayName"].as_str()));
            json!({"destinations": destinations})
        }
        _ => {
            // moveResource: every package folder of the project.
            let root = server.root.clone().unwrap_or_default();
            let _ = server.workspace_files();
            let source_paths: Vec<PathBuf> = params
                .get("sourceUris")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|value| value.as_str().and_then(uri_to_path))
                .collect();
            let mut seen = HashSet::new();
            let mut destinations = Vec::new();
            let files: Vec<(String, PathBuf)> = server
                .files
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .filter(|file| !file.path.as_os_str().is_empty())
                .map(|file| (file.package.clone(), file.path.clone()))
                .collect();
            for (package, path) in files {
                let Some(folder) = path.parent().map(Path::to_path_buf) else {
                    continue;
                };
                if !seen.insert(folder.clone()) {
                    continue;
                }
                if source_paths
                    .iter()
                    .any(|source| source.parent().is_some_and(|parent| parent == folder))
                {
                    continue;
                }
                let relative = folder
                    .strip_prefix(&root)
                    .map(|p| p.display().to_string().replace('\\', "/"))
                    .unwrap_or_else(|_| folder.display().to_string().replace('\\', "/"));
                let module = project_name(server, &folder);
                let display = if package.is_empty() {
                    "(default package)".to_owned()
                } else {
                    package.clone()
                };
                let mut destination = json!({
                    "displayName": display,
                    "name": package,
                    "package": package,
                    "path": relative,
                    "uri": path_to_uri(&folder),
                });
                if !module.is_empty() {
                    destination["project"] = json!(module);
                }
                destinations.push(destination);
            }
            destinations.sort_by(|a, b| {
                a["displayName"]
                    .as_str()
                    .cmp(&b["displayName"].as_str())
                    .then_with(|| a["path"].as_str().cmp(&b["path"].as_str()))
            });
            json!({"destinations": destinations})
        }
    }
}

fn is_workspace_type(server: &Server, name: &str) -> bool {
    server.files.as_deref().unwrap_or(&[]).iter().any(|file| {
        file.symbols
            .iter()
            .any(|symbol| symbol.kind.is_type() && symbol.name == name)
    })
}

fn destination_text(destination: &Value) -> String {
    if let Some(text) = destination.as_str() {
        return text.to_owned();
    }
    if let Some(handle) = destination.get("handle").and_then(Value::as_str) {
        return handle.to_owned();
    }
    if let Some(package) = destination.get("package").and_then(Value::as_str)
        && let Some(name) = destination
            .get("type")
            .or_else(|| destination.get("name"))
            .and_then(Value::as_str)
    {
        return if package.is_empty() {
            name.to_owned()
        } else {
            format!("{package}.{name}")
        };
    }
    destination
        .get("name")
        .or_else(|| destination.get("type"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

pub(super) fn move_request(server: &mut Server, params: &Value) -> Value {
    let kind = params
        .get("moveKind")
        .and_then(Value::as_str)
        .unwrap_or("moveResource");
    let source_uri = params
        .get("sourceUris")
        .and_then(Value::as_array)
        .and_then(|uris| uris.first())
        .and_then(Value::as_str)
        .map(str::to_owned);
    let Some(source_uri) = source_uri else {
        return error_reply("No source URI to move");
    };
    let destination = params.get("destination").cloned().unwrap_or(Value::Null);
    let update_references = params
        .get("updateReferences")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let result = match kind {
        "moveResource" => move_resource(server, &source_uri, &destination, update_references),
        "moveType" => move_type(server, &source_uri, params, &destination, update_references),
        "moveStaticMember" | "moveMember" => {
            move_member(server, &source_uri, params, &destination, false)
        }
        "moveInstanceMethod" => move_member(server, &source_uri, params, &destination, true),
        _ => Err(format!("Unknown move kind: {kind}")),
    };
    match result {
        Ok(edit) => edit,
        Err(message) => error_reply(message),
    }
}

fn move_resource(
    server: &mut Server,
    source_uri: &str,
    destination: &Value,
    update_references: bool,
) -> Result<Value, String> {
    let Some(doc) = snapshot(server, source_uri) else {
        return Err("The source file is not available".to_owned());
    };
    let Some(old_path) = doc.path.clone() else {
        return Err("The source is not a file".to_owned());
    };
    let model = doc.model.as_ref().ok_or("The source cannot be parsed")?;
    let old_package = model.package.clone();
    let new_package = destination
        .get("package")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| destination.as_str().map(str::to_owned))
        .unwrap_or_default();
    let target_folder = destination
        .get("uri")
        .and_then(Value::as_str)
        .and_then(uri_to_path)
        .or_else(|| {
            destination
                .get("path")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        });
    let Some(folder) = target_folder else {
        return Err("The destination has no folder".to_owned());
    };
    let file_name = old_path
        .file_name()
        .ok_or("The source has no file name")?
        .to_os_string();
    let new_path = folder.join(file_name);
    if new_path == old_path || new_package == old_package && new_path == old_path {
        return Err("The file already lives in that package".to_owned());
    }
    if new_path.exists() && new_path != old_path {
        return Err(format!("A file already exists at {}", new_path.display()));
    }
    let top_type = model
        .types
        .iter()
        .find(|ty| !ty.is_private && !ty.is_static_type)
        .map(|ty| ty.name.clone())
        .or_else(|| {
            old_path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_owned)
        })
        .ok_or("Cannot determine the type name")?;
    let mut moved_edits: Vec<(usize, usize, String)> = Vec::new();
    if new_package != old_package {
        if let Some((start, end)) = model.package_span {
            moved_edits.push((start, end, format!("package {new_package};")));
        } else if !new_package.is_empty() {
            let insert = model
                .import_decls
                .first()
                .map(|import| import.span_start)
                .or_else(|| {
                    doc.index
                        .symbols
                        .iter()
                        .find(|s| s.kind.is_type())
                        .map(|s| s.start)
                })
                .unwrap_or(0);
            moved_edits.push((
                insert,
                insert,
                format!("package {new_package};{0}{0}", doc.line_ending),
            ));
        }
    }
    let old_fqn = if old_package.is_empty() {
        top_type.clone()
    } else {
        format!("{old_package}.{top_type}")
    };
    let new_fqn = if new_package.is_empty() {
        top_type.clone()
    } else {
        format!("{new_package}.{top_type}")
    };
    let new_uri = path_to_uri(&new_path);
    let mut other_changes: Vec<(String, Vec<Value>)> = Vec::new();
    if update_references {
        super::misc::update_type_references(
            server,
            source_uri,
            &old_fqn,
            &new_fqn,
            &old_package,
            &new_package,
            &top_type,
            &top_type,
            &mut other_changes,
        );
    }
    let mut document_changes = vec![json!({
        "textDocument": {"uri": source_uri, "version": Value::Null},
        "edits": super::edits_values(&doc, &moved_edits),
    })];
    document_changes.push(json!({
        "kind": "rename",
        "oldUri": source_uri,
        "newUri": new_uri,
    }));
    for (uri, edits) in other_changes {
        if edits.is_empty() || uri == source_uri || uri == new_uri {
            continue;
        }
        document_changes.push(json!({
            "textDocument": {"uri": uri, "version": Value::Null},
            "edits": edits,
        }));
    }
    Ok(json!({"edit": {"documentChanges": document_changes}}))
}

fn move_type(
    server: &mut Server,
    source_uri: &str,
    params: &Value,
    destination: &Value,
    update_references: bool,
) -> Result<Value, String> {
    let Some(doc) = snapshot(server, source_uri) else {
        return Err("The source file is not available".to_owned());
    };
    let Some(model) = doc.model.as_ref() else {
        return Err("The source cannot be parsed".to_owned());
    };
    let context = params.get("params").cloned().unwrap_or(Value::Null);
    let offset = doc.offset(&context).unwrap_or(0);
    let Some(ty) = doc.enclosing_type(offset) else {
        return Err("No type at the caret".to_owned());
    };
    // A nested type can be moved to its own file or to another type.
    let nested = ty.span_start > 0
        && model.types.iter().any(|outer| {
            outer.name != ty.name
                && outer.span_start <= ty.span_start
                && ty.span_end <= outer.span_end
        });
    let target_type = destination
        .get("type")
        .and_then(Value::as_str)
        .or_else(|| destination.get("name").and_then(Value::as_str))
        .or_else(|| destination.as_str());
    if let Some(target_name) = target_type
        && destination.get("package").is_none()
        && destination.get("uri").is_none()
    {
        // Move the type into another type of the project.
        if !nested {
            return Err("Only a nested type can be moved into another type".to_owned());
        }
        let Some((target_uri, target_doc, target_ty)) = find_type_file(server, target_name) else {
            return Err(format!(
                "The destination type '{target_name}' was not found"
            ));
        };
        let type_start = extended_decl_start(&doc.text, ty.span_start);
        let type_end = ty.span_end.min(doc.text.len());
        let raw_type = doc.text[type_start..type_end].to_owned();
        let target_indent = indentation_of_type(&target_doc.text, &target_ty);
        let member_indent = format!("{target_indent}    ");
        let indented = reindent(&raw_type, &member_indent, &doc.line_ending);
        let close = target_doc.text[..target_ty.span_end.min(target_doc.text.len())]
            .rfind('}')
            .ok_or("No closing brace in the destination type")?;
        let close_line_start = target_doc.text[..close].rfind('\n').map_or(0, |i| i + 1);
        let insert = if target_doc.text[close_line_start..close].trim().is_empty() {
            (close_line_start, format!("{indented}\n"))
        } else {
            (close, format!("\n{indented}\n{target_indent}"))
        };
        let mut target_edits = vec![target_doc.edit(insert.0, insert.0, insert.1)];
        let mut source_edits = vec![doc.edit(type_start, type_end, "")];
        let _ = update_references;
        if target_uri != source_uri {
            return Ok(json!({"edit": super::workspace_edit_from_changes(&[
                (source_uri.to_owned(), source_edits),
                (target_uri, target_edits),
            ])}));
        }
        target_edits.clear();
        source_edits.clear();
        return Err("Moving a type into the same file is not supported".to_owned());
    }
    // Otherwise move the type to a package as a top-level file.
    let target_folder = destination
        .get("uri")
        .and_then(Value::as_str)
        .and_then(uri_to_path)
        .or_else(|| {
            destination
                .get("path")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        });
    let target_package = destination
        .get("package")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let Some(folder) = target_folder else {
        return Err("The destination has no folder".to_owned());
    };
    if !nested {
        return move_resource(server, source_uri, destination, update_references);
    }
    let outer = model
        .types
        .iter()
        .filter(|outer| {
            outer.name != ty.name
                && outer.span_start <= ty.span_start
                && ty.span_end <= outer.span_end
        })
        .min_by_key(|outer| outer.span_end.saturating_sub(outer.span_start))
        .ok_or("No enclosing type")?;
    let type_start = extended_decl_start(&doc.text, ty.span_start);
    let type_end = ty.span_end.min(doc.text.len());
    let mut body = doc.text[type_start..type_end].trim().to_owned();
    // Make the extracted top-level type public.
    body = body
        .replacen("private ", "public ", 1)
        .replacen("protected ", "public ", 1);
    if !body.starts_with("public ") && !body.starts_with("public\t") {
        body = format!("public {body}");
    }
    let new_path = folder.join(format!("{}.java", ty.name));
    let new_uri = path_to_uri(&new_path);
    let mut content = String::new();
    if !target_package.is_empty() {
        content.push_str(&format!("package {target_package};\n\n"));
    }
    content.push_str(&body);
    if !content.ends_with('\n') {
        content.push('\n');
    }
    let mut line_start = type_start;
    if line_start > 0 {
        line_start = doc.text[..line_start].rfind('\n').map_or(0, |i| i + 1);
    }
    let mut remove_end = type_end;
    if doc.text[remove_end..].starts_with("\r\n") {
        remove_end += 2;
    } else if doc.text[remove_end..].starts_with('\n') {
        remove_end += 1;
    }
    let mut document_changes = vec![
        json!({
            "kind": "create",
            "uri": new_uri,
            "options": {"overwrite": true, "ignoreIfExists": false}
        }),
        json!({
            "textDocument": {"uri": new_uri, "version": Value::Null},
            "edits": [{
                "range": {
                    "start": {"line": 0, "character": 0},
                    "end": {"line": 0, "character": 0}
                },
                "newText": content
            }]
        }),
        json!({
            "textDocument": {"uri": source_uri, "version": Value::Null},
            "edits": [doc.edit(line_start, remove_end, "")]
        }),
    ];
    if update_references {
        // Replace `Outer.Inner` qualified references with `Inner` and add imports.
        let old_fqn = if model.package.is_empty() {
            format!("{}.{}", outer.name, ty.name)
        } else {
            format!("{}.{}.{}", model.package, outer.name, ty.name)
        };
        let new_fqn = if target_package.is_empty() {
            ty.name.clone()
        } else {
            format!("{target_package}.{}", ty.name)
        };
        let mut changes = Vec::new();
        super::misc::update_type_references(
            server,
            source_uri,
            &old_fqn,
            &new_fqn,
            &model.package,
            &target_package,
            &ty.name,
            &ty.name,
            &mut changes,
        );
        for (uri, edits) in changes {
            if uri == source_uri || uri == new_uri {
                continue;
            }
            document_changes.push(json!({
                "textDocument": {"uri": uri, "version": Value::Null},
                "edits": edits,
            }));
        }
    }
    Ok(json!({"edit": {"documentChanges": document_changes}}))
}

fn find_type_file(server: &mut Server, target_name: &str) -> Option<(String, Snapshot, TypeInfo)> {
    let uri = {
        let files = server.workspace_files();
        files
            .iter()
            .find(|file| {
                file.symbols.iter().any(|symbol| {
                    symbol.kind.is_type()
                        && (symbol.name == target_name
                            || format!("{}.{}", file.package, symbol.name) == target_name)
                })
            })
            .map(|file| file.uri.clone())?
    };
    let doc = snapshot(server, &uri)?;
    let ty = doc
        .model
        .as_ref()?
        .types
        .iter()
        .find(|ty| ty.kind.is_type() && !ty.is_private)
        .cloned()?;
    Some((uri, doc, ty))
}

fn extended_decl_start(text: &str, start: usize) -> usize {
    let mut line_start = text[..start.min(text.len())]
        .rfind('\n')
        .map_or(0, |i| i + 1);
    // Include annotation lines directly above the declaration.
    loop {
        let previous_end = line_start.saturating_sub(1);
        if previous_end == 0 {
            break;
        }
        let previous_start = text[..previous_end].rfind('\n').map_or(0, |i| i + 1);
        let line = text[previous_start..previous_end].trim();
        if line.starts_with('@') || (line.starts_with("//") && false) {
            line_start = previous_start;
        } else {
            break;
        }
    }
    line_start
}

fn indentation_of_type(text: &str, ty: &TypeInfo) -> String {
    let line_start = text[..ty.name_start.min(text.len())]
        .rfind('\n')
        .map_or(0, |i| i + 1);
    text[line_start..ty.name_start.min(text.len())]
        .chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .collect()
}

fn reindent(text: &str, indent: &str, line_ending: &str) -> String {
    let base_line = &text[..text.len() - text.trim_start().len()];
    let base = base_line
        .rsplit('\n')
        .next()
        .unwrap_or("")
        .chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .collect::<String>();
    text.lines()
        .enumerate()
        .map(|(index, line)| {
            if index == 0 {
                format!("{indent}{}", line.trim_start())
            } else if line.starts_with(&base) {
                format!("{indent}{}", &line[base.len()..])
            } else if line.trim().is_empty() {
                String::new()
            } else {
                format!("{indent}{line}")
            }
        })
        .collect::<Vec<_>>()
        .join(line_ending)
}

fn member_span(doc: &Snapshot, offset: usize) -> Option<(String, usize, usize, bool)> {
    let _model = doc.model.as_ref()?;
    let ty = doc.enclosing_type(offset)?;
    let line_start = doc.text[..offset.min(doc.text.len())]
        .rfind('\n')
        .map_or(0, |i| i + 1);
    let line_end = doc.text[offset.min(doc.text.len())..]
        .find('\n')
        .map_or(doc.text.len(), |i| offset + i);
    // Method or field whose name is on the caret line.
    for member in &ty.members {
        if member.kind == SymbolKind::Method || member.kind == SymbolKind::Field {
            let name_here =
                doc.text[member.name_start..member.name_end.min(doc.text.len())] == member.name;
            if !name_here {
                continue;
            }
            let on_line = (member.name_start >= line_start && member.name_start <= line_end)
                || (member.name_start <= line_start
                    && member.name_start + member.detail.len() >= line_start);
            if on_line || (offset >= member.name_start && offset <= member.name_end) {
                let start = extended_decl_start(&doc.text, member_span_start(doc, member));
                let end = if member.kind == SymbolKind::Method {
                    doc.model
                        .as_ref()
                        .and_then(|m| {
                            m.signatures.iter().find(|s| {
                                s.owner == ty.name
                                    && s.name == member.name
                                    && s.name_start == member.name_start
                            })
                        })
                        .and_then(|s| s.body_span.map(|(_, end)| end))
                        .or_else(|| {
                            doc.text[member.name_start..]
                                .find(';')
                                .map(|i| member.name_start + i + 1)
                        })
                        .unwrap_or(member.name_end)
                } else {
                    doc.text[member.name_start..]
                        .find(';')
                        .map(|i| member.name_start + i + 1)
                        .unwrap_or(member.name_end)
                };
                return Some((member.name.clone(), start, end, member.is_static));
            }
        }
    }
    // Local variable declaration as instance-method move target.
    None
}

fn member_span_start(doc: &Snapshot, member: &MemberType) -> usize {
    let line_start = doc.text[..member.name_start.min(doc.text.len())]
        .rfind('\n')
        .map_or(0, |i| i + 1);
    // Find the first non-whitespace on the declaration lines back to the modifiers.
    let start = line_start;
    if let Some(model) = doc.model.as_ref() {
        for ty in &model.types {
            for other in &ty.members {
                if other.name == member.name
                    && other.kind == member.kind
                    && other.name_start == member.name_start
                {
                    // use line start of the declaration; annotations handled later
                    return start;
                }
            }
        }
    }
    start
}

fn locate_method_params(text: &str, name: &str) -> Option<(usize, usize)> {
    let name_pos = text.find(name)?;
    let open_rel = text[name_pos + name.len()..].find('(')?;
    let open = name_pos + name.len() + open_rel;
    let mut depth = 0usize;
    for (offset, ch) in text[open..].char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some((open, open + offset));
                }
            }
            _ => {}
        }
    }
    None
}

/// Returns the index and trimmed byte range of the parameter named `name` in the
/// parameter list between `open` (the `(`) and `close` (the `)`).
fn locate_parameter(
    text: &str,
    open: usize,
    close: usize,
    name: &str,
) -> Option<(usize, usize, usize)> {
    let inner = &text[open + 1..close];
    let mut ranges = Vec::new();
    let mut depth = 0usize;
    let mut angle = 0usize;
    let mut start = 0usize;
    for (offset, ch) in inner.char_indices() {
        match ch {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            '<' => angle += 1,
            '>' if angle > 0 => angle -= 1,
            ',' if depth == 0 && angle == 0 => {
                ranges.push((start, offset));
                start = offset + 1;
            }
            _ => {}
        }
    }
    ranges.push((start, inner.len()));
    for (index, (start, end)) in ranges.into_iter().enumerate() {
        let trimmed = inner[start..end].trim();
        if trimmed.is_empty() {
            continue;
        }
        let ident = trimmed
            .rsplit(|ch: char| !(ch.is_alphanumeric() || ch == '_' || ch == '$'))
            .next()
            .unwrap_or("");
        if ident == name {
            let leading = inner[start..end].len() - inner[start..end].trim_start().len();
            let trailing = inner[start..end].len() - inner[start..end].trim_end().len();
            let abs_start = open + 1 + start + leading;
            let abs_end = open + 1 + end - trailing;
            return Some((index, abs_start, abs_end));
        }
    }
    None
}

fn move_member(
    server: &mut Server,
    source_uri: &str,
    params: &Value,
    destination: &Value,
    instance: bool,
) -> Result<Value, String> {
    let Some(doc) = snapshot(server, source_uri) else {
        return Err("The source file is not available".to_owned());
    };
    let Some(model) = doc.model.as_ref() else {
        return Err("The source cannot be parsed".to_owned());
    };
    let context = params.get("params").cloned().unwrap_or(Value::Null);
    let offset = doc.offset(&context).ok_or("No position in the context")?;
    let Some(ty) = doc.enclosing_type(offset) else {
        return Err("No type at the caret".to_owned());
    };
    let Some((member_name, span_start, span_end, is_static)) = member_span(&doc, offset) else {
        return Err("No member at the caret".to_owned());
    };
    if instance && is_static {
        return Err("Only an instance method can be moved to an instance".to_owned());
    }
    let destination_kind = if instance {
        if destination
            .get("isParameter")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            "parameter"
        } else if destination
            .get("isField")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            "field"
        } else {
            "type"
        }
    } else {
        "type"
    };
    let receiver_name = destination
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let target_text = if instance && destination_kind != "type" {
        destination
            .get("type")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| destination_text(destination))
    } else {
        destination_text(destination)
    };
    if target_text.is_empty() {
        return Err("No destination type".to_owned());
    }
    let target_simple = target_text.rsplit('.').next().unwrap_or(&target_text);
    let Some((target_uri, target_doc, target_ty)) = find_type_file(server, target_simple) else {
        return Err(format!(
            "The destination type '{target_text}' was not found"
        ));
    };
    if target_uri == source_uri {
        return Err("The member already belongs to that type".to_owned());
    }
    let member_slice_end = span_end.min(doc.text.len());
    let mut raw_member = doc.text[span_start..member_slice_end].to_owned();
    let mut receiver_param_index: Option<usize> = None;
    let mut receiver_param_range: Option<(usize, usize)> = None;
    if instance {
        if destination_kind == "field" && !receiver_name.is_empty() {
            return Err(
                "Moving an instance method to a field is not supported safely by this server"
                    .to_owned(),
            );
        }
        let param_bounds = locate_method_params(&raw_member, &member_name);
        if destination_kind == "parameter" {
            let Some((open, close)) = param_bounds else {
                return Err(format!("Cannot find the parameters of '{member_name}'"));
            };
            let Some((index, start, end)) =
                locate_parameter(&raw_member, open, close, &receiver_name)
            else {
                return Err(format!(
                    "The parameter '{receiver_name}' was not found in '{member_name}'"
                ));
            };
            receiver_param_index = Some(index);
            receiver_param_range = Some((start, end));
        }
        if destination_kind == "parameter" && !receiver_name.is_empty() {
            let body_start = param_bounds.map(|(_, close)| close + 1).unwrap_or(0);
            let mut replacements: Vec<(usize, usize)> = Vec::new();
            let mut previous_is_dot = false;
            for token in &doc.index.tokens {
                if token.end <= span_start || token.start >= member_slice_end {
                    continue;
                }
                if token.kind == TokKind::Ident
                    && token.start >= span_start + body_start
                    && java::token_text(&doc.text, token) == receiver_name
                    && !previous_is_dot
                {
                    replacements.push((token.start - span_start, token.end - span_start));
                }
                previous_is_dot = token.kind == TokKind::Dot;
            }
            replacements.sort_unstable();
            for (start, end) in replacements.into_iter().rev() {
                raw_member.replace_range(start..end, "this");
            }
            if let Some((start, end)) = receiver_param_range {
                let mut remove_start = start;
                let mut remove_end = end;
                let after = raw_member[remove_end..].to_owned();
                let ws = after.len() - after.trim_start().len();
                if after[ws..].starts_with(',') {
                    remove_end += ws + 1;
                    let rest = raw_member[remove_end..].to_owned();
                    remove_end += rest.len() - rest.trim_start().len();
                } else {
                    let before_len = raw_member[..remove_start].trim_end().len();
                    if raw_member[..before_len].ends_with(',') {
                        remove_start = before_len - 1;
                    }
                }
                raw_member.replace_range(remove_start..remove_end, "");
            }
        }
    }
    let member_text = raw_member.trim().to_owned();
    let target_indent = indentation_of_type(&target_doc.text, &target_ty);
    let member_indent = format!("{target_indent}    ");
    let mut member_text = reindent(&member_text, &member_indent, &target_doc.line_ending);
    // Make the moved member public so references from the old package keep compiling.
    if !member_text.contains("public ") && !member_text.starts_with("public") {
        if let Some(pos) =
            member_text.find(|ch: char| ch != ' ' && ch != '\t' && ch != '\n' && ch != '\r')
        {
            let rest = &member_text[pos..];
            for modifier in ["private ", "protected "] {
                if rest.strip_prefix(modifier).is_some() {
                    let mut replaced = member_text.clone();
                    replaced.replace_range(pos..pos + modifier.len(), "public ");
                    member_text = replaced;
                    break;
                }
            }
            if !member_text.contains("public ") {
                member_text.insert_str(pos, "public ");
            }
        }
    }
    // Move the declaration.
    let mut remove_start = span_start;
    remove_start = doc.text[..remove_start].rfind('\n').map_or(0, |i| i + 1);
    let mut remove_end = span_end.min(doc.text.len());
    if doc.text[remove_end..].starts_with("\r\n") {
        remove_end += 2;
    } else if doc.text[remove_end..].starts_with('\n') {
        remove_end += 1;
    }
    let close = target_doc.text[..target_ty.span_end.min(target_doc.text.len())]
        .rfind('}')
        .ok_or("No closing brace in the destination type")?;
    let close_line_start = target_doc.text[..close].rfind('\n').map_or(0, |i| i + 1);
    let insert = if target_doc.text[close_line_start..close].trim().is_empty() {
        (close_line_start, format!("{member_text}\n"))
    } else {
        (close, format!("\n{member_text}\n{target_indent}"))
    };
    let mut changes: Vec<(String, Vec<Value>)> = Vec::new();
    changes.push((
        source_uri.to_owned(),
        vec![doc.edit(remove_start, remove_end, "")],
    ));
    changes.push((
        target_uri.clone(),
        vec![target_doc.edit(insert.0, insert.0, insert.1)],
    ));
    // Update references: `Owner.member` becomes `Target.member`, and unqualified
    // references inside the old owner become `Target.member`.
    let old_package = model.package.clone();
    let target_package = target_doc
        .model
        .as_ref()
        .map(|m| m.package.clone())
        .unwrap_or_default();
    let old_fqn = if old_package.is_empty() {
        ty.name.clone()
    } else {
        format!("{}.{}", old_package, ty.name)
    };
    let new_fqn = if target_package.is_empty() {
        target_ty.name.clone()
    } else {
        format!("{}.{}", target_package, target_ty.name)
    };
    let files: Vec<String> = {
        let mut uris: Vec<String> = vec![source_uri.to_owned(), target_uri.clone()];
        for file in server.files.as_deref().unwrap_or(&[]) {
            if !uris.contains(&file.uri) {
                uris.push(file.uri.clone());
            }
        }
        for uri in server.open.keys() {
            if !uris.contains(uri) {
                uris.push(uri.clone());
            }
        }
        uris
    };
    for uri in files {
        let Some(file_doc) = snapshot(server, &uri) else {
            continue;
        };
        let Some(file_model) = file_doc.model.as_ref() else {
            continue;
        };
        let mut edits: Vec<(usize, usize, String)> = Vec::new();
        let in_target = uri == target_uri;
        let in_source = uri == source_uri;
        if instance {
            let Some(parameter_index) = receiver_param_index else {
                continue;
            };
            for call in &file_model.calls {
                if call.is_constructor
                    || call.name != member_name
                    || call.args.len() <= parameter_index
                {
                    continue;
                }
                if in_source && call.name_start >= remove_start && call.name_start < remove_end {
                    continue;
                }
                let targets_owner = call.target_type.as_deref().is_none_or(|target| {
                    target
                        .rsplit('.')
                        .next()
                        .is_some_and(|name| name == ty.name)
                });
                if !targets_owner {
                    continue;
                }
                let tokens = &file_doc.index.tokens;
                let Some(index) = tokens
                    .iter()
                    .position(|token| token.start == call.name_start)
                else {
                    continue;
                };
                if index < 2 || tokens[index - 1].kind != TokKind::Dot {
                    continue;
                }
                let mut start_index = index - 2;
                let mut matched = false;
                loop {
                    match tokens[start_index].kind {
                        TokKind::Ident => {
                            matched = true;
                            if start_index >= 2 && tokens[start_index - 1].kind == TokKind::Dot {
                                start_index -= 2;
                                continue;
                            }
                        }
                        TokKind::RParen | TokKind::RBracket => {
                            let wanted = if tokens[start_index].kind == TokKind::RParen {
                                TokKind::LParen
                            } else {
                                TokKind::LBracket
                            };
                            let mut depth = 0usize;
                            let mut found = None;
                            for back in (0..=start_index).rev() {
                                let kind = tokens[back].kind;
                                if kind == tokens[start_index].kind {
                                    depth += 1;
                                } else if kind == wanted {
                                    depth -= 1;
                                    if depth == 0 {
                                        found = Some(back);
                                        break;
                                    }
                                }
                            }
                            let Some(open) = found else { break };
                            start_index = open;
                            matched = true;
                            if start_index >= 2 && tokens[start_index - 1].kind == TokKind::Dot {
                                start_index -= 2;
                                continue;
                            }
                        }
                        _ => {}
                    }
                    break;
                }
                if !matched {
                    continue;
                }
                let receiver_start = tokens[start_index].start;
                let (arg_start, arg_end) = call.args[parameter_index];
                let receiver_text_for_call = file_doc
                    .text
                    .get(arg_start..arg_end.min(file_doc.text.len()))
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                if receiver_text_for_call.is_empty() {
                    continue;
                }
                let mut args = Vec::new();
                for (arg_index, &(start, end)) in call.args.iter().enumerate() {
                    if arg_index == parameter_index {
                        continue;
                    }
                    let end = end.min(file_doc.text.len());
                    if start <= end && end <= file_doc.text.len() {
                        args.push(file_doc.text[start..end].trim().to_owned());
                    }
                }
                let replacement = format!(
                    "{receiver_text_for_call}.{member_name}({})",
                    args.join(", ")
                );
                edits.push((receiver_start, call.paren_end, replacement));
            }
        }
        for (index, token) in file_doc.index.tokens.iter().enumerate() {
            if instance {
                break;
            }
            if token.kind != TokKind::Ident
                || java::token_text(&file_doc.text, token) != member_name
            {
                continue;
            }
            if in_source && token.start >= remove_start && token.end <= remove_end {
                continue;
            }
            if in_target && (token.start >= insert.0.saturating_sub(1) || insert.0 == 0) {
                // Edits are computed against the original target text; the inserted
                // member was not there before, so the range check is safe.
            }
            let prev = index
                .checked_sub(1)
                .and_then(|i| file_doc.index.tokens.get(i));
            let next = file_doc.index.tokens.get(index + 1);
            let is_member = next.is_some_and(|t| {
                matches!(
                    t.kind,
                    TokKind::LParen
                        | TokKind::Semicolon
                        | TokKind::Equals
                        | TokKind::Comma
                        | TokKind::RParen
                )
            }) || (index >= 2
                && file_doc.index.tokens[index - 1].kind == TokKind::Colon
                && file_doc.index.tokens[index - 2].kind == TokKind::Colon);
            if !is_member {
                continue;
            }
            if file_model
                .resolve_local(&member_name, token.start)
                .is_some()
            {
                continue;
            }
            if prev.is_some_and(|t| t.kind == TokKind::Dot) {
                let receiver_index = index.checked_sub(2);
                let Some(receiver) = receiver_index.and_then(|i| file_doc.index.tokens.get(i))
                else {
                    continue;
                };
                if receiver.kind != TokKind::Ident {
                    continue;
                }
                let receiver_text = java::token_text(&file_doc.text, receiver);
                let receiver_is_owner =
                    receiver_text == ty.name || receiver_text == "this" && in_source;
                if receiver_is_owner {
                    let replace_start = receiver.start;
                    let replace_end = token.end;
                    edits.push((
                        replace_start,
                        replace_end,
                        format!("{}.{member_name}", target_ty.name),
                    ));
                }
            } else if in_source {
                // Unqualified reference inside the old owner becomes qualified.
                edits.push((
                    token.start,
                    token.end,
                    format!("{}.{member_name}", target_ty.name),
                ));
            }
        }
        // Update static imports of the old owner member.
        if !in_target && !in_source {
            for import in &file_model.import_decls {
                if import.is_static
                    && import.path.ends_with(&format!(".{member_name}"))
                    && (import.path == format!("{old_fqn}.{member_name}")
                        || import.path.starts_with(&format!("{old_fqn}.")))
                {
                    let replacement = format!("import static {new_fqn}.{member_name};");
                    // Keep the `import static ` prefix.
                    let original = file_doc.text[import.span_start..import.span_end].trim();
                    let prefix_end = original
                        .strip_prefix("import")
                        .and_then(|rest| {
                            let trimmed = rest.trim_start();
                            let static_len = if trimmed.starts_with("static") {
                                "static".len()
                            } else {
                                0
                            };
                            let after = trimmed[static_len..].trim_start();
                            after.find(import.path.as_str()).map(|offset| offset)
                        })
                        .map(|offset| import.span_start + offset);
                    if let Some(path_start) = prefix_end {
                        edits.push((
                            path_start,
                            path_start + import.path.len(),
                            format!("{new_fqn}.{member_name}"),
                        ));
                    }
                    let _ = replacement;
                }
            }
        }
        // If the file uses TargetType.name and TargetType is not imported, add an import.
        if !in_target
            && edits
                .iter()
                .any(|(_, _, text)| text.contains(&format!("{}.{member_name}", target_ty.name)))
        {
            let has_import = file_model
                .import_decls
                .iter()
                .any(|import| !import.is_static && import.path == new_fqn)
                || file_model.package == target_package;
            let declares_target = file_model.types.iter().any(|t| t.name == target_ty.name);
            if !has_import && !declares_target && !target_ty.name.is_empty() {
                let insert_at = file_model
                    .import_decls
                    .iter()
                    .map(|import| import.span_end)
                    .max()
                    .and_then(|end| file_doc.text[end..].find('\n').map(|i| end + i + 1))
                    .or_else(|| {
                        file_model.package_span.and_then(|(_, end)| {
                            file_doc.text[end..].find('\n').map(|i| end + i + 1)
                        })
                    })
                    .unwrap_or(0);
                edits.push((
                    insert_at,
                    insert_at,
                    format!("import {new_fqn};{}", file_doc.line_ending),
                ));
            }
        }
        if !edits.is_empty() {
            if let Some(existing) = changes.iter_mut().find(|(u, _)| *u == uri) {
                existing.1.extend(super::edits_values(&file_doc, &edits));
            } else {
                changes.push((uri, super::edits_values(&file_doc, &edits)));
            }
        }
    }
    Ok(json!({"edit": super::workspace_edit_from_changes(&changes)}))
}
