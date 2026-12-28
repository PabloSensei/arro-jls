//! Part of the DAP session: breakpoints.

use super::*;

impl Session {
    // ------------------------------------------------------------------
    // Breakpoints
    // ------------------------------------------------------------------

    pub(super) fn handle_set_breakpoints(
        &mut self,
        request_seq: i64,
        command: &str,
        arguments: &Value,
    ) {
        let file = arguments
            .pointer("/source/path")
            .and_then(Value::as_str)
            .map(crate::debug::uri_or_path_to_path)
            .unwrap_or_default();
        // Remove the previous breakpoints of the file.
        let old: Vec<Breakpoint> = self
            .breakpoints
            .iter()
            .filter(|bp| same_path(&bp.file, &file))
            .cloned()
            .collect();
        for bp in &old {
            for request in &bp.requests {
                if let Some(owner) = self.request_owner.remove(request) {
                    let kind = match owner {
                        RequestOwner::Breakpoint(_) => 2,
                        _ => 0,
                    };
                    if kind != 0 {
                        self.clear_event_request(kind, *request);
                    }
                }
            }
        }
        self.breakpoints.retain(|bp| !same_path(&bp.file, &file));

        let requested: Vec<Value> =
            if let Some(list) = arguments.get("breakpoints").and_then(Value::as_array) {
                list.clone()
            } else {
                arguments
                    .get("lines")
                    .and_then(Value::as_array)
                    .map(|lines| lines.iter().map(|line| json!({"line": line})).collect())
                    .unwrap_or_default()
            };

        let mut answers = Vec::new();
        let mut created = Vec::new();
        for entry in requested {
            let line = entry
                .get("line")
                .and_then(Value::as_u64)
                .and_then(|line| u32::try_from(line).ok())
                .unwrap_or(0);
            if line == 0 {
                continue;
            }
            let id = self.next_bp_id;
            self.next_bp_id += 1;
            let condition = entry
                .get("condition")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .map(str::to_owned);
            let hit_condition = entry
                .get("hitCondition")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .map(str::to_owned);
            let log_message = entry
                .get("logMessage")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_owned);
            let mut bp = Breakpoint {
                id,
                file: file.clone(),
                requested_line: line,
                line,
                condition,
                hit_condition,
                log_message,
                verified: false,
                hit_count: 0,
                requests: Vec::new(),
            };
            self.resolve_breakpoint(&mut bp);
            answers.push(json!({
                "id": bp.id,
                "verified": bp.verified,
                "line": bp.line,
            }));
            created.push(bp);
        }
        self.breakpoints.extend(created);
        self.rebuild_prepare_requests();
        self.respond_ok(request_seq, command, json!({"breakpoints": answers}));
    }

    pub(super) fn clear_prepare_requests(&mut self) {
        let requests: Vec<i32> = self.prepare_requests.drain(..).collect();
        for request in requests {
            self.request_owner.remove(&request);
            self.clear_event_request(8, request);
        }
    }

    pub(super) fn rebuild_prepare_requests(&mut self) {
        self.clear_prepare_requests();
        let mut files: Vec<PathBuf> = self
            .breakpoints
            .iter()
            .filter(|bp| !bp.verified)
            .map(|bp| bp.file.clone())
            .collect();
        files.sort();
        files.dedup();
        for file in files {
            for pattern in prepare_patterns_for_file(&file) {
                let mut builder = self.builder();
                builder.u8(5).string(&pattern);
                let modifier = builder.into_vec();
                if let Ok(request_id) = self.set_event_request(8, 2, modifier) {
                    self.request_owner
                        .insert(request_id, RequestOwner::ClassPrepare);
                    self.prepare_requests.push(request_id);
                    let _ = &mut self.class_prepare_request;
                }
            }
        }
    }

    pub(super) fn resolve_breakpoint(&mut self, bp: &mut Breakpoint) {
        let candidates = self.classes_for_file(&bp.file);
        let mut resolved_line = 0u32;
        let mut requests = Vec::new();
        for class_id in candidates {
            let methods = self.methods_of(class_id).unwrap_or_default();
            for method in methods {
                let lines = self.line_table(class_id, method.id).unwrap_or_default();
                if lines.is_empty() {
                    continue;
                }
                let Some((index, line)) =
                    adjusted_breakpoint_line(&lines, bp.requested_line as i32)
                else {
                    continue;
                };
                if resolved_line == 0 || (line as u32) < resolved_line {
                    resolved_line = line as u32;
                }
                let mut builder = self.builder();
                builder
                    .u8(7)
                    .u8(1)
                    .ref_type_id(class_id)
                    .method_id(method.id)
                    .u64(index);
                let location_modifier = builder.into_vec();
                if let Ok(request_id) = self.set_event_request(2, 2, location_modifier) {
                    self.request_owner
                        .insert(request_id, RequestOwner::Breakpoint(bp.id));
                    requests.push(request_id);
                }
            }
        }
        if !requests.is_empty() {
            bp.verified = true;
            bp.line = resolved_line.max(bp.requested_line);
            bp.requests = requests;
        } else {
            bp.verified = false;
            bp.line = bp.requested_line;
            bp.requests.clear();
        }
    }

    pub(super) fn classes_for_file(&mut self, file: &std::path::Path) -> Vec<u64> {
        let mut found: Vec<u64> = Vec::new();
        let ids: Vec<u64> = self.classes.keys().copied().collect();
        for id in ids {
            let Some((package, source_file, signature, type_tag)) = self.class_source_info(id)
            else {
                continue;
            };
            if type_tag == 3 || signature.starts_with('[') || source_file.is_empty() {
                continue;
            }
            if !self.project.matches_source(file, &package, &source_file) {
                continue;
            }
            // Only classes that can contain code (skip interfaces without methods naturally;
            // keep all to also cover default methods and anonymous classes).
            found.push(id);
        }
        found.sort_unstable();
        found
    }

    pub(super) fn handle_set_function_breakpoints(
        &mut self,
        request_seq: i64,
        command: &str,
        arguments: &Value,
    ) {
        let old_functions: Vec<FunctionBreakpoint> = self.function_breakpoints.drain(..).collect();
        for bp in old_functions {
            for request in bp.requests {
                self.request_owner.remove(&request);
                self.clear_event_request(40, request);
            }
        }
        let requested = arguments
            .get("breakpoints")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut answers = Vec::new();
        for entry in requested {
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned();
            if name.is_empty() {
                continue;
            }
            let id = self.next_bp_id;
            self.next_bp_id += 1;
            let condition = entry
                .get("condition")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .map(str::to_owned);
            let hit_condition = entry
                .get("hitCondition")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .map(str::to_owned);
            let (class_name, method_name) = parse_member_name(&name);
            let mut verified = false;
            let mut requests = Vec::new();
            let mut message = None;
            if class_name.is_empty() || method_name.is_empty() {
                message = Some("expected a name like com.example.Foo#bar".to_owned());
            } else {
                // Set a method entry request filtered by the class: exact class when it
                // is already loaded, class pattern before it loads.
                let signature = format!("L{};", class_name.replace('.', "/"));
                let class_id = self.resolve_loaded_class(&class_name, &signature);
                let mut builder = self.builder();
                if let Some(class_id) = class_id {
                    builder.u8(4).ref_type_id(class_id);
                } else {
                    builder.u8(5).string(&class_name);
                }
                let modifier = builder.into_vec();
                match self.set_event_request(40, 2, modifier) {
                    Ok(request_id) => {
                        self.request_owner
                            .insert(request_id, RequestOwner::FunctionBreakpoint(id));
                        requests.push(request_id);
                        verified = true;
                    }
                    Err(error) => message = Some(error),
                }
            }
            answers.push(json!({
                "id": id,
                "verified": verified,
                "message": message,
            }));
            self.function_breakpoints.push(FunctionBreakpoint {
                id,
                class_name,
                method_name,
                condition,
                hit_condition,
                verified,
                hit_count: 0,
                requests,
            });
        }
        self.respond_ok(request_seq, command, json!({"breakpoints": answers}));
    }

    pub(super) fn handle_set_data_breakpoints(
        &mut self,
        request_seq: i64,
        command: &str,
        arguments: &Value,
    ) {
        let old_data: Vec<DataBreakpoint> = self.data_breakpoints.drain(..).collect();
        for bp in old_data {
            for request in bp.requests {
                if let Some(owner) = self.request_owner.remove(&request) {
                    let kind = match owner {
                        RequestOwner::DataBreakpoint(_) => {
                            // The access type decides the event kind; try both.
                            20
                        }
                        _ => 0,
                    };
                    if kind != 0 {
                        self.clear_event_request(20, request);
                        self.clear_event_request(21, request);
                    }
                }
            }
        }
        let requested = arguments
            .get("breakpoints")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut answers = Vec::new();
        for entry in requested {
            let data_id = entry
                .get("dataId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned();
            let access = entry
                .get("accessType")
                .and_then(Value::as_str)
                .unwrap_or("write")
                .to_owned();
            let condition = entry
                .get("condition")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .map(str::to_owned);
            let hit_condition = entry
                .get("hitCondition")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .map(str::to_owned);
            let id = self.next_bp_id;
            self.next_bp_id += 1;
            let (class_name, field_name) = parse_member_name(&data_id);
            let mut verified = false;
            let mut requests = Vec::new();
            let mut message = None;
            let mut resolved = None;
            if class_name.is_empty() || field_name.is_empty() {
                message = Some("expected a field id like com.example.Foo#bar".to_owned());
            } else {
                let signature = format!("L{};", class_name.replace('.', "/"));
                if let Some(class_id) = self.resolve_loaded_class(&class_name, &signature) {
                    if let Some((field_id, _)) = self.find_field_in_hierarchy(class_id, &field_name)
                    {
                        resolved = Some((class_id, field_id));
                    } else {
                        message = Some(format!("field '{field_name}' not found"));
                    }
                } else {
                    // Try to load the class so the field exists.
                    let cls = self.resolve_class(&class_name);
                    if let Some(class_id) = cls
                        && let Some((field_id, _)) =
                            self.find_field_in_hierarchy(class_id, &field_name)
                    {
                        resolved = Some((class_id, field_id));
                    } else {
                        message = Some(format!("class '{class_name}' not found"));
                    }
                }
            }
            if let Some((class_id, field_id)) = resolved {
                let mut kinds = Vec::new();
                match access.as_str() {
                    "read" => kinds.push(20u8),
                    "write" => kinds.push(21u8),
                    "readWrite" => {
                        kinds.push(20);
                        kinds.push(21);
                    }
                    _ => kinds.push(21),
                }
                for kind in kinds {
                    let mut builder = self.builder();
                    builder.u8(9).ref_type_id(class_id).field_id(field_id);
                    let modifier = builder.into_vec();
                    if let Ok(request_id) = self.set_event_request(kind, 2, modifier) {
                        self.request_owner
                            .insert(request_id, RequestOwner::DataBreakpoint(id));
                        requests.push(request_id);
                    }
                }
                verified = !requests.is_empty();
            }
            answers.push(json!({
                "id": id,
                "verified": verified,
                "message": message,
            }));
            let _ = &access;
            self.data_breakpoints.push(DataBreakpoint {
                id,
                class_name,
                field_name,
                condition,
                hit_condition,
                hit_count: 0,
                requests,
            });
        }
        self.respond_ok(request_seq, command, json!({"breakpoints": answers}));
    }

    pub(super) fn handle_data_breakpoint_info(
        &mut self,
        request_seq: i64,
        command: &str,
        arguments: &Value,
    ) {
        let reference = arguments
            .get("variablesReference")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let name = arguments
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut data_id: Option<String> = None;
        let mut description = String::new();
        if let Some(handle) = self.handles.get(&reference).cloned() {
            match handle {
                Handle::Object { id, .. } => {
                    if let Some((_, type_id)) = self.object_type(id) {
                        let signature = self.class_signature(type_id).unwrap_or_default();
                        let class_name = class_name_of_signature(&signature);
                        if let Some((field_id, declaring)) =
                            self.find_field_in_hierarchy(type_id, name)
                        {
                            let declaring_sig =
                                self.class_signature(declaring).unwrap_or(signature.clone());
                            let declaring_name = class_name_of_signature(&declaring_sig);
                            data_id = Some(format!("{declaring_name}#{name}"));
                            description = format!("field {name} of {class_name}");
                            let _ = field_id;
                        }
                    }
                }
                Handle::Scope {
                    frame_id,
                    static_scope,
                    ..
                } => {
                    if static_scope && let Some(frame) = self.frames.get(&frame_id).cloned() {
                        let class_name = frame.class_name.clone();
                        if let Some((_, declaring)) =
                            self.find_field_in_hierarchy(frame.class_id, name)
                        {
                            let declaring_sig = self.class_signature(declaring).unwrap_or_default();
                            let declaring_name = class_name_of_signature(&declaring_sig);
                            data_id = Some(format!("{declaring_name}#{name}"));
                            description = format!("static field {name} of {class_name}");
                        }
                    }
                }
                _ => {}
            }
        }
        self.respond_ok(
            request_seq,
            command,
            json!({
                "dataId": data_id,
                "description": description,
                "accessTypes": ["read", "write", "readWrite"],
                "canPersist": true,
            }),
        );
    }

    pub(super) fn handle_set_exception_breakpoints(
        &mut self,
        request_seq: i64,
        command: &str,
        arguments: &Value,
    ) {
        let old_exception: Vec<i32> = self.exception_requests.drain(..).collect();
        for request in old_exception {
            self.request_owner.remove(&request);
            self.clear_event_request(4, request);
        }
        self.exception_filters.clear();
        if let Some(filters) = arguments.get("filters").and_then(Value::as_array) {
            for filter in filters {
                if let Some(filter) = filter.as_str() {
                    self.exception_filters.insert(filter.to_owned());
                }
            }
        }
        if let Some(options) = arguments.get("filterOptions").and_then(Value::as_array) {
            for option in options {
                if let Some(id) = option.get("filterId").and_then(Value::as_str) {
                    self.exception_filters.insert(id.to_owned());
                }
            }
        }
        let caught = self.exception_filters.contains("caught");
        let uncaught = self.exception_filters.contains("uncaught");
        if caught || uncaught {
            let mut builder = self.builder();
            builder.u8(8).ref_type_id(0).bool(caught).bool(uncaught);
            let modifier = builder.into_vec();
            if let Ok(request_id) = self.set_event_request(4, 2, modifier) {
                self.request_owner
                    .insert(request_id, RequestOwner::Exception);
                self.exception_requests.push(request_id);
            }
        }
        self.respond_ok(request_seq, command, json!({"breakpoints": []}));
    }

    pub(super) fn resolve_loaded_class(
        &mut self,
        _class_name: &str,
        signature: &str,
    ) -> Option<u64> {
        self.class_ids
            .get(signature)
            .and_then(|ids| ids.first().copied())
    }

    pub(super) fn resolve_pending_breakpoints_for_class(&mut self, type_id: u64) -> Vec<i64> {
        let signature = self.class_signature(type_id).unwrap_or_default();
        if signature.starts_with('[') || signature.is_empty() {
            return Vec::new();
        }
        let (package, source_file, _, type_tag) = match self.class_source_info(type_id) {
            Some(info) => info,
            None => return Vec::new(),
        };
        if type_tag == 3 || source_file.is_empty() {
            return Vec::new();
        }
        let mut newly = Vec::new();
        let ids: Vec<i64> = self
            .breakpoints
            .iter()
            .filter(|bp| !bp.verified)
            .map(|bp| bp.id)
            .collect();
        for bp_id in ids {
            let Some(index) = self.breakpoints.iter().position(|bp| bp.id == bp_id) else {
                continue;
            };
            let file = self.breakpoints[index].file.clone();
            if !self.project.matches_source(&file, &package, &source_file) {
                continue;
            }
            let mut bp = self.breakpoints[index].clone();
            self.resolve_breakpoint_with_class(&mut bp, type_id);
            if bp.verified {
                bp.verified = true;
                self.breakpoints[index] = bp;
                newly.push(bp_id);
            }
        }
        newly
    }

    pub(super) fn resolve_breakpoint_with_class(&mut self, bp: &mut Breakpoint, class_id: u64) {
        let methods = self.methods_of(class_id).unwrap_or_default();
        let mut tables: Vec<(u64, Vec<(u64, i32)>)> = Vec::new();
        let requested = bp.requested_line as i32;
        let mut any_exact = false;
        for method in methods {
            let lines = self.line_table(class_id, method.id).unwrap_or_default();
            if lines.is_empty() {
                continue;
            }
            if lines.iter().any(|(_, line)| *line == requested) {
                any_exact = true;
            }
            tables.push((method.id, lines));
        }
        let mut resolved_line = 0u32;
        let mut requests = Vec::new();
        for (method_id, lines) in tables {
            let chosen = if any_exact {
                lines
                    .iter()
                    .find(|(_, line)| *line == requested)
                    .map(|(index, line)| (*index, *line))
            } else {
                adjusted_breakpoint_line(&lines, requested)
            };
            let Some((index, line)) = chosen else {
                continue;
            };
            if resolved_line == 0 || (line as u32) < resolved_line {
                resolved_line = line as u32;
            }
            let mut builder = self.builder();
            builder
                .u8(7)
                .u8(1)
                .ref_type_id(class_id)
                .method_id(method_id)
                .u64(index);
            let modifier = builder.into_vec();
            if let Ok(rid) = self.set_event_request(2, 2, modifier) {
                self.request_owner
                    .insert(rid, RequestOwner::Breakpoint(bp.id));
                requests.push(rid);
            }
        }
        if !requests.is_empty() {
            bp.verified = true;
            bp.line = resolved_line.max(bp.requested_line);
            bp.requests.extend(requests);
        }
    }

    pub(super) fn send_breakpoint_event(&mut self, bp_id: i64) {
        let Some(bp) = self.breakpoints.iter().find(|bp| bp.id == bp_id) else {
            return;
        };
        self.event(
            "breakpoint",
            json!({
                "reason": "changed",
                "breakpoint": {
                    "id": bp.id,
                    "verified": bp.verified,
                    "line": bp.line,
                    "source": {"path": bp.file.to_string_lossy().replace('\\', "/")},
                }
            }),
        );
    }

    pub(super) fn resolve_function_breakpoints_for_class(&mut self, _type_id: u64) {
        // ClassPattern modifiers already cover classes that load later. If a request
        // used ClassOnly (the class was loaded), it is already active.
    }

    pub(super) fn handle_breakpoint_event(
        &mut self,
        request_id: i32,
        thread_id: u64,
        location: &Location,
    ) -> StopOutcome {
        let Some(RequestOwner::Breakpoint(bp_id)) = self.request_owner.get(&request_id).copied()
        else {
            return StopOutcome::Resume;
        };
        let Some(index) = self.breakpoints.iter().position(|bp| bp.id == bp_id) else {
            return StopOutcome::Resume;
        };
        self.breakpoints[index].hit_count += 1;
        let bp = self.breakpoints[index].clone();
        if let Some(hit) = &bp.hit_condition
            && !hit_condition_matches(hit, bp.hit_count)
        {
            return StopOutcome::Resume;
        }
        if let Some(condition) = &bp.condition {
            self.current_thread = Some(thread_id);
            let Some(frame) = self.fetch_top_frame(thread_id) else {
                return StopOutcome::Resume;
            };
            match self.eval_condition(thread_id, &frame, condition) {
                Ok(true) => {}
                _ => return StopOutcome::Resume,
            }
        }
        if let Some(log_message) = &bp.log_message {
            let text = self.expand_log_message(thread_id, location, log_message);
            self.output("console", &format!("{text}\n"));
            return StopOutcome::Resume;
        }
        self.current_thread = Some(thread_id);
        self.reset_stop_caches();
        let line = self.location_line(location).unwrap_or(bp.line as i32);
        self.send_stopped(
            "breakpoint",
            thread_id,
            Some(&format!("Breakpoint at line {line}")),
        );
        let _ = self.breakpoints[index].line;
        StopOutcome::Stop
    }

    pub(super) fn handle_method_entry_event(
        &mut self,
        request_id: i32,
        thread_id: u64,
        location: &Location,
    ) -> StopOutcome {
        let Some(RequestOwner::FunctionBreakpoint(bp_id)) =
            self.request_owner.get(&request_id).copied()
        else {
            return StopOutcome::Resume;
        };
        let Some(index) = self
            .function_breakpoints
            .iter()
            .position(|bp| bp.id == bp_id)
        else {
            return StopOutcome::Resume;
        };
        let method = match self.method_info(location.class_id, location.method_id) {
            Some(method) => method,
            None => return StopOutcome::Resume,
        };
        let bp = self.function_breakpoints[index].clone();
        if method.name != bp.method_name {
            return StopOutcome::Resume;
        }
        self.function_breakpoints[index].hit_count += 1;
        if let Some(hit) = &bp.hit_condition
            && !hit_condition_matches(hit, self.function_breakpoints[index].hit_count)
        {
            return StopOutcome::Resume;
        }
        if let Some(condition) = &bp.condition {
            self.current_thread = Some(thread_id);
            let Some(frame) = self.fetch_top_frame(thread_id) else {
                return StopOutcome::Resume;
            };
            match self.eval_condition(thread_id, &frame, condition) {
                Ok(true) => {}
                _ => return StopOutcome::Resume,
            }
        }
        self.current_thread = Some(thread_id);
        self.reset_stop_caches();
        self.send_stopped(
            "function breakpoint",
            thread_id,
            Some(&format!("{}.{}", bp.class_name, bp.method_name)),
        );
        StopOutcome::Stop
    }

    pub(super) fn handle_data_event(
        &mut self,
        request_id: i32,
        thread_id: u64,
        _field_id: u64,
        _object_id: u64,
        _value: Option<JValue>,
    ) -> StopOutcome {
        let Some(RequestOwner::DataBreakpoint(bp_id)) =
            self.request_owner.get(&request_id).copied()
        else {
            return StopOutcome::Resume;
        };
        let Some(index) = self.data_breakpoints.iter().position(|bp| bp.id == bp_id) else {
            return StopOutcome::Resume;
        };
        self.data_breakpoints[index].hit_count += 1;
        let bp = self.data_breakpoints[index].clone();
        if let Some(hit) = &bp.hit_condition
            && !hit_condition_matches(hit, bp.hit_count)
        {
            return StopOutcome::Resume;
        }
        if let Some(condition) = &bp.condition {
            self.current_thread = Some(thread_id);
            let Some(frame) = self.fetch_top_frame(thread_id) else {
                return StopOutcome::Resume;
            };
            match self.eval_condition(thread_id, &frame, condition) {
                Ok(true) => {}
                _ => return StopOutcome::Resume,
            }
        }
        self.current_thread = Some(thread_id);
        self.reset_stop_caches();
        self.send_stopped(
            "data breakpoint",
            thread_id,
            Some(&format!("{}.{} changed", bp.class_name, bp.field_name)),
        );
        StopOutcome::Stop
    }

    pub(super) fn expand_log_message(
        &mut self,
        thread_id: u64,
        location: &Location,
        message: &str,
    ) -> String {
        let mut out = String::new();
        let mut rest = message;
        while let Some(start) = rest.find('{') {
            out.push_str(&rest[..start]);
            let after = &rest[start + 1..];
            let Some(end) = after.find('}') else {
                out.push_str(&rest[start..]);
                rest = "";
                break;
            };
            let expression = &after[..end];
            rest = &after[end + 1..];
            let value = self
                .fetch_top_frame(thread_id)
                .and_then(|frame| self.evaluate_text(thread_id, &frame, expression).ok())
                .map(|value| format_value(self, &value, None).0)
                .unwrap_or_else(|| "<error>".to_owned());
            if expression.is_empty() {
                out.push_str(&format!("{value}"));
            } else {
                out.push_str(&value);
            }
        }
        out.push_str(rest);
        let _ = location;
        out
    }
}
