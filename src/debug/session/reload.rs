//! Part of the DAP session: reload.

use super::*;

impl Session {
    pub(super) fn handle_redefine_classes(
        &mut self,
        request_seq: i64,
        command: &str,
        arguments: &Value,
    ) {
        let since = self.last_redefined;
        let now = SystemTime::now();
        let outputs = self.project.current_outputs();
        let explicit: Vec<PathBuf> = arguments
            .get("classFiles")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(Value::as_str)
                    .map(PathBuf::from)
                    .collect()
            })
            .unwrap_or_default();
        let mut changed: Vec<(PathBuf, String, SystemTime)> = Vec::new();
        if !explicit.is_empty() {
            for path in explicit {
                let class_name = path
                    .file_stem()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                changed.push((path, class_name, now));
            }
        } else {
            for output in &outputs {
                for (path, class_name) in crate::debug::sources::class_files(output) {
                    let Ok(metadata) = std::fs::metadata(&path) else {
                        continue;
                    };
                    let Ok(modified) = metadata.modified() else {
                        continue;
                    };
                    if modified >= since {
                        changed.push((path, class_name.replace('/', "."), modified));
                    }
                }
            }
        }
        self.last_redefined = now;
        if changed.is_empty() {
            self.respond_ok(
                request_seq,
                command,
                json!({"changedClasses": [], "errorMessage": null}),
            );
            return;
        }
        if !self.can_redefine {
            self.respond_ok(
                request_seq,
                command,
                json!({
                    "changedClasses": [],
                    "errorMessage": "the debuggee does not support class redefinition",
                }),
            );
            return;
        }
        let mut loaded: Vec<(String, u64, Vec<u8>)> = Vec::new();
        for (path, class_name, _) in &changed {
            let internal = class_name.replace('.', "/");
            let signature = format!("L{internal};");
            let class_id = match self
                .class_ids
                .get(&signature)
                .and_then(|ids| ids.first())
                .copied()
            {
                Some(id) => Some(id),
                None => self
                    .classes_by_signature(&signature)
                    .ok()
                    .and_then(|ids| ids.first().copied()),
            };
            let Some(class_id) = class_id else {
                continue;
            };
            let Ok(bytes) = crate::debug::protocol::read_bounded_file(path, 16 * 1024 * 1024)
            else {
                continue;
            };
            loaded.push((class_name.clone(), class_id, bytes));
        }
        if loaded.is_empty() {
            self.respond_ok(
                request_seq,
                command,
                json!({
                    "changedClasses": [],
                    "errorMessage": "no changed class is loaded in the debuggee",
                }),
            );
            return;
        }
        let mut builder = self.builder();
        builder.u32(loaded.len() as u32);
        for (_, class_id, bytes) in &loaded {
            builder
                .ref_type_id(*class_id)
                .u32(bytes.len() as u32)
                .bytes(bytes);
        }
        match self.call(1, 18, builder.into_vec()) {
            Ok(_) => {
                let names: Vec<String> = loaded.iter().map(|(name, _, _)| name.clone()).collect();
                self.respond_ok(
                    request_seq,
                    command,
                    json!({"changedClasses": names, "errorMessage": null}),
                );
            }
            Err(JDWPFailure::Error(code)) => {
                let message = match code {
                    63 | 67 => "Add/Delete method not implemented".to_owned(),
                    64 => "Schema change not implemented: method not implemented".to_owned(),
                    66 => "Hierarchy change not implemented: method not implemented".to_owned(),
                    70 => {
                        "Class modifiers change not implemented: method not implemented".to_owned()
                    }
                    71 => "Method modifiers change not implemented".to_owned(),
                    72 => {
                        "Class attribute change not implemented: method not implemented".to_owned()
                    }
                    99 => "Class redefinition not implemented: method not implemented".to_owned(),
                    other => jdwp_error_text(other),
                };
                self.respond_ok(
                    request_seq,
                    command,
                    json!({"changedClasses": [], "errorMessage": message}),
                );
            }
            Err(JDWPFailure::Io(message)) => {
                self.respond_ok(
                    request_seq,
                    command,
                    json!({"changedClasses": [], "errorMessage": message}),
                );
            }
            Err(JDWPFailure::Closed) => {
                self.respond_ok(
                    request_seq,
                    command,
                    json!({"changedClasses": [], "errorMessage": "the debuggee is gone"}),
                );
            }
        }
    }
}
