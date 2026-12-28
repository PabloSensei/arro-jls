//! Part of the DAP session: stepping.

use super::*;

impl Session {
    pub(super) fn handle_continue(&mut self, request_seq: i64, command: &str, arguments: &Value) {
        let _thread = arguments.get("threadId").and_then(Value::as_i64);
        self.clear_step_request();
        if self.restart_breakpoint.is_some() {
            // Restarting keeps the pending breakpoint; only resume.
        }
        self.respond_ok(request_seq, command, json!({"allThreadsContinued": true}));
        self.reset_stop_caches();
        if self.writer.is_some() && !self.jdwp_closed {
            let _ = self.call_string(1, 9, Vec::new());
            self.vm_suspended = false;
        }
        self.event("continued", json!({"allThreadsContinued": true}));
    }

    pub(super) fn handle_pause(&mut self, request_seq: i64, command: &str, arguments: &Value) {
        let _thread = arguments.get("threadId").and_then(Value::as_i64);
        if self.writer.is_some() && !self.jdwp_closed {
            let _ = self.call_string(1, 8, Vec::new());
            self.vm_suspended = true;
        }
        self.respond_ok(request_seq, command, json!({}));
        let threads = self.fetch_threads();
        let thread = self
            .current_thread
            .filter(|id| threads.contains(id))
            .or_else(|| threads.first().copied());
        if let Some(thread) = thread {
            self.current_thread = Some(thread);
            self.reset_stop_caches();
            self.send_stopped("pause", thread, Some("Paused"));
        }
    }

    pub(super) fn apply_step_filters(&mut self, arguments: &Value) {
        let source = arguments
            .get("filters")
            .filter(|value| value.is_object())
            .unwrap_or(arguments);
        if let Some(list) = source.get("skipClasses").and_then(Value::as_array) {
            let patterns = list
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>();
            self.step_filters.skip_classes = patterns;
        }
        if let Some(value) = source.get("skipSynthetics").and_then(Value::as_bool) {
            self.step_filters.skip_synthetics = value;
        }
        if let Some(value) = source.get("skipConstructors").and_then(Value::as_bool) {
            self.step_filters.skip_constructors = value;
        }
        if let Some(value) = source
            .get("skipStaticInitializers")
            .and_then(Value::as_bool)
        {
            self.step_filters.skip_static_initializers = value;
        }
        if let Some(value) = source.get("justMyCode").and_then(Value::as_bool) {
            self.step_filters.just_my_code = value;
        }
    }

    pub(super) fn step_location_is_filtered(&mut self, location: &Location) -> bool {
        let filters = self.step_filters.clone();
        let method = self.method_info(location.class_id, location.method_id);
        let (name, mods) = method
            .map(|method| (method.name, method.mods))
            .unwrap_or_default();
        if filters.skip_synthetics
            && (mods & 0x0040 != 0
                || mods & 0x1000 != 0
                || name.starts_with("lambda$")
                || name.starts_with("access$"))
        {
            return true;
        }
        if filters.skip_constructors && name == "<init>" {
            return true;
        }
        if filters.skip_static_initializers && name == "<clinit>" {
            return true;
        }
        let signature = self.class_signature(location.class_id).unwrap_or_default();
        let class_name = class_name_of_signature(&signature);
        if filters
            .skip_classes
            .iter()
            .any(|pattern| class_pattern_matches(pattern, &class_name))
        {
            return true;
        }
        if filters.just_my_code {
            let is_project = self.class_source_info(location.class_id).is_some_and(
                |(package, source_file, _, _)| {
                    self.project.source_file(&package, &source_file).is_some()
                },
            );
            if !is_project {
                return true;
            }
        }
        false
    }

    pub(super) fn handle_step(
        &mut self,
        request_seq: i64,
        command: &str,
        arguments: &Value,
        mode: StepMode,
    ) {
        let thread_id = arguments
            .get("threadId")
            .and_then(Value::as_i64)
            .map(|id| id as u64)
            .or(self.current_thread)
            .or_else(|| self.active_thread());
        let Some(thread_id) = thread_id else {
            self.respond_error(request_seq, command, "no thread to step");
            return;
        };
        self.step_filters = self.default_step_filters.clone();
        self.apply_step_filters(arguments);
        let target = arguments
            .get("targetId")
            .and_then(Value::as_i64)
            .and_then(|id| self.step_target_name(id));
        self.clear_step_request();
        let depth = match mode {
            StepMode::In => 0,
            StepMode::Next => 1,
            StepMode::Out => 2,
        };
        let mut builder = self.builder();
        builder.u8(10).object_id(thread_id).i32(1).i32(depth);
        let modifier = builder.into_vec();
        let request_id = self.set_event_request(1, 2, modifier);
        match request_id {
            Ok(request_id) => {
                self.request_owner.insert(request_id, RequestOwner::Step);
                self.step_request = Some(request_id);
                self.pending_step = Some((mode, thread_id, target));
                self.respond_ok(request_seq, command, json!({}));
                self.reset_stop_caches();
                self.current_thread = Some(thread_id);
                if self.writer.is_some() && !self.jdwp_closed {
                    let _ = self.call_string(1, 9, Vec::new());
                    self.vm_suspended = false;
                }
                self.event("continued", json!({"allThreadsContinued": true}));
            }
            Err(error) => self.respond_error(request_seq, command, &error),
        }
    }

    pub(super) fn handle_step_in_targets(
        &mut self,
        request_seq: i64,
        command: &str,
        arguments: &Value,
    ) {
        let frame_id = arguments
            .get("frameId")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let mut targets = Vec::new();
        if let Some(frame) = self.frames.get(&frame_id).cloned() {
            if let Some(source) = &frame.source {
                if let Ok(text) = std::fs::read_to_string(source) {
                    let parse = || {
                        crate::model::SemanticModel::parse_with_error_analyzed_with_workspace(&text)
                    };
                    let parsed = crate::model::with_flow_analysis(|| {
                        crate::model::with_builtin_fallback(parse)
                    });
                    if let Some(model) = parsed.0 {
                        if let Some(analysis) = model.analysis.as_ref() {
                            let mut calls: Vec<(usize, String)> = Vec::new();
                            for call in &analysis.calls {
                                if call.is_constructor {
                                    continue;
                                }
                                let line = text[..call.name_start.min(text.len())]
                                    .bytes()
                                    .filter(|byte| *byte == b'\n')
                                    .count()
                                    + 1;
                                if line as i32 != frame.line {
                                    continue;
                                }
                                calls.push((call.name_start, call.name.clone()));
                            }
                            calls.sort_by_key(|(offset, _)| *offset);
                            calls.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);
                            for (index, (_, name)) in calls.into_iter().enumerate() {
                                let id = index as i64 + 1;
                                self.step_targets.insert(id, name.clone());
                                targets.push(json!({"id": id, "label": format!("{name}()")}));
                            }
                        }
                    }
                }
            }
        }
        self.respond_ok(request_seq, command, json!({"targets": targets}));
    }

    pub(super) fn step_target_name(&self, id: i64) -> Option<String> {
        self.step_targets.get(&id).cloned()
    }

    pub(super) fn handle_restart_frame(
        &mut self,
        request_seq: i64,
        command: &str,
        arguments: &Value,
    ) {
        let frame_id = arguments
            .get("frameId")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let Some(frame) = self.frames.get(&frame_id).cloned() else {
            self.respond_error(request_seq, command, "unknown frame");
            return;
        };
        if !self.can_pop_frames {
            self.respond_error(request_seq, command, "the debuggee cannot pop frames");
            return;
        }
        if self.step_request.take().is_some() {
            // cleared below by request owner
        }
        self.clear_step_request();
        // Find the first line of the method to stop at after the frame is re-entered.
        let lines = self
            .line_table(frame.class_id, frame.method_id)
            .unwrap_or_default();
        let first_location = lines
            .iter()
            .min_by_key(|(index, _)| *index)
            .map(|(index, _)| *index)
            .or(Some(frame.index));
        let Some(first_index) = first_location else {
            self.respond_error(request_seq, command, "no code location for the frame");
            return;
        };
        let mut builder = self.builder();
        builder.object_id(frame.thread_id).frame_id(frame.frame_id);
        if let Err(error) = self.call_string(16, 4, builder.into_vec()) {
            self.respond_error(request_seq, command, &error);
            return;
        }
        // Put a one-shot breakpoint at the method's first location and resume.
        let mut builder = self.builder();
        builder
            .u8(7)
            .u8(1)
            .ref_type_id(frame.class_id)
            .method_id(frame.method_id)
            .u64(first_index);
        let modifier = builder.into_vec();
        match self.set_event_request(2, 2, modifier) {
            Ok(request_id) => {
                self.request_owner
                    .insert(request_id, RequestOwner::RestartStep);
                self.restart_breakpoint = Some(request_id);
                self.respond_ok(request_seq, command, json!({}));
                self.reset_stop_caches();
                self.current_thread = Some(frame.thread_id);
                if self.writer.is_some() && !self.jdwp_closed {
                    let _ = self.call_string(1, 9, Vec::new());
                    self.vm_suspended = false;
                }
                self.event("continued", json!({"allThreadsContinued": true}));
            }
            Err(error) => self.respond_error(request_seq, command, &error),
        }
    }

    pub(super) fn handle_step_event(
        &mut self,
        request_id: i32,
        thread_id: u64,
        location: &Location,
    ) -> StopOutcome {
        if !matches!(
            self.request_owner.get(&request_id),
            Some(RequestOwner::Step)
        ) {
            return StopOutcome::Resume;
        }
        let Some((mode, _step_thread, target)) = self.pending_step.clone() else {
            return StopOutcome::Resume;
        };
        if let Some(target_name) = target.as_deref() {
            let method = self.method_info(location.class_id, location.method_id);
            let name = method.map(|method| method.name).unwrap_or_default();
            if !name.contains(target_name) {
                // Keep stepping into calls until the chosen call is entered.
                return StopOutcome::ResumeAndStep;
            }
            self.pending_step = Some((mode, thread_id, None));
        }
        let class_sig = self.class_signature(location.class_id).unwrap_or_default();
        let class_name = class_name_of_signature(&class_sig);
        let method_name = self
            .method_info(location.class_id, location.method_id)
            .map(|method| method.name)
            .unwrap_or_default();
        let hidden_lambda_frame = class_name.starts_with("0x")
            || class_name.contains("$$Lambda")
            || class_name.contains("Lambda")
            || method_name.starts_with("lambda$");
        if matches!(mode, StepMode::Out) && hidden_lambda_frame {
            return StopOutcome::ResumeAndStep;
        }
        if matches!(mode, StepMode::In) && self.step_location_is_filtered(location) {
            return StopOutcome::ResumeAndStep;
        }
        self.clear_step_request();
        self.pending_step = None;
        self.current_thread = Some(thread_id);
        self.reset_stop_caches();
        self.send_stopped("step", thread_id, Some("Stepped"));
        StopOutcome::Stop
    }

    pub(super) fn install_step_request(
        &mut self,
        thread_id: u64,
        mode: StepMode,
        target: Option<String>,
    ) {
        self.clear_step_request();
        let depth = match mode {
            StepMode::In => 0,
            StepMode::Next => 1,
            StepMode::Out => 2,
        };
        let mut builder = self.builder();
        builder.u8(10).object_id(thread_id).i32(1).i32(depth);
        let modifier = builder.into_vec();
        if let Ok(request_id) = self.set_event_request(1, 2, modifier) {
            self.request_owner.insert(request_id, RequestOwner::Step);
            self.step_request = Some(request_id);
            self.pending_step = Some((mode, thread_id, target));
        }
    }

    pub(super) fn clear_step_request(&mut self) {
        if let Some(request_id) = self.step_request.take() {
            self.request_owner.remove(&request_id);
            self.clear_event_request(1, request_id);
        }
        self.pending_step = None;
    }

    pub(super) fn send_stopped(&mut self, reason: &str, thread_id: u64, text: Option<&str>) {
        self.current_thread = Some(thread_id);
        let mut body = json!({
            "reason": reason,
            "threadId": thread_id as i64,
            "allThreadsStopped": true,
        });
        if let Some(text) = text {
            body["text"] = json!(text);
        }
        if reason == "exception" && !self.last_exception.class_name.is_empty() {
            body["description"] = json!(self.last_exception.description);
            body["text"] = json!(self.last_exception.description);
        }
        self.event("stopped", body);
    }
}
