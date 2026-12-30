//! Part of the DAP session: connection.

use super::*;

impl Session {
    // ------------------------------------------------------------------
    // JDWP calls
    // ------------------------------------------------------------------

    pub(super) fn send_raw(
        &mut self,
        writer: &mut JdwpWriter,
        set: u8,
        command: u8,
        data: Vec<u8>,
    ) -> Result<i32, String> {
        let id = writer.allocate_id();
        writer
            .send_command(id, set, command, &data)
            .map_err(|error| format!("JDWP send failed: {error}"))?;
        Ok(id)
    }

    /// Sends a command and waits for its reply, queueing events and DAP requests that
    /// arrive in the meantime.
    pub(crate) fn call_timeout(
        &mut self,
        set: u8,
        command: u8,
        data: Vec<u8>,
        timeout: Duration,
    ) -> Result<Vec<u8>, JDWPFailure> {
        let Some(writer) = self.writer.as_mut() else {
            return Err(JDWPFailure::Closed);
        };
        let id = writer.allocate_id();
        let packet_id = id;
        if let Err(error) = writer.send_command(id, set, command, &data) {
            return Err(JDWPFailure::Io(format!("JDWP send failed: {error}")));
        }
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(JDWPFailure::Io("the JVM did not answer in time".to_owned()));
            }
            match self.incoming.recv_timeout(remaining) {
                Ok(Incoming::Packet(packet)) => {
                    if let Some(reply) = parse_reply(&packet) {
                        if reply.id == packet_id {
                            if reply.error != 0 {
                                return Err(JDWPFailure::Error(reply.error));
                            }
                            return Ok(reply.data);
                        }
                    } else {
                        self.pending_packets.push_back(packet);
                    }
                }
                Ok(Incoming::Dap(request)) => self.backlog_dap.push_back(request),
                Ok(Incoming::DapClosed) => self.dap_closed = true,
                Ok(Incoming::JdwpClosed) => {
                    self.jdwp_closed = true;
                    return Err(JDWPFailure::Closed);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    return Err(JDWPFailure::Io("the JVM did not answer in time".to_owned()));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(JDWPFailure::Closed);
                }
            }
        }
    }

    pub(crate) fn call(
        &mut self,
        set: u8,
        command: u8,
        data: Vec<u8>,
    ) -> Result<Vec<u8>, JDWPFailure> {
        self.call_timeout(set, command, data, DEFAULT_CALL_TIMEOUT)
    }

    pub(crate) fn call_string(
        &mut self,
        set: u8,
        command: u8,
        data: Vec<u8>,
    ) -> Result<Vec<u8>, String> {
        match self.call(set, command, data) {
            Ok(data) => Ok(data),
            Err(JDWPFailure::Error(code)) => Err(jdwp_error_text(code)),
            Err(JDWPFailure::Io(message)) => Err(message),
            Err(JDWPFailure::Closed) => {
                self.jdwp_closed = true;
                Err("the debuggee is gone".to_owned())
            }
        }
    }

    pub(crate) fn builder(&self) -> Builder {
        Builder::new(self.sizes)
    }

    pub(crate) fn cursor<'a>(&self, data: &'a [u8]) -> Cursor<'a> {
        Cursor::new(data, self.sizes)
    }

    // ------------------------------------------------------------------
    // JDWP connection and initialization
    // ------------------------------------------------------------------

    pub(super) fn connect_jdwp(&mut self, host: &str, port: u16) -> Result<(), String> {
        let address = format!("{host}:{port}");
        let mut stream = TcpStream::connect(&address)
            .map_err(|error| format!("cannot connect to the debuggee at {address}: {error}"))?;
        jdwp_handshake(&mut stream)
            .map_err(|error| format!("cannot connect to the debuggee at {address}: {error}"))?;
        let reader = stream
            .try_clone()
            .map_err(|error| format!("cannot share the JDWP connection: {error}"))?;
        let sender = self.incoming_sender.clone();
        std::thread::Builder::new()
            .name("arro-jls-jdwp-reader".to_owned())
            .spawn(move || jdwp_reader(reader, sender))
            .map_err(|error| format!("cannot start the JDWP reader: {error}"))?;
        self.sizes = IdSizes::default();
        self.writer = Some(JdwpWriter::new(stream, self.sizes, 1));

        // Version
        let version = self.call_string(1, 1, Vec::new())?;
        let mut cursor = Cursor::new(&version, self.sizes);
        let _description = cursor.string().map_err(|e| e.message)?;
        let _major = cursor.i32().map_err(|e| e.message)?;
        let _minor = cursor.i32().map_err(|e| e.message)?;
        let vm_version = cursor.string().map_err(|e| e.message)?;
        self.event(
            "output",
            json!({"category": "console", "output": format!("Connected to {vm_version}\n")}),
        );

        // ID sizes
        let sizes = self.call_string(1, 7, Vec::new())?;
        let mut cursor = Cursor::new(&sizes, self.sizes);
        let field = cursor.i32().map_err(|e| e.message)?.max(1) as usize;
        let method = cursor.i32().map_err(|e| e.message)?.max(1) as usize;
        let object = cursor.i32().map_err(|e| e.message)?.max(1) as usize;
        let ref_type = cursor.i32().map_err(|e| e.message)?.max(1) as usize;
        let frame = cursor.i32().map_err(|e| e.message)?.max(1) as usize;
        if [field, method, object, ref_type, frame]
            .iter()
            .any(|size| *size > 8)
        {
            return Err("the debuggee uses unsupported identifier sizes".to_owned());
        }
        self.sizes = IdSizes {
            field,
            method,
            object,
            ref_type,
            frame,
        };

        if let Some(writer) = self.writer.as_mut() {
            writer.sizes = self.sizes;
        }

        // Capabilities
        let capabilities = self.call_string(1, 17, Vec::new())?;
        let mut cursor = Cursor::new(&capabilities, self.sizes);
        let mut flags = Vec::new();
        while cursor.remaining() > 0 {
            match cursor.bool() {
                Ok(value) => flags.push(value),
                Err(_) => break,
            }
        }
        self.can_redefine = flags.get(7).copied().unwrap_or(false);
        self.can_pop_frames = flags.get(10).copied().unwrap_or(false);

        // All loaded classes. Class prepare requests are added for files that have
        // pending breakpoints, so only those classes suspend the VM.
        self.refresh_all_classes();
        Ok(())
    }

    pub(super) fn refresh_all_classes(&mut self) {
        let Ok(data) = self.call_string(1, 3, Vec::new()) else {
            return;
        };
        let mut cursor = Cursor::new(&data, self.sizes);
        let Ok(count) = cursor.i32() else {
            return;
        };
        let count = count.clamp(0, 200_000);
        for _ in 0..count {
            let Ok(tag) = cursor.u8() else { break };
            let Ok(id) = cursor.ref_type_id() else { break };
            let Ok(signature) = cursor.string() else {
                break;
            };
            let _status = cursor.i32().unwrap_or(0);
            self.remember_class(id, tag, signature);
        }
    }

    pub(crate) fn remember_class(&mut self, id: u64, tag: u8, signature: String) {
        let ids = self.class_ids.entry(signature.clone()).or_default();
        if !ids.contains(&id) {
            ids.push(id);
        }
        let entry = self.classes.entry(id).or_insert_with(|| ClassInfo {
            id,
            ..ClassInfo::default()
        });
        entry.id = id;
        entry.type_tag = tag;
        if entry.signature.is_empty() {
            entry.signature = signature.clone();
            entry.package = package_of_signature(&signature);
        }
    }

    pub(super) fn set_event_request(
        &mut self,
        event_kind: u8,
        suspend_policy: u8,
        modifiers: Vec<u8>,
    ) -> Result<i32, String> {
        let mut builder = self.builder();
        builder.u8(event_kind).u8(suspend_policy).u32(0);
        let mut data = builder.into_vec();
        let count = (modifiers.is_empty() as u32).wrapping_sub(0);
        let _ = count;
        // Build manually to place the modifier count before the modifier bytes.
        let mut builder = self.builder();
        builder.u8(event_kind).u8(suspend_policy);
        let modifier_count = count_modifiers(&modifiers);
        builder.u32(modifier_count as u32);
        data.clear();
        data.extend_from_slice(&modifiers);
        let mut full = builder.into_vec();
        full.extend_from_slice(&data);
        let reply = self.call_string(15, 1, full)?;
        let mut cursor = Cursor::new(&reply, self.sizes);
        cursor.i32().map_err(|error| error.message)
    }

    pub(super) fn clear_event_request(&mut self, event_kind: u8, request_id: i32) {
        let mut builder = self.builder();
        builder.u8(event_kind).i32(request_id);
        let _ = self.call_string(15, 2, builder.into_vec());
    }
    // ------------------------------------------------------------------
    // Type information
    // ------------------------------------------------------------------

    pub(crate) fn class_signature(&mut self, class_id: u64) -> Option<String> {
        if let Some(info) = self.classes.get(&class_id)
            && !info.signature.is_empty()
        {
            return Some(info.signature.clone());
        }
        let mut builder = self.builder();
        builder.ref_type_id(class_id);
        let reply = self.call_string(2, 1, builder.into_vec()).ok()?;
        let mut cursor = Cursor::new(&reply, self.sizes);
        let signature = cursor.string().ok()?;
        let package = package_of_signature(&signature);
        let info = self.classes.entry(class_id).or_insert_with(|| ClassInfo {
            id: class_id,
            ..ClassInfo::default()
        });
        info.signature = signature.clone();
        info.package = package;
        let ids = self.class_ids.entry(signature.clone()).or_default();
        if !ids.contains(&class_id) {
            ids.push(class_id);
        }
        Some(signature)
    }

    pub(crate) fn class_modifiers(&mut self, class_id: u64) -> Option<u32> {
        if let Some(info) = self.classes.get(&class_id)
            && let Some(mods) = info.mods
        {
            return Some(mods);
        }
        let mut builder = self.builder();
        builder.ref_type_id(class_id);
        let reply = self.call_string(2, 3, builder.into_vec()).ok()?;
        let mut cursor = Cursor::new(&reply, self.sizes);
        let mods = cursor.i32().ok()? as u32;
        if let Some(info) = self.classes.get_mut(&class_id) {
            info.mods = Some(mods);
        }
        Some(mods)
    }

    pub(crate) fn methods_of(&mut self, class_id: u64) -> Option<Vec<JdwpMethod>> {
        if let Some(info) = self.classes.get(&class_id)
            && let Some(methods) = &info.methods
        {
            return Some(methods.clone());
        }
        let mut builder = self.builder();
        builder.ref_type_id(class_id);
        let reply = self.call_string(2, 5, builder.into_vec()).ok()?;
        let mut cursor = Cursor::new(&reply, self.sizes);
        let count = cursor.i32().ok()?.clamp(0, 100_000);
        let mut methods = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let id = cursor.method_id().ok()?;
            let name = cursor.string().ok()?;
            let signature = cursor.string().ok()?;
            let mods = cursor.i32().ok()? as u32;
            let (params, return_type) = parse_method_descriptor(&signature);
            methods.push(JdwpMethod {
                id,
                name,
                signature,
                mods,
                params,
                return_type,
            });
        }
        if let Some(info) = self.classes.get_mut(&class_id) {
            info.methods = Some(methods.clone());
        }
        Some(methods)
    }

    pub(crate) fn fields_of(&mut self, class_id: u64) -> Option<Vec<JdwpField>> {
        if let Some(info) = self.classes.get(&class_id)
            && let Some(fields) = &info.fields
        {
            return Some(fields.clone());
        }
        let mut builder = self.builder();
        builder.ref_type_id(class_id);
        let reply = self.call_string(2, 4, builder.into_vec()).ok()?;
        let mut cursor = Cursor::new(&reply, self.sizes);
        let count = cursor.i32().ok()?.clamp(0, 100_000);
        let mut fields = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let id = cursor.field_id().ok()?;
            let name = cursor.string().ok()?;
            let signature = cursor.string().ok()?;
            let mods = cursor.i32().ok()? as u32;
            fields.push(JdwpField {
                id,
                name,
                signature,
                mods,
            });
        }
        if let Some(info) = self.classes.get_mut(&class_id) {
            info.fields = Some(fields.clone());
        }
        Some(fields)
    }

    pub(crate) fn superclass_of(&mut self, class_id: u64) -> Option<u64> {
        if let Some(info) = self.classes.get(&class_id)
            && let Some(superclass) = info.superclass
        {
            return superclass;
        }
        let info = self.classes.get(&class_id).cloned().unwrap_or_default();
        if info.type_tag == 2 || info.type_tag == 3 {
            if let Some(entry) = self.classes.get_mut(&class_id) {
                entry.superclass = Some(None);
            }
            return None;
        }
        let mut builder = self.builder();
        builder.ref_type_id(class_id);
        let result = self.call_string(3, 1, builder.into_vec());
        let superclass = match result {
            Ok(reply) => {
                let mut cursor = Cursor::new(&reply, self.sizes);
                cursor.ref_type_id().ok().filter(|id| *id != 0)
            }
            Err(_) => None,
        };
        if let Some(entry) = self.classes.get_mut(&class_id) {
            entry.superclass = Some(superclass);
        }
        superclass
    }

    pub(crate) fn interfaces_of(&mut self, class_id: u64) -> Vec<u64> {
        if let Some(info) = self.classes.get(&class_id)
            && let Some(interfaces) = &info.interfaces
        {
            return interfaces.clone();
        }
        let mut builder = self.builder();
        builder.ref_type_id(class_id);
        let mut interfaces = Vec::new();
        if let Ok(reply) = self.call_string(2, 10, builder.into_vec()) {
            let mut cursor = Cursor::new(&reply, self.sizes);
            if let Ok(count) = cursor.i32() {
                for _ in 0..count.clamp(0, 10_000) {
                    if let Ok(id) = cursor.ref_type_id() {
                        interfaces.push(id);
                    } else {
                        break;
                    }
                }
            }
        }
        if let Some(entry) = self.classes.get_mut(&class_id) {
            entry.interfaces = Some(interfaces.clone());
        }
        interfaces
    }

    /// All supertypes of a type (itself first), parents before children.
    pub(crate) fn type_hierarchy(&mut self, class_id: u64) -> Vec<u64> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut queue = VecDeque::new();
        queue.push_back(class_id);
        while let Some(id) = queue.pop_front() {
            if !seen.insert(id) {
                continue;
            }
            if out.len() > 256 {
                break;
            }
            out.push(id);
            if let Some(superclass) = self.superclass_of(id) {
                queue.push_back(superclass);
            }
            for interface in self.interfaces_of(id) {
                queue.push_back(interface);
            }
        }
        out
    }

    pub(crate) fn find_field_in_hierarchy(
        &mut self,
        class_id: u64,
        name: &str,
    ) -> Option<(u64, u64)> {
        for id in self.type_hierarchy(class_id) {
            if let Some(fields) = self.fields_of(id) {
                for field in fields {
                    if field.name == name && !field.is_synthetic() {
                        return Some((field.id, id));
                    }
                }
            }
        }
        None
    }

    pub(crate) fn line_table(&mut self, class_id: u64, method_id: u64) -> Option<Vec<(u64, i32)>> {
        if let Some(info) = self.classes.get(&class_id)
            && let Some(table) = info.line_tables.get(&method_id)
        {
            return Some(table.clone());
        }
        let mut builder = self.builder();
        builder.ref_type_id(class_id).method_id(method_id);
        let reply = self.call_string(6, 1, builder.into_vec()).ok()?;
        let mut cursor = Cursor::new(&reply, self.sizes);
        let _start = cursor.u64().ok()?;
        let _end = cursor.u64().ok()?;
        let count = cursor.i32().ok()?.clamp(0, 500_000);
        let mut entries = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let index = cursor.u64().ok()?;
            let line = cursor.i32().ok()?;
            entries.push((index, line));
        }
        if let Some(info) = self.classes.get_mut(&class_id) {
            info.line_tables.insert(method_id, entries.clone());
        }
        Some(entries)
    }

    pub(crate) fn line_for_index(entries: &[(u64, i32)], index: u64) -> i32 {
        let mut line = entries.first().map(|entry| entry.1).unwrap_or(0);
        for (at, entry_line) in entries {
            if *at <= index {
                line = *entry_line;
            } else {
                break;
            }
        }
        line
    }

    pub(crate) fn variable_table(
        &mut self,
        class_id: u64,
        method_id: u64,
    ) -> Option<(i32, Vec<VarEntry>)> {
        if let Some(info) = self.classes.get(&class_id)
            && let Some(table) = info.variable_tables.get(&method_id)
        {
            return table.clone();
        }
        let mut builder = self.builder();
        builder.ref_type_id(class_id).method_id(method_id);
        let reply = self.call_string(6, 2, builder.into_vec());
        let table = match reply {
            Ok(reply) => {
                let mut cursor = Cursor::new(&reply, self.sizes);
                let arg_count = cursor.i32().unwrap_or(0);
                let count = cursor.i32().unwrap_or(0).clamp(0, 200_000);
                let mut entries = Vec::with_capacity(count as usize);
                for _ in 0..count {
                    let Ok(code_index) = cursor.u64() else { break };
                    let Ok(name) = cursor.string() else { break };
                    let Ok(signature) = cursor.string() else {
                        break;
                    };
                    let Ok(length) = cursor.i32() else { break };
                    let Ok(slot) = cursor.i32() else { break };
                    entries.push(VarEntry {
                        code_index,
                        name,
                        signature,
                        length: length.max(0) as u64,
                        slot,
                    });
                }
                Some((arg_count, entries))
            }
            Err(_) => None,
        };
        if let Some(info) = self.classes.get_mut(&class_id) {
            info.variable_tables.insert(method_id, table.clone());
        }
        let table = table?;
        Some(table)
    }

    pub(crate) fn method_info(&mut self, class_id: u64, method_id: u64) -> Option<JdwpMethod> {
        self.methods_of(class_id)?
            .into_iter()
            .find(|method| method.id == method_id)
    }

    pub(crate) fn find_method_in_hierarchy(
        &mut self,
        class_id: u64,
        name: &str,
    ) -> Vec<(u64, JdwpMethod)> {
        let mut found = Vec::new();
        let mut seen = HashSet::new();
        for type_id in self.type_hierarchy(class_id) {
            if let Some(methods) = self.methods_of(type_id) {
                for method in methods {
                    if method.name == name
                        && seen.insert((method.name.clone(), method.signature.clone()))
                    {
                        found.push((type_id, method));
                    }
                }
            }
        }
        found
    }

    /// Resolves a class by its binary name (`com.example.Foo`, `Foo$Bar`). An array
    /// descriptor in brackets is not handled here.
    pub(crate) fn resolve_class(&mut self, name: &str) -> Option<u64> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return None;
        }
        let candidates = class_signature_candidates(trimmed);
        for signature in &candidates {
            if let Some(ids) = self.class_ids.get(signature)
                && let Some(id) = ids.first()
            {
                return Some(*id);
            }
        }
        for signature in &candidates {
            if let Ok(ids) = self.classes_by_signature(signature)
                && let Some(id) = ids.first()
            {
                return Some(*id);
            }
        }
        // Try to load through Class.forName, which also triggers class preparation.
        let binary = trimmed.to_owned();
        if let Some(class_id) = self.for_name_class(&binary) {
            let signature = self.class_signature(class_id)?;
            self.class_ids.entry(signature).or_default().push(class_id);
            return Some(class_id);
        }
        // A class may be resolvable by signature registered by its class prepare event.
        None
    }

    /// Resolves a type graph key (canonical dotted name, nested names with dots) to
    /// a loaded reference type.
    pub(crate) fn resolve_type_owner(&mut self, key: &str) -> Option<u64> {
        let key = key.trim();
        if key.is_empty() {
            return None;
        }
        if let Some(id) = self.resolve_class(key) {
            return Some(id);
        }
        let parts: Vec<&str> = key.split('.').collect();
        for split in (1..parts.len()).rev() {
            let mut variant = parts[..split].join(".");
            variant.push('$');
            variant.push_str(&parts[split..].join("$"));
            if let Some(id) = self.resolve_class(&variant) {
                return Some(id);
            }
        }
        None
    }

    /// Finds the method declared in `owner_id` whose erased parameter names match
    /// the static choice of the type engine.
    pub(crate) fn find_method_exact(
        &mut self,
        owner_id: u64,
        name: &str,
        erased_params: &[String],
    ) -> Option<JdwpMethod> {
        let matches =
            |method: &JdwpMethod| {
                method.name == name
                    && method.params.len() == erased_params.len()
                    && method.params.iter().zip(erased_params.iter()).all(
                        |(descriptor, expected)| {
                            crate::debug::oracle::descriptor_erased_name(descriptor) == *expected
                        },
                    )
            };
        let direct = self.methods_of(owner_id).unwrap_or_default();
        let mut found: Vec<JdwpMethod> = direct.into_iter().filter(|m| matches(m)).collect();
        if found.is_empty() {
            found = self
                .find_method_in_hierarchy(owner_id, name)
                .into_iter()
                .map(|(_, method)| method)
                .filter(|m| matches(m))
                .collect();
        }
        // Prefer the real method over a compiler-generated bridge.
        found.sort_by_key(|method| {
            let bridge = method.mods & 0x0040 != 0;
            let synthetic = method.mods & 0x1000 != 0;
            (bridge, synthetic)
        });
        found.into_iter().next()
    }

    /// Finds a constructor in `owner_id` whose erased parameter names match.
    pub(crate) fn find_constructor_exact(
        &mut self,
        owner_id: u64,
        erased_params: &[String],
    ) -> Option<JdwpMethod> {
        self.find_method_exact(owner_id, "<init>", erased_params)
    }

    pub(crate) fn classes_by_signature(&mut self, signature: &str) -> Result<Vec<u64>, String> {
        let mut builder = self.builder();
        builder.string(signature);
        let reply = self.call_string(1, 2, builder.into_vec())?;
        let mut cursor = Cursor::new(&reply, self.sizes);
        let count = cursor.i32().map_err(|error| error.message)?.clamp(0, 1000);
        let mut ids = Vec::new();
        for _ in 0..count {
            let tag = cursor.u8().map_err(|error| error.message)?;
            let id = cursor.ref_type_id().map_err(|error| error.message)?;
            let _status = cursor.i32().unwrap_or(0);
            self.remember_class(id, tag, signature.to_owned());
            ids.push(id);
        }
        Ok(ids)
    }

    pub(crate) fn for_name_class(&mut self, binary_name: &str) -> Option<u64> {
        let thread_id = self.active_thread()?;
        let class_class = self
            .resolve_loaded_class_by_signature("Ljava/lang/Class;")
            .or_else(|| {
                let mut builder = self.builder();
                builder.string("Ljava/lang/Class;");
                let reply = self.call_string(1, 2, builder.into_vec()).ok()?;
                let mut cursor = Cursor::new(&reply, self.sizes);
                let _count = cursor.i32().ok()?;
                let tag = cursor.u8().ok()?;
                let id = cursor.ref_type_id().ok()?;
                let _status = cursor.i32().ok()?;
                self.remember_class(id, tag, "Ljava/lang/Class;".to_owned());
                Some(id)
            })?;
        let method = self
            .find_method_in_hierarchy(class_class, "forName")
            .into_iter()
            .find(|(_, method)| {
                method.is_static()
                    && method.params.len() == 1
                    && method.params[0] == "Ljava/lang/String;"
            })
            .map(|(_, method)| method)?;
        let binary = if binary_name.starts_with('[') {
            binary_name.replace('/', ".")
        } else {
            binary_name.to_owned()
        };
        let string_obj = self.create_string(&binary).ok()?;
        let (_, exception) = self
            .invoke_raw(
                InvokeTarget::Class {
                    class_id: class_class,
                    tag: self.class_tag(class_class),
                },
                thread_id,
                method.id,
                vec![(
                    "Ljava/lang/String;",
                    JValue::Obj {
                        tag: b'L',
                        id: string_obj,
                    },
                )],
                EVAL_CALL_TIMEOUT,
            )
            .ok()?;
        if !matches!(exception, JValue::Null | JValue::Void) {
            return None;
        }
        self.refresh_all_classes();
        for candidate in class_signature_candidates(&binary) {
            if let Some(id) = self
                .class_ids
                .get(&candidate)
                .and_then(|ids| ids.first().copied())
            {
                return Some(id);
            }
        }
        if binary.starts_with('[') {
            let signature = binary.replace('.', "/");
            if let Some(id) = self
                .class_ids
                .get(&signature)
                .and_then(|ids| ids.first().copied())
            {
                return Some(id);
            }
        }
        None
    }

    pub(crate) fn object_type(&mut self, object_id: u64) -> Option<(u8, u64)> {
        if let Some(found) = self.object_types.get(&object_id) {
            return Some(*found);
        }
        let mut builder = self.builder();
        builder.object_id(object_id);
        let reply = self.call_string(9, 1, builder.into_vec()).ok()?;
        let mut cursor = Cursor::new(&reply, self.sizes);
        let tag = cursor.u8().ok()?;
        let type_id = cursor.ref_type_id().ok()?;
        self.object_types.insert(object_id, (tag, type_id));
        Some((tag, type_id))
    }

    pub(crate) fn object_signature(&mut self, object_id: u64) -> Option<String> {
        let (_, type_id) = self.object_type(object_id)?;
        self.class_signature(type_id)
    }

    pub(crate) fn create_string(&mut self, text: &str) -> Result<u64, String> {
        let mut builder = self.builder();
        builder.string(text);
        let reply = self.call_string(1, 11, builder.into_vec())?;
        let mut cursor = Cursor::new(&reply, self.sizes);
        cursor.object_id().map_err(|error| error.message)
    }

    pub(crate) fn read_string(&mut self, object_id: u64) -> Result<String, String> {
        let mut builder = self.builder();
        builder.object_id(object_id);
        let reply = self.call_string(10, 1, builder.into_vec())?;
        let mut cursor = Cursor::new(&reply, self.sizes);
        cursor.string().map_err(|error| error.message)
    }

    pub(crate) fn get_object_fields(
        &mut self,
        object_id: u64,
        field_ids: &[u64],
    ) -> Result<Vec<JValue>, String> {
        if field_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut builder = self.builder();
        builder.object_id(object_id).u32(field_ids.len() as u32);
        for field_id in field_ids {
            builder.field_id(*field_id);
        }
        let reply = self.call_string(9, 2, builder.into_vec())?;
        let mut cursor = Cursor::new(&reply, self.sizes);
        let count = cursor
            .i32()
            .map_err(|error| error.message)?
            .clamp(0, 100_000);
        let mut values = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let loaded = cursor.tagged_value().map_err(|error| error.message)?;
            values.push(loaded);
        }
        Ok(values)
    }

    pub(crate) fn get_static_fields(
        &mut self,
        class_id: u64,
        field_ids: &[u64],
    ) -> Result<Vec<JValue>, String> {
        if field_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut builder = self.builder();
        builder.ref_type_id(class_id).u32(field_ids.len() as u32);
        for field_id in field_ids {
            builder.field_id(*field_id);
        }
        let reply = self.call_string(2, 6, builder.into_vec())?;
        let mut cursor = Cursor::new(&reply, self.sizes);
        let count = cursor
            .i32()
            .map_err(|error| error.message)?
            .clamp(0, 100_000);
        let mut values = Vec::with_capacity(count as usize);
        for _ in 0..count {
            values.push(cursor.tagged_value().map_err(|error| error.message)?);
        }
        Ok(values)
    }

    pub(crate) fn set_static_field(
        &mut self,
        class_id: u64,
        field_id: u64,
        value: &JValue,
        tag: u8,
    ) -> Result<(), String> {
        let mut builder = self.builder();
        builder
            .ref_type_id(class_id)
            .u32(1)
            .field_id(field_id)
            .untagged(tag, value)
            .map_err(|error| error.message)?;
        self.call_string(3, 2, builder.into_vec()).map(|_| ())
    }

    pub(crate) fn set_object_field(
        &mut self,
        object_id: u64,
        field_id: u64,
        value: &JValue,
        tag: u8,
    ) -> Result<(), String> {
        let mut builder = self.builder();
        builder
            .object_id(object_id)
            .u32(1)
            .field_id(field_id)
            .untagged(tag, value)
            .map_err(|error| error.message)?;
        self.call_string(9, 3, builder.into_vec()).map(|_| ())
    }

    pub(crate) fn array_length(&mut self, array_id: u64) -> Result<i32, String> {
        let mut builder = self.builder();
        builder.object_id(array_id);
        let reply = self.call_string(13, 1, builder.into_vec())?;
        let mut cursor = Cursor::new(&reply, self.sizes);
        cursor.i32().map_err(|error| error.message)
    }

    pub(crate) fn array_get(
        &mut self,
        array_id: u64,
        start: i32,
        count: i32,
    ) -> Result<Vec<JValue>, String> {
        if count <= 0 {
            return Ok(Vec::new());
        }
        let mut builder = self.builder();
        builder.object_id(array_id).i32(start).i32(count);
        let reply = self.call_string(13, 2, builder.into_vec())?;
        let mut cursor = Cursor::new(&reply, self.sizes);
        let type_key = cursor.u8().map_err(|error| error.message)?;
        let length = cursor
            .i32()
            .map_err(|error| error.message)?
            .clamp(0, 200_000) as usize;
        let mut values = Vec::with_capacity(length);
        let object_element = !matches!(
            type_key,
            b'B' | b'C' | b'D' | b'F' | b'I' | b'J' | b'S' | b'Z'
        );
        for _ in 0..length {
            let tag = if object_element {
                cursor.u8().map_err(|error| error.message)?
            } else {
                type_key
            };
            values.push(cursor.value(tag).map_err(|error| error.message)?);
        }
        Ok(values)
    }

    pub(crate) fn array_set(
        &mut self,
        array_id: u64,
        index: i32,
        value: &JValue,
        tag: u8,
    ) -> Result<(), String> {
        let mut builder = self.builder();
        builder.object_id(array_id).i32(index).i32(1);
        builder
            .untagged(tag, value)
            .map_err(|error| error.message)?;
        self.call_string(13, 3, builder.into_vec()).map(|_| ())
    }

    pub(crate) fn array_set_bytes(&mut self, array_id: u64, bytes: &[u8]) -> Result<(), String> {
        if bytes.is_empty() {
            return Ok(());
        }
        let mut builder = self.builder();
        builder
            .object_id(array_id)
            .i32(0)
            .i32(bytes.len() as i32)
            .bytes(bytes);
        self.call_string(13, 3, builder.into_vec()).map(|_| ())
    }

    pub(crate) fn active_thread(&mut self) -> Option<u64> {
        if let Some(thread) = self.current_thread {
            return Some(thread);
        }
        if let Some(frame) = self
            .selected_frame
            .and_then(|id| self.frames.get(&id))
            .cloned()
        {
            return Some(frame.thread_id);
        }
        self.fetch_threads().first().copied()
    }

    pub(crate) fn fetch_threads(&mut self) -> Vec<u64> {
        let Ok(reply) = self.call_string(1, 4, Vec::new()) else {
            return self.thread_order.clone();
        };
        let mut cursor = Cursor::new(&reply, self.sizes);
        let Ok(count) = cursor.i32() else {
            return self.thread_order.clone();
        };
        let mut ids = Vec::new();
        for _ in 0..count.clamp(0, 100_000) {
            if let Ok(id) = cursor.object_id() {
                ids.push(id);
            } else {
                break;
            }
        }
        for id in &ids {
            if !self.threads.contains_key(id) {
                let name = self
                    .thread_name(*id)
                    .unwrap_or_else(|| format!("Thread-{}", id));
                self.threads.insert(*id, name);
            }
        }
        self.thread_order = ids.clone();

        ids
    }

    pub(super) fn thread_name(&mut self, thread_id: u64) -> Option<String> {
        let mut builder = self.builder();
        builder.object_id(thread_id);
        let reply = self.call_string(11, 1, builder.into_vec()).ok()?;
        let mut cursor = Cursor::new(&reply, self.sizes);
        cursor.string().ok()
    }

    /// Re-reads the JDWP frame id of a suspended frame. Invoking a method resumes the
    /// thread internally and the VM may hand out new frame ids afterwards.
    pub(crate) fn ensure_frame_current(&mut self, frame: &mut FrameRef) {
        if self.frames_dirty {
            self.refresh_frame_id(frame);
        }
    }

    pub(crate) fn read_frame_values(
        &mut self,
        frame: &FrameRef,
        slots: &[(i32, String)],
    ) -> Result<HashMap<i32, JValue>, String> {
        if slots.is_empty() {
            return Ok(HashMap::new());
        }
        let mut builder = self.builder();
        builder
            .object_id(frame.thread_id)
            .frame_id(frame.frame_id)
            .u32(slots.len() as u32);
        for (slot, signature) in slots {
            builder.i32(*slot).u8(descriptor_tag(signature));
        }
        let reply = self.call_string(16, 1, builder.into_vec())?;
        let mut cursor = Cursor::new(&reply, self.sizes);
        let count = cursor.i32().map_err(|error| error.message)?.max(0) as usize;
        let mut values = HashMap::new();
        for index in 0..count {
            let value = cursor.tagged_value().map_err(|error| error.message)?;
            if let Some((slot, _)) = slots.get(index) {
                values.insert(*slot, value);
            }
        }
        Ok(values)
    }

    pub(crate) fn refresh_frame_id(&mut self, frame: &mut FrameRef) -> bool {
        self.frames_dirty = false;
        let mut builder = self.builder();
        builder.object_id(frame.thread_id).i32(frame.depth).i32(1);
        let Ok(reply) = self.call_string(11, 6, builder.into_vec()) else {
            return false;
        };
        let mut cursor = Cursor::new(&reply, self.sizes);
        let Ok(count) = cursor.i32() else {
            return false;
        };
        if count < 1 {
            return false;
        }
        let Ok(new_id) = cursor.frame_id() else {
            return false;
        };
        let Ok(location) = cursor.location() else {
            return false;
        };
        if location.class_id != frame.class_id || location.method_id != frame.method_id {
            return false;
        }
        frame.frame_id = new_id;
        frame.index = location.index;
        if let Some(entry) = self.frames.get_mut(&frame.dap_id) {
            entry.frame_id = new_id;
            entry.index = location.index;
        }
        true
    }

    pub(crate) fn fetch_top_frame(&mut self, thread_id: u64) -> Option<FrameRef> {
        let mut builder = self.builder();
        builder.object_id(thread_id).i32(0).i32(1);
        let reply = self.call_string(11, 6, builder.into_vec()).ok()?;
        self.frames_dirty = false;
        let mut cursor = Cursor::new(&reply, self.sizes);
        let count = cursor.i32().ok()?;
        if count < 1 {
            return None;
        }
        let frame_id = cursor.frame_id().ok()?;
        let location = cursor.location().ok()?;
        let start = 0i32;
        let key = (thread_id, frame_id);
        let dap_id = if let Some(existing) = self.frames_by_key.get(&key) {
            *existing
        } else {
            let id = self.next_frame_id;
            self.next_frame_id += 1;
            self.frames_by_key.insert(key, id);
            id
        };
        let method = self.method_info(location.class_id, location.method_id);
        let (method_name, is_static) = method
            .as_ref()
            .map(|method| (method.name.clone(), method.is_static()))
            .unwrap_or_else(|| ("<unknown>".to_owned(), false));
        let class_sig = self
            .class_signature(location.class_id)
            .unwrap_or_else(|| "L?;".to_owned());
        let class_name = class_name_of_signature(&class_sig);
        let line = self
            .line_table(location.class_id, location.method_id)
            .map(|entries| Self::line_for_index(&entries, location.index))
            .unwrap_or(0);
        let source = if class_sig.starts_with('[') {
            None
        } else {
            self.source_for_class(location.class_id)
        };
        let mut source_ref = None;
        if source.is_none() && !class_sig.starts_with('[') {
            let has_source_file = self
                .class_source_info(location.class_id)
                .is_some_and(|(_, source_file, _, _)| !source_file.is_empty());
            if has_source_file {
                source_ref = self.ensure_class_outline(location.class_id);
            }
        }
        let frame = FrameRef {
            dap_id,
            thread_id,
            frame_id,
            depth: start,
            class_id: location.class_id,
            method_id: location.method_id,
            index: location.index,
            line,
            method_name,
            class_name,
            source,
            source_ref,
            is_static,
        };
        self.frames.insert(dap_id, frame.clone());
        Some(frame)
    }

    pub(crate) fn fetch_frames(
        &mut self,
        thread_id: u64,
        start: i32,
        levels: i32,
    ) -> Result<Vec<FrameRef>, String> {
        // JDWP rejects a length beyond the actual frame count, so clamp it first.
        let total = {
            let mut builder = self.builder();
            builder.object_id(thread_id);
            match self.call_string(11, 7, builder.into_vec()) {
                Ok(reply) => {
                    let mut cursor = Cursor::new(&reply, self.sizes);
                    cursor.i32().unwrap_or(0).max(0)
                }
                Err(_) => 0,
            }
        };
        if start < 0 || start >= total {
            return Ok(Vec::new());
        }
        let length = if levels <= 0 {
            -1
        } else {
            levels.min(total - start)
        };
        let mut builder = self.builder();
        builder.object_id(thread_id).i32(start).i32(length);
        let reply = self.call_string(11, 6, builder.into_vec())?;
        self.frames_dirty = false;
        let mut cursor = Cursor::new(&reply, self.sizes);
        let count = cursor
            .i32()
            .map_err(|error| error.message)?
            .clamp(0, 100_000);
        let mut out = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let frame_id = cursor.frame_id().map_err(|error| error.message)?;
            let location = cursor.location().map_err(|error| error.message)?;
            let key = (thread_id, frame_id);
            let dap_id = if let Some(existing) = self.frames_by_key.get(&key) {
                *existing
            } else {
                let id = self.next_frame_id;
                self.next_frame_id += 1;
                self.frames_by_key.insert(key, id);
                id
            };
            let method = self.method_info(location.class_id, location.method_id);
            let (method_name, is_static) = method
                .as_ref()
                .map(|method| (method.name.clone(), method.is_static()))
                .unwrap_or_else(|| ("<unknown>".to_owned(), false));
            let class_sig = self
                .class_signature(location.class_id)
                .unwrap_or_else(|| "L?;".to_owned());
            let class_name = class_name_of_signature(&class_sig);
            let line = self
                .line_table(location.class_id, location.method_id)
                .map(|entries| Self::line_for_index(&entries, location.index))
                .unwrap_or(0);
            let source = if class_sig.starts_with('[') {
                None
            } else {
                self.source_for_class(location.class_id)
            };
            let mut source_ref = None;
            if source.is_none() && !class_sig.starts_with('[') {
                let has_source_file = self
                    .class_source_info(location.class_id)
                    .is_some_and(|(_, source_file, _, _)| !source_file.is_empty());
                if has_source_file {
                    source_ref = self.ensure_class_outline(location.class_id);
                }
            }
            let frame = FrameRef {
                dap_id,
                thread_id,
                frame_id,
                depth: start + out.len() as i32,
                class_id: location.class_id,
                method_id: location.method_id,
                index: location.index,
                line,
                method_name,
                class_name,
                source,
                source_ref,
                is_static,
            };
            self.frames.insert(dap_id, frame.clone());
            out.push(frame);
        }
        Ok(out)
    }

    // ------------------------------------------------------------------
    // JDWP invocation
    // ------------------------------------------------------------------

    pub(crate) fn invoke_raw(
        &mut self,
        target: InvokeTarget,
        thread_id: u64,
        method_id: u64,
        args: Vec<(&str, JValue)>,
        timeout: Duration,
    ) -> Result<(JValue, JValue), String> {
        let mut builder = self.builder();
        match target {
            InvokeTarget::Object {
                object_id,
                class_id,
            } => {
                builder
                    .object_id(object_id)
                    .object_id(thread_id)
                    .ref_type_id(class_id)
                    .method_id(method_id)
                    .u32(args.len() as u32);
            }
            InvokeTarget::Class { class_id, .. } => {
                builder
                    .ref_type_id(class_id)
                    .object_id(thread_id)
                    .method_id(method_id)
                    .u32(args.len() as u32);
            }
        }
        for (descriptor, value) in &args {
            let tag = descriptor_tag(descriptor);
            let converted = coerce_for_send(tag, value)
                .ok_or_else(|| "an argument has the wrong type for the method".to_owned())?;
            builder.value(&converted);
        }
        builder.u32(1); // INVOKE_SINGLE_THREADED
        let data = builder.into_vec();
        let (set, command) = match target {
            InvokeTarget::Object { .. } => (9u8, 6u8),
            InvokeTarget::Class { tag, .. } => {
                if tag == 2 {
                    (5, 1)
                } else {
                    (3, 3)
                }
            }
        };
        self.frames_dirty = true;
        let reply = match self.call_timeout(set, command, data, timeout) {
            Ok(reply) => reply,
            Err(JDWPFailure::Error(code)) => {
                return Err(format!(
                    "the debuggee refused the call: {}",
                    jdwp_error_text(code)
                ));
            }
            Err(JDWPFailure::Io(message)) => {
                if self.writer.is_some() && !self.jdwp_closed {
                    let _ = self.call_string(1, 9, Vec::new());
                    self.vm_suspended = false;
                }
                return Err(format!("the method call did not finish: {message}"));
            }
            Err(JDWPFailure::Closed) => {
                self.jdwp_closed = true;
                return Err("the debuggee is gone".to_owned());
            }
        };
        let mut cursor = Cursor::new(&reply, self.sizes);
        let return_value = cursor
            .tagged_value()
            .map_err(|error| format!("bad call reply: {}", error.message))?;
        let exception = cursor
            .tagged_value()
            .map_err(|error| format!("bad call reply: {}", error.message))?;
        Ok((return_value, exception))
    }

    pub(crate) fn invoke_raw_with_timeout(
        &mut self,
        target: InvokeTarget,
        thread_id: u64,
        method_id: u64,
        args: Vec<(&str, JValue)>,
        timeout: Duration,
    ) -> Result<(JValue, JValue), String> {
        self.invoke_raw(target, thread_id, method_id, args, timeout)
    }

    pub(crate) fn new_instance_raw(
        &mut self,
        class_id: u64,
        thread_id: u64,
        constructor_id: u64,
        args: Vec<(&str, JValue)>,
        timeout: Duration,
    ) -> Result<(JValue, JValue), String> {
        let mut builder = self.builder();
        builder
            .ref_type_id(class_id)
            .object_id(thread_id)
            .method_id(constructor_id)
            .u32(args.len() as u32);
        for (descriptor, value) in &args {
            let tag = descriptor_tag(descriptor);
            let converted = coerce_for_send(tag, value)
                .ok_or_else(|| "an argument has the wrong type for the constructor".to_owned())?;
            builder.value(&converted);
        }
        builder.u32(1);
        self.frames_dirty = true;
        let reply = match self.call_timeout(3, 4, builder.into_vec(), timeout) {
            Ok(reply) => reply,
            Err(JDWPFailure::Error(code)) => {
                return Err(format!(
                    "the debuggee refused the constructor: {}",
                    jdwp_error_text(code)
                ));
            }
            Err(JDWPFailure::Io(message)) => {
                return Err(format!("the constructor call did not finish: {message}"));
            }
            Err(JDWPFailure::Closed) => {
                self.jdwp_closed = true;
                return Err("the debuggee is gone".to_owned());
            }
        };
        let mut cursor = Cursor::new(&reply, self.sizes);
        let new_object = cursor
            .tagged_value()
            .map_err(|error| format!("bad constructor reply: {}", error.message))?;
        let exception = cursor
            .tagged_value()
            .map_err(|error| format!("bad constructor reply: {}", error.message))?;
        Ok((new_object, exception))
    }

    pub(crate) fn new_instance_raw_with_timeout(
        &mut self,
        class_id: u64,
        thread_id: u64,
        constructor_id: u64,
        args: Vec<(&str, JValue)>,
        timeout: Duration,
    ) -> Result<(JValue, JValue), String> {
        self.new_instance_raw(class_id, thread_id, constructor_id, args, timeout)
    }

    pub(crate) fn new_array_raw(&mut self, array_type_id: u64, length: i32) -> Option<JValue> {
        let mut builder = self.builder();
        builder.ref_type_id(array_type_id).i32(length);
        let reply = self.call_string(4, 1, builder.into_vec()).ok()?;
        let mut cursor = Cursor::new(&reply, self.sizes);
        cursor.tagged_value().ok()
    }

    pub(crate) fn class_tag(&self, class_id: u64) -> u8 {
        self.classes
            .get(&class_id)
            .map(|info| info.type_tag)
            .unwrap_or(1)
    }

    pub(crate) fn invoke_object_named_raw(
        &mut self,
        thread_id: u64,
        object_id: u64,
        name: &str,
        args: Vec<(&str, JValue)>,
        timeout: Duration,
    ) -> Result<JValue, String> {
        let (_, type_id) = self
            .object_type(object_id)
            .ok_or_else(|| "the object type is unknown".to_owned())?;
        let candidates = self.find_method_in_hierarchy(type_id, name);
        let mut chosen = None;
        for (owner, method) in &candidates {
            if method.params.len() == args.len() {
                chosen = Some((*owner, method.clone()));
                break;
            }
        }
        let (owner, method) = chosen.ok_or_else(|| format!("method '{name}' not found"))?;
        match self.invoke_raw(
            InvokeTarget::Object {
                object_id,
                class_id: owner,
            },
            thread_id,
            method.id,
            args,
            timeout,
        ) {
            Ok((value, exception)) => {
                if !matches!(exception, JValue::Null | JValue::Void) {
                    let text = self.exception_text(exception.object_id().unwrap_or(0));
                    return Err(text);
                }
                Ok(value)
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) fn exception_text(&mut self, exception_id: u64) -> String {
        if exception_id == 0 {
            return "exception".to_owned();
        }
        let signature = self.object_signature(exception_id).unwrap_or_default();
        let class_name = if signature.is_empty() {
            "java.lang.Throwable".to_owned()
        } else {
            class_name_of_signature(&signature)
        };
        let message = self
            .exception_message(exception_id)
            .filter(|message| !message.is_empty());
        match message {
            Some(message) => format!("{class_name}: {message}"),
            None => class_name,
        }
    }

    pub(super) fn exception_message(&mut self, exception_id: u64) -> Option<String> {
        let (_, type_id) = self.object_type(exception_id)?;
        let (field_id, _) = self.find_field_in_hierarchy(type_id, "detailMessage")?;
        let values = self.get_object_fields(exception_id, &[field_id]).ok()?;
        let value = values.first()?;
        let string_id = value.object_id()?;
        self.read_string(string_id).ok()
    }

    pub(crate) fn is_assignable_signature(
        &mut self,
        source: &str,
        target: &str,
    ) -> Result<bool, String> {
        if source == target {
            return Ok(true);
        }
        if target == "Ljava/lang/Object;" {
            return Ok(true);
        }
        if source.starts_with('[') {
            if target == "Ljava/lang/Cloneable;" || target == "Ljava/io/Serializable;" {
                return Ok(true);
            }
            if target.starts_with('[') {
                let src = &source[1..];
                let dst = &target[1..];
                if src.starts_with('[') && dst.starts_with('[') {
                    return self.is_assignable_signature(src, dst);
                }
                if dst == "Ljava/lang/Object;"
                    || dst == "Ljava/lang/Cloneable;"
                    || dst == "Ljava/io/Serializable;"
                {
                    return Ok(true);
                }
                if src.starts_with('L') && dst.starts_with('L') {
                    return self.is_assignable_signature(src, dst);
                }
                return Ok(false);
            }
            return Ok(false);
        }
        if target.starts_with('[') {
            return Ok(false);
        }
        let Some(source_id) = self.resolve_loaded_class_by_signature(source) else {
            return Ok(false);
        };
        for id in self.type_hierarchy(source_id) {
            if let Some(signature) = self.class_signature(id) {
                if signature == target {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    pub(crate) fn resolve_loaded_class_by_signature(&self, signature: &str) -> Option<u64> {
        self.class_ids
            .get(signature)
            .and_then(|ids| ids.first().copied())
    }
}
