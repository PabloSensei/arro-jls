//! Part of the DAP session: variables.

use super::*;

impl Session {
    pub(super) fn release_handles(&mut self) {
        let mut ids: Vec<u64> = Vec::new();
        for handle in self.handles.values() {
            match handle {
                Handle::Object { id, .. } | Handle::Array { id, .. } => ids.push(*id),
                _ => {}
            }
        }
        ids.sort_unstable();
        ids.dedup();
        for id in ids {
            if self.pinned_objects.remove(&id) {
                let mut builder = self.builder();
                builder.object_id(id);
                let _ = self.call_string(9, 8, builder.into_vec());
            }
        }
        self.handles.clear();
        self.handles_by_object.clear();
    }

    pub(super) fn reset_stop_caches(&mut self) {
        self.release_handles();
        self.frames.clear();
        self.frames_by_key.clear();
        self.object_types.clear();
        self.last_return_value = None;
    }

    pub(super) fn handle_scopes(&mut self, request_seq: i64, command: &str, arguments: &Value) {
        let frame_id = arguments
            .get("frameId")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let Some(frame) = self.frames.get(&frame_id).cloned() else {
            self.respond_error(request_seq, command, "unknown frame");
            return;
        };
        let local_handle = self.next_handle_id;
        self.next_handle_id += 1;
        self.handles.insert(
            local_handle,
            Handle::Scope {
                frame_id,
                static_scope: false,
                items: None,
            },
        );
        let mut scopes = vec![json!({
            "name": "Local",
            "presentationHint": "locals",
            "variablesReference": local_handle,
            "expensive": false,
        })];
        let has_static = self
            .fields_of(frame.class_id)
            .map(|fields| {
                fields
                    .iter()
                    .any(|field| field.is_static() && !field.is_synthetic())
            })
            .unwrap_or(false);
        if has_static && self.show_static_variables {
            let static_handle = self.next_handle_id;
            self.next_handle_id += 1;
            self.handles.insert(
                static_handle,
                Handle::Scope {
                    frame_id,
                    static_scope: true,
                    items: None,
                },
            );
            scopes.push(json!({
                "name": "Static",
                "variablesReference": static_handle,
                "expensive": true,
            }));
        }
        self.respond_ok(request_seq, command, json!({"scopes": scopes}));
    }

    pub(super) fn handle_variables(&mut self, request_seq: i64, command: &str, arguments: &Value) {
        let reference = arguments
            .get("variablesReference")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let start = arguments
            .get("start")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0) as usize;
        let count = arguments
            .get("count")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0) as usize;
        let items = match self.handle_items(reference) {
            Some(items) => items,
            None => Vec::new(),
        };
        let request_hex = arguments
            .get("format")
            .and_then(|format| format.get("hex"))
            .and_then(Value::as_bool);
        let previous_hex = self.hex_values;
        if let Some(hex) = request_hex {
            self.hex_values = hex;
        }
        let end = if count == 0 {
            items.len()
        } else {
            (start + count).min(items.len())
        };
        let slice = if start < items.len() {
            &items[start..end]
        } else {
            &[][..]
        };
        let mut variables = Vec::with_capacity(slice.len());
        for item in slice {
            let (value_text, type_name) = self.format_var_value(item);
            let mut entry = json!({
                "name": item.name,
                "value": value_text,
                "type": type_name,
                "variablesReference": item.reference.unwrap_or(0),
            });
            if let Some(name) = &item.evaluate_name {
                entry["evaluateName"] = json!(name);
            }
            if let Some(hint) = &item.presentation {
                entry["presentationHint"] = hint.clone();
            }
            variables.push(entry);
        }
        self.hex_values = previous_hex;
        self.respond_ok(request_seq, command, json!({"variables": variables}));
    }

    pub(super) fn format_var_value(&mut self, item: &VarItem) -> (String, String) {
        let (text, type_name) = format_value(self, &item.value, Some(&item.type_name));
        (
            text,
            if type_name.is_empty() {
                item.type_name.clone()
            } else {
                type_name
            },
        )
    }

    pub(super) fn handle_items(&mut self, reference: i64) -> Option<Vec<VarItem>> {
        let handle = self.handles.get(&reference)?.clone();
        match handle {
            Handle::Scope {
                frame_id,
                static_scope,
                items,
            } => {
                if let Some(items) = items {
                    return Some(items);
                }
                let items = if static_scope {
                    self.collect_static_variables(frame_id)
                } else {
                    self.collect_local_variables(frame_id)
                };
                if let Some(Handle::Scope { items: slot, .. }) = self.handles.get_mut(&reference) {
                    *slot = Some(items.clone());
                }
                Some(items)
            }
            Handle::Object {
                id,
                type_id,
                signature,
                items,
                primary,
            } => {
                if let Some(items) = items {
                    return Some(items);
                }
                let (type_id, signature) = match (type_id, signature) {
                    (Some(type_id), Some(signature)) => (type_id, signature),
                    _ => {
                        let (_, type_id) = self.object_type(id)?;
                        let signature = self.class_signature(type_id).unwrap_or_default();
                        if let Some(Handle::Object {
                            type_id: tid,
                            signature: sig,
                            ..
                        }) = self.handles.get_mut(&reference)
                        {
                            *tid = Some(type_id);
                            *sig = Some(signature.clone());
                        }
                        (type_id, signature)
                    }
                };
                let items = if !primary.is_empty() {
                    primary
                } else if signature == "Ljava/lang/String;" {
                    Vec::new()
                } else if is_boxed_signature(&signature) {
                    self.collect_boxed_items(id, &signature)
                } else if self.is_collection_type(type_id, "Ljava/util/Map;") {
                    self.collect_map_items(id, type_id)
                } else if self.is_collection_type(type_id, "Ljava/util/Collection;")
                    || self.is_collection_type(type_id, "Ljava/lang/Iterable;")
                {
                    self.collect_collection_items(id)
                } else {
                    self.collect_object_fields(id, type_id)
                };
                if let Some(Handle::Object { items: slot, .. }) = self.handles.get_mut(&reference) {
                    *slot = Some(items.clone());
                }
                Some(items)
            }
            Handle::Array {
                id,
                signature,
                len,
                items,
            } => {
                if let Some(items) = items {
                    return Some(items);
                }
                let items = self.collect_array_items(id, &signature, len);
                if let Some(Handle::Array { items: slot, .. }) = self.handles.get_mut(&reference) {
                    *slot = Some(items.clone());
                }
                Some(items)
            }
        }
    }

    pub(super) fn handle_set_variable(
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
        let value_text = arguments
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let items = self.handle_items(reference).unwrap_or_default();
        let Some(item) = items.iter().find(|item| item.name == name).cloned() else {
            self.respond_error(request_seq, command, "unknown variable");
            return;
        };
        let Some(target) = item.mutable.clone() else {
            self.respond_error(request_seq, command, "the variable is read-only");
            return;
        };
        let frame_id = self
            .selected_frame
            .or_else(|| self.frames.values().next().map(|frame| frame.dap_id))
            .unwrap_or(0);
        let Some(mut frame) = self.frames.get(&frame_id).cloned() else {
            self.respond_error(request_seq, command, "no selected frame");
            return;
        };
        self.refresh_frame_id(&mut frame);
        let assigned = match self.evaluate_text(frame.thread_id, &frame, value_text) {
            Ok(value) => value,
            Err(error) => {
                self.respond_error(request_seq, command, &error);
                return;
            }
        };
        let result = match target {
            MutTarget::LocalSlot { slot, signature } => {
                let value = match self.coerce_to_descriptor(&assigned, &signature) {
                    Ok(value) => value,
                    Err(error) => {
                        self.respond_error(request_seq, command, &error);
                        return;
                    }
                };
                let mut builder = self.builder();
                builder
                    .object_id(frame.thread_id)
                    .frame_id(frame.frame_id)
                    .u32(1)
                    .i32(slot)
                    .value(&value);
                self.call_string(16, 2, builder.into_vec()).map(|_| ())
            }
            MutTarget::Field {
                object,
                class_id,
                field_id,
                signature,
            } => {
                let tag = descriptor_tag(&signature);
                let value = match self.coerce_to_descriptor(&assigned, &signature) {
                    Ok(value) => value,
                    Err(error) => {
                        self.respond_error(request_seq, command, &error);
                        return;
                    }
                };
                if let Some(object_id) = object {
                    self.set_object_field(object_id, field_id, &value, tag)
                } else {
                    self.set_static_field(class_id, field_id, &value, tag)
                }
            }
            MutTarget::ArrayElement { array_id, index } => {
                let signature = self
                    .object_signature(array_id)
                    .unwrap_or_else(|| "[Ljava/lang/Object;".to_owned());
                let element = signature
                    .strip_prefix('[')
                    .unwrap_or("Ljava/lang/Object;")
                    .to_owned();
                let value = match self.coerce_to_descriptor(&assigned, &element) {
                    Ok(value) => value,
                    Err(error) => {
                        self.respond_error(request_seq, command, &error);
                        return;
                    }
                };
                let tag = descriptor_tag(&element);
                self.array_set(array_id, index, &value, tag)
            }
        };
        match result {
            Ok(()) => {
                if let Some(Handle::Scope { items, .. })
                | Some(Handle::Object { items, .. })
                | Some(Handle::Array { items, .. }) = self.handles.get_mut(&reference)
                {
                    *items = None;
                }
                let (value_text, type_name) = format_value(self, &assigned, Some(&item.type_name));
                self.respond_ok(
                    request_seq,
                    command,
                    json!({
                        "value": value_text,
                        "type": type_name,
                        "variablesReference": 0,
                    }),
                );
            }
            Err(error) => self.respond_error(request_seq, command, &error),
        }
    }

    // ------------------------------------------------------------------
    // Variables collection
    // ------------------------------------------------------------------

    pub(super) fn collect_local_variables(&mut self, frame_id: i64) -> Vec<VarItem> {
        let Some(mut frame) = self.frames.get(&frame_id).cloned() else {
            return Vec::new();
        };
        self.ensure_frame_current(&mut frame);
        let mut items = Vec::new();
        if let Some((value, type_name)) = self.frame_this(&frame) {
            let reference = self.handle_for_value(&value);
            items.push(VarItem {
                name: "this".to_owned(),
                value,
                type_name,
                evaluate_name: Some("this".to_owned()),
                presentation: None,
                mutable: None,
                reference,
            });
        }
        let table = self.variable_table(frame.class_id, frame.method_id);
        if let Some((_arg_count, entries)) = table {
            let live: Vec<VarEntry> = entries
                .into_iter()
                .filter(|entry| {
                    entry.name != "this"
                        && !entry.name.is_empty()
                        && entry.code_index <= frame.index
                        && (entry.length == 0 || frame.index < entry.code_index + entry.length)
                })
                .collect();
            if !live.is_empty() {
                let mut slot_types: HashMap<i32, u8> = HashMap::new();
                for entry in &live {
                    slot_types
                        .entry(entry.slot)
                        .or_insert_with(|| descriptor_tag(&entry.signature));
                }
                let mut slots: Vec<i32> = slot_types.keys().copied().collect();
                slots.sort_unstable();
                let mut builder = self.builder();
                builder
                    .object_id(frame.thread_id)
                    .frame_id(frame.frame_id)
                    .u32(slots.len() as u32);
                for slot in &slots {
                    builder
                        .i32(*slot)
                        .u8(*slot_types.get(slot).unwrap_or(&b'L'));
                }
                let values = self
                    .call_string(16, 1, builder.into_vec())
                    .ok()
                    .and_then(|reply| {
                        let mut cursor = Cursor::new(&reply, self.sizes);
                        let count = cursor.i32().ok()?.clamp(0, 10_000);
                        let mut values = Vec::with_capacity(count as usize);
                        for _ in 0..count {
                            values.push(cursor.tagged_value().ok()?);
                        }
                        Some(values)
                    })
                    .unwrap_or_default();
                let by_slot: HashMap<i32, JValue> =
                    slots.iter().copied().zip(values.into_iter()).collect();
                let mut seen = HashSet::new();
                for entry in live {
                    if !seen.insert(entry.name.clone()) {
                        continue;
                    }
                    let value = by_slot.get(&entry.slot).cloned().unwrap_or(JValue::Void);
                    if matches!(value, JValue::Void) {
                        continue;
                    }
                    let type_name = jvm_type_to_name(&entry.signature);
                    let reference = self.handle_for_value(&value);
                    let mutable = MutTarget::LocalSlot {
                        slot: entry.slot,
                        signature: entry.signature.clone(),
                    };
                    items.push(VarItem {
                        name: entry.name.clone(),
                        value,
                        type_name,
                        evaluate_name: Some(entry.name),
                        presentation: None,
                        mutable: Some(mutable),
                        reference,
                    });
                }
            }
        }
        if let Some((value, return_type)) = self.last_return_value.clone()
            && frame.dap_id == self.selected_frame.unwrap_or(frame.dap_id)
        {
            let reference = self.handle_for_value(&value);
            items.push(VarItem {
                name: "<return value>".to_owned(),
                value,
                type_name: return_type,
                evaluate_name: None,
                presentation: None,
                mutable: None,
                reference,
            });
        }
        items
    }

    pub(crate) fn frame_this(&mut self, frame: &FrameRef) -> Option<(JValue, String)> {
        if frame.is_static {
            return None;
        }
        let mut builder = self.builder();
        builder.object_id(frame.thread_id).frame_id(frame.frame_id);
        let reply = self.call_string(16, 3, builder.into_vec()).ok()?;
        let mut cursor = Cursor::new(&reply, self.sizes);
        let value = cursor.tagged_value().ok()?;
        if matches!(value, JValue::Null | JValue::Void) {
            return None;
        }
        let signature = self
            .object_signature(value.object_id().unwrap_or(0))
            .or_else(|| self.class_signature(frame.class_id))
            .unwrap_or_else(|| "Ljava/lang/Object;".to_owned());
        Some((value, jvm_type_to_name(&signature)))
    }

    pub(crate) fn frame_this_for(&mut self, frame: &FrameRef) -> Option<JValue> {
        self.frame_this(frame).map(|(value, _)| value)
    }

    pub(super) fn collect_static_variables(&mut self, frame_id: i64) -> Vec<VarItem> {
        let Some(frame) = self.frames.get(&frame_id).cloned() else {
            return Vec::new();
        };
        let Some(fields) = self.fields_of(frame.class_id) else {
            return Vec::new();
        };
        let static_fields: Vec<JdwpField> = fields
            .into_iter()
            .filter(|field| field.is_static() && !field.is_synthetic())
            .collect();
        if static_fields.is_empty() {
            return Vec::new();
        }
        let ids: Vec<u64> = static_fields.iter().map(|field| field.id).collect();
        let values = self
            .get_static_fields(frame.class_id, &ids)
            .unwrap_or_default();
        let mut items = Vec::new();
        for (field, value) in static_fields.iter().zip(values.into_iter()) {
            let type_name = jvm_type_to_name(&field.signature);
            let reference = self.handle_for_value(&value);
            let class_name = self
                .class_signature(frame.class_id)
                .map(|signature| class_name_of_signature(&signature))
                .unwrap_or_default();
            items.push(VarItem {
                name: field.name.clone(),
                value,
                type_name,
                evaluate_name: Some(format!("{class_name}.{}", field.name)),
                presentation: Some(json!({"kind": "property", "attributes": ["static"]})),
                mutable: Some(MutTarget::Field {
                    object: None,
                    class_id: frame.class_id,
                    field_id: field.id,
                    signature: field.signature.clone(),
                }),
                reference,
            });
        }
        items
    }

    pub(super) fn collect_object_fields(&mut self, object_id: u64, type_id: u64) -> Vec<VarItem> {
        let hierarchy = self.type_hierarchy(type_id);
        let mut items = Vec::new();
        let mut queried: Vec<(u64, JdwpField)> = Vec::new();
        for class_id in hierarchy {
            let Some(fields) = self.fields_of(class_id) else {
                continue;
            };
            for field in fields {
                if field.is_static() || field.is_synthetic() {
                    continue;
                }
                queried.push((class_id, field));
            }
        }
        let ids: Vec<u64> = queried.iter().map(|(_, field)| field.id).collect();
        let values = self.get_object_fields(object_id, &ids).unwrap_or_default();
        for ((class_id, field), value) in queried.into_iter().zip(values.into_iter()) {
            let type_name = jvm_type_to_name(&field.signature);
            let reference = self.handle_for_value(&value);
            let declaring = self
                .class_signature(class_id)
                .map(|signature| class_name_of_signature(&signature))
                .unwrap_or_default();
            items.push(VarItem {
                name: field.name.clone(),
                value,
                type_name,
                evaluate_name: Some(format!("{declaring}.{}", field.name)),
                presentation: None,
                mutable: Some(MutTarget::Field {
                    object: Some(object_id),
                    class_id,
                    field_id: field.id,
                    signature: field.signature.clone(),
                }),
                reference,
            });
        }
        items
    }

    pub(super) fn collect_boxed_items(&mut self, object_id: u64, signature: &str) -> Vec<VarItem> {
        let type_name = jvm_type_to_name(signature);
        let thread_id = match self.active_thread() {
            Some(thread_id) => thread_id,
            None => return Vec::new(),
        };
        let method = match signature {
            "Ljava/lang/Boolean;" => "booleanValue",
            "Ljava/lang/Byte;" => "byteValue",
            "Ljava/lang/Character;" => "charValue",
            "Ljava/lang/Short;" => "shortValue",
            "Ljava/lang/Integer;" => "intValue",
            "Ljava/lang/Long;" => "longValue",
            "Ljava/lang/Float;" => "floatValue",
            "Ljava/lang/Double;" => "doubleValue",
            _ => return Vec::new(),
        };
        let value = match self.invoke_object_named_raw(
            thread_id,
            object_id,
            method,
            Vec::new(),
            Duration::from_secs(3),
        ) {
            Ok(value) => value,
            Err(_) => {
                // Read the boxed field directly as a fallback.
                let boxed_type = self.object_type(object_id).map(|(_, id)| id).unwrap_or(0);
                if let Some((field_id, _)) = self.find_field_in_hierarchy(boxed_type, "value") {
                    self.get_object_fields(object_id, &[field_id])
                        .ok()
                        .and_then(|mut values| values.pop())
                        .unwrap_or(JValue::Null)
                } else {
                    JValue::Null
                }
            }
        };
        vec![VarItem {
            name: String::new(),
            value,
            type_name,
            evaluate_name: None,
            presentation: Some(json!({"kind": "data"})),
            mutable: None,
            reference: None,
        }]
    }

    pub(super) fn is_collection_type(&mut self, type_id: u64, target_signature: &str) -> bool {
        if let Some(signature) = self.class_signature(type_id)
            && signature == target_signature
        {
            return true;
        }
        for id in self.type_hierarchy(type_id) {
            if let Some(signature) = self.class_signature(id) {
                if signature == target_signature {
                    return true;
                }
            }
        }
        false
    }

    pub(super) fn collect_array_items(
        &mut self,
        array_id: u64,
        signature: &str,
        len: i32,
    ) -> Vec<VarItem> {
        let element_sig = signature
            .strip_prefix('[')
            .unwrap_or("Ljava/lang/Object;")
            .to_owned();
        let element_type = jvm_type_to_name(&element_sig);
        let limit = len.clamp(0, 10_000);
        let values = self.array_get(array_id, 0, limit).unwrap_or_default();
        let mut items = Vec::new();
        for (index, value) in values.into_iter().enumerate() {
            let reference = self.handle_for_value(&value);
            items.push(VarItem {
                name: format!("[{index}]"),
                value,
                type_name: element_type.clone(),
                evaluate_name: Some(format!("[{index}]")),
                presentation: None,
                mutable: Some(MutTarget::ArrayElement {
                    array_id,
                    index: index as i32,
                }),
                reference,
            });
        }
        items
    }

    pub(super) fn collect_collection_items(&mut self, collection_id: u64) -> Vec<VarItem> {
        let Some(thread_id) = self.active_thread() else {
            return Vec::new();
        };
        let array_id = match self.invoke_object_named_raw(
            thread_id,
            collection_id,
            "toArray",
            Vec::new(),
            Duration::from_secs(3),
        ) {
            Ok(value) => value.object_id(),
            Err(_) => None,
        };
        let Some(array_id) = array_id else {
            return Vec::new();
        };
        let len = self.array_length(array_id).unwrap_or(0);
        let values = self
            .array_get(array_id, 0, len.clamp(0, 1000))
            .unwrap_or_default();
        let mut items = Vec::new();
        for (index, value) in values.into_iter().enumerate() {
            let type_name = self
                .object_signature(value.object_id().unwrap_or(0))
                .map(|signature| jvm_type_to_name(&signature))
                .unwrap_or_else(|| "Object".to_owned());
            let reference = self.handle_for_value(&value);
            items.push(VarItem {
                name: format!("[{index}]"),
                value,
                type_name,
                evaluate_name: None,
                presentation: None,
                mutable: None,
                reference,
            });
        }
        items
    }

    pub(super) fn collect_map_items(&mut self, map_id: u64, _type_id: u64) -> Vec<VarItem> {
        let Some(thread_id) = self.active_thread() else {
            return Vec::new();
        };
        let entries = match self.invoke_object_named_raw(
            thread_id,
            map_id,
            "entrySet",
            Vec::new(),
            Duration::from_secs(3),
        ) {
            Ok(set) => match self.invoke_object_named_raw(
                thread_id,
                set.object_id().unwrap_or(0),
                "toArray",
                Vec::new(),
                Duration::from_secs(3),
            ) {
                Ok(array) => array.object_id(),
                Err(_) => None,
            },
            Err(_) => None,
        };
        let Some(array_id) = entries else {
            return Vec::new();
        };
        let len = self.array_length(array_id).unwrap_or(0).clamp(0, 1000);
        let entries = self.array_get(array_id, 0, len).unwrap_or_default();
        let mut items = Vec::new();
        for (index, entry) in entries.into_iter().enumerate() {
            let entry_id = match entry.object_id() {
                Some(id) => id,
                None => continue,
            };
            let key = self
                .invoke_object_named_raw(
                    thread_id,
                    entry_id,
                    "getKey",
                    Vec::new(),
                    Duration::from_secs(3),
                )
                .unwrap_or(JValue::Null);
            let value = self
                .invoke_object_named_raw(
                    thread_id,
                    entry_id,
                    "getValue",
                    Vec::new(),
                    Duration::from_secs(3),
                )
                .unwrap_or(JValue::Null);
            let key_text = format_value(self, &key, None).0;
            let type_name = self
                .object_signature(value.object_id().unwrap_or(0))
                .map(|signature| jvm_type_to_name(&signature))
                .unwrap_or_else(|| format_value(self, &value, None).1);
            let reference = self.handle_for_value(&value);
            items.push(VarItem {
                name: if key_text.is_empty() {
                    format!("[{index}]")
                } else {
                    key_text
                },
                value,
                type_name,
                evaluate_name: None,
                presentation: None,
                mutable: None,
                reference,
            });
        }
        items
    }

    pub(super) fn handle_for_value(&mut self, value: &JValue) -> Option<i64> {
        let id = value.object_id()?;
        if let Some(existing) = self.handles_by_object.get(&id) {
            return Some(*existing);
        }
        let (tag, type_id) = self.object_type(id)?;
        let signature = self.class_signature(type_id).unwrap_or_default();
        if signature == "Ljava/lang/String;" {
            return None;
        }
        let handle_id = self.next_handle_id;
        self.next_handle_id += 1;
        if signature.starts_with('[') || tag == 3 {
            let len = self.array_length(id).unwrap_or(0);
            self.handles.insert(
                handle_id,
                Handle::Array {
                    id,
                    signature,
                    len,
                    items: None,
                },
            );
        } else {
            let primary = if is_boxed_signature(&signature) {
                Vec::new()
            } else {
                Vec::new()
            };
            self.handles.insert(
                handle_id,
                Handle::Object {
                    id,
                    type_id: Some(type_id),
                    signature: Some(signature),
                    items: None,
                    primary,
                },
            );
        }
        self.handles_by_object.insert(id, handle_id);
        self.pin_object(id);
        Some(handle_id)
    }

    pub(super) fn pin_object(&mut self, id: u64) {
        if id == 0 || self.pinned_objects.contains(&id) || self.pinned_objects.len() >= 4096 {
            return;
        }
        let mut builder = self.builder();
        builder.object_id(id);
        if self.call_string(9, 7, builder.into_vec()).is_ok() {
            self.pinned_objects.insert(id);
        }
    }
}
