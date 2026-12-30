//! Minimal Java class-file parser used to index external jars/jmods without
//! a JVM. It extracts the public/protected type, field and method signatures,
//! including generic `Signature` attributes when present.
#![allow(
    clippy::type_complexity,
    clippy::collapsible_if,
    clippy::if_same_then_else,
    clippy::collapsible_str_replace
)]

use std::collections::HashMap;

use crate::builtins::BuiltinType;
use crate::java::SymbolKind;
use crate::model::MemberType;

const ACC_PUBLIC: u16 = 0x0001;
const ACC_PROTECTED: u16 = 0x0004;
const ACC_STATIC: u16 = 0x0008;
const ACC_FINAL: u16 = 0x0010;
const ACC_PRIVATE: u16 = 0x0002;
const ACC_ABSTRACT: u16 = 0x0400;
const ACC_BRIDGE: u16 = 0x0040;
const ACC_VARARGS: u16 = 0x0080;
const ACC_INTERFACE: u16 = 0x0200;
const ACC_SYNTHETIC: u16 = 0x1000;
const ACC_ANNOTATION: u16 = 0x2000;
const ACC_ENUM: u16 = 0x4000;

#[derive(Clone, Debug)]
enum CpEntry {
    Utf8(String),
    Class(u16),
    Other,
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn read_u1(&mut self) -> Option<u8> {
        let value = *self.data.get(self.pos)?;
        self.pos += 1;
        Some(value)
    }

    fn read_u2(&mut self) -> Option<u16> {
        let bytes = self.read_bytes(2)?;
        Some(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn read_u4(&mut self) -> Option<u32> {
        let bytes = self.read_bytes(4)?;
        Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn read_bytes(&mut self, len: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(len)?;
        if end > self.data.len() {
            return None;
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Some(slice)
    }
}

fn cp_utf8(cp: &[CpEntry], index: u16) -> Option<String> {
    match cp.get(index as usize)? {
        CpEntry::Utf8(text) => Some(text.clone()),
        _ => None,
    }
}

fn cp_class(cp: &[CpEntry], index: u16) -> Option<String> {
    match cp.get(index as usize)? {
        CpEntry::Class(name_index) => cp_utf8(cp, *name_index),
        _ => None,
    }
}

fn parse_constant_pool(reader: &mut Reader, count: u16) -> Option<Vec<CpEntry>> {
    let mut pool = vec![CpEntry::Other; count as usize];
    let mut index = 1usize;
    while index < count as usize {
        let tag = reader.read_u1()?;
        let entry = match tag {
            1 => {
                let len = reader.read_u2()? as usize;
                let bytes = reader.read_bytes(len)?;
                CpEntry::Utf8(String::from_utf8_lossy(bytes).into_owned())
            }
            7 => CpEntry::Class(reader.read_u2()?),
            3 | 4 => {
                reader.read_bytes(4)?;
                CpEntry::Other
            }
            5 | 6 => {
                reader.read_bytes(8)?;
                pool[index] = CpEntry::Other;
                index += 1;
                CpEntry::Other
            }
            8 | 16 | 19 | 20 => {
                reader.read_u2()?;
                CpEntry::Other
            }
            9 | 10 | 11 | 12 | 17 | 18 => {
                reader.read_u2()?;
                reader.read_u2()?;
                CpEntry::Other
            }
            15 => {
                reader.read_u1()?;
                reader.read_u2()?;
                CpEntry::Other
            }
            _ => return None,
        };
        if index < pool.len() {
            pool[index] = entry;
        }
        index += 1;
    }
    Some(pool)
}

fn u2_at(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice = bytes.get(offset..offset + 2)?;
    Some(u16::from_be_bytes([slice[0], slice[1]]))
}

fn split_internal_name(internal: &str) -> (String, String) {
    let last = internal.rsplit('/').next().unwrap_or(internal);
    let simple = last.rsplit('$').next().unwrap_or(last).to_owned();
    let package = internal
        .rsplit_once('/')
        .map(|(package, _)| package.replace('/', "."))
        .unwrap_or_default();
    (package, simple)
}

fn internal_to_display(internal: &str) -> String {
    let last = internal.rsplit('/').next().unwrap_or(internal);
    last.replace('$', ".")
}

fn primitive_display(ch: char) -> Option<&'static str> {
    Some(match ch {
        'B' => "byte",
        'C' => "char",
        'D' => "double",
        'F' => "float",
        'I' => "int",
        'J' => "long",
        'S' => "short",
        'Z' => "boolean",
        'V' => "void",
        _ => return None,
    })
}

fn internal_to_qualified(internal: &str) -> String {
    internal.replace('/', ".").replace('$', ".")
}

fn descriptor_type_with(descriptor: &str, pos: &mut usize, qualified: bool) -> Option<String> {
    let ch = descriptor.get(*pos..)?.chars().next()?;
    if let Some(display) = primitive_display(ch) {
        *pos += ch.len_utf8();
        return Some(display.to_owned());
    }
    match ch {
        '[' => {
            *pos += ch.len_utf8();
            let inner = descriptor_type_with(descriptor, pos, qualified)?;
            Some(format!("{inner}[]"))
        }
        'L' => {
            let start = *pos + ch.len_utf8();
            let rest = descriptor.get(start..)?;
            let end = rest.find(';')?;
            let internal = rest.get(..end)?;
            *pos = start + end + 1;
            if qualified {
                Some(internal_to_qualified(internal))
            } else {
                Some(internal_to_display(internal))
            }
        }
        _ => None,
    }
}

fn descriptor_type(descriptor: &str, pos: &mut usize) -> Option<String> {
    descriptor_type_with(descriptor, pos, false)
}

fn descriptor_method_with(descriptor: &str, qualified: bool) -> Option<(Vec<String>, String)> {
    if !descriptor.starts_with('(') {
        return None;
    }
    let mut pos = 1usize;
    let bytes = descriptor.as_bytes();
    let mut params = Vec::new();
    while pos < bytes.len() && bytes[pos] != b')' {
        params.push(descriptor_type_with(descriptor, &mut pos, qualified)?);
    }
    if pos >= bytes.len() {
        return None;
    }
    pos += 1;
    let return_type = descriptor_type_with(descriptor, &mut pos, qualified)?;
    Some((params, return_type))
}

fn descriptor_method(descriptor: &str) -> Option<(Vec<String>, String)> {
    descriptor_method_with(descriptor, false)
}

enum GenericType {
    Display(String),
}

struct SignatureParser<'a> {
    text: &'a str,
    pos: usize,
    qualified: bool,
}

impl<'a> SignatureParser<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            pos: 0,
            qualified: false,
        }
    }

    fn new_qualified(text: &'a str) -> Self {
        Self {
            text,
            pos: 0,
            qualified: true,
        }
    }

    fn internal_type(&self, internal: &str) -> String {
        if self.qualified {
            internal_to_qualified(internal)
        } else {
            internal_to_display(internal)
        }
    }

    fn peek(&self) -> Option<char> {
        self.text[self.pos..].chars().next()
    }

    fn next(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn eat(&mut self, expected: char) -> bool {
        if self.peek() == Some(expected) {
            self.pos += expected.len_utf8();
            true
        } else {
            false
        }
    }

    fn identifier(&mut self) -> String {
        let start = self.pos;
        while let Some(ch) = self.peek() {
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '$') {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
        self.text[start..self.pos].to_owned()
    }

    fn type_parameters(&mut self) -> Option<(Vec<String>, Vec<Vec<String>>)> {
        let mut names = Vec::new();
        let mut all_bounds = Vec::new();
        if self.peek() != Some('<') {
            return Some((names, all_bounds));
        }
        self.next()?;
        while self.peek().is_some() && self.peek() != Some('>') {
            let name = self.identifier();
            if name.is_empty() {
                return None;
            }
            names.push(name);
            if !self.eat(':') {
                return None;
            }
            let mut bounds = Vec::new();
            if self.peek() != Some(':') && self.peek() != Some('>') {
                if let Some(GenericType::Display(bound)) = self.reference_type() {
                    bounds.push(bound);
                }
            }
            while self.eat(':') {
                if let Some(GenericType::Display(bound)) = self.reference_type() {
                    bounds.push(bound);
                }
            }
            all_bounds.push(bounds);
        }
        if !self.eat('>') {
            return None;
        }
        Some((names, all_bounds))
    }

    fn type_signature(&mut self) -> Option<GenericType> {
        let ch = self.peek()?;
        if ch == '[' {
            self.next();
            let GenericType::Display(inner) = self.type_signature()?;
            return Some(GenericType::Display(format!("{inner}[]")));
        }
        if let Some(primitive) = primitive_display(ch) {
            self.next();
            return Some(GenericType::Display(primitive.to_owned()));
        }
        match ch {
            'T' => {
                self.next();
                let name = self.identifier();
                if name.is_empty() || !self.eat(';') {
                    return None;
                }
                Some(GenericType::Display(name))
            }
            'L' => self.class_type(),
            _ => None,
        }
    }

    fn reference_type(&mut self) -> Option<GenericType> {
        self.type_signature()
    }

    fn class_type(&mut self) -> Option<GenericType> {
        if !self.eat('L') {
            return None;
        }
        let start = self.pos;
        while let Some(ch) = self.peek() {
            if matches!(ch, ';' | '<' | '.') {
                break;
            }
            self.pos += ch.len_utf8();
        }
        let mut display = self.internal_type(&self.text[start..self.pos]);
        loop {
            if self.peek() == Some('<') {
                display.push_str(&self.type_arguments()?);
            }
            if self.peek() == Some('.') {
                self.next();
                let start = self.pos;
                while let Some(ch) = self.peek() {
                    if matches!(ch, ';' | '<' | '.') {
                        break;
                    }
                    self.pos += ch.len_utf8();
                }
                display.push('.');
                let segment = &self.text[start..self.pos];
                display.push_str(&if self.qualified {
                    segment.replace('$', ".")
                } else {
                    segment.to_owned()
                });
                continue;
            }
            break;
        }
        if !self.eat(';') {
            return None;
        }
        Some(GenericType::Display(display))
    }

    fn type_arguments(&mut self) -> Option<String> {
        if !self.eat('<') {
            return None;
        }
        let mut args = Vec::new();
        loop {
            match self.peek()? {
                '>' => {
                    self.next();
                    break;
                }
                '*' => {
                    self.next();
                    args.push("?".to_owned());
                }
                '+' => {
                    self.next();
                    let GenericType::Display(inner) = self.type_signature()?;
                    args.push(format!("? extends {inner}"));
                }
                '-' => {
                    self.next();
                    let GenericType::Display(inner) = self.type_signature()?;
                    args.push(format!("? super {inner}"));
                }
                _ => {
                    let GenericType::Display(inner) = self.type_signature()?;
                    args.push(inner);
                }
            }
            if self.peek() == Some(',') {
                self.next();
            }
        }
        if args.is_empty() {
            Some(String::new())
        } else {
            Some(format!("<{}>", args.join(", ")))
        }
    }

    fn class_signature(&mut self) -> Option<(Vec<String>, Vec<Vec<String>>, Vec<String>)> {
        let (type_params, type_param_bounds) = self.type_parameters()?;
        let mut supertypes = Vec::new();
        if self.peek().is_some() {
            if let Some(GenericType::Display(superclass)) = self.type_signature() {
                supertypes.push(superclass);
            }
            while self.peek().is_some() {
                if let Some(GenericType::Display(interface)) = self.type_signature() {
                    supertypes.push(interface);
                } else {
                    break;
                }
            }
        }
        Some((type_params, type_param_bounds, supertypes))
    }

    fn method_signature(&mut self) -> Option<(Vec<String>, Vec<Vec<String>>, Vec<String>, String)> {
        let (type_params, type_param_bounds) = self.type_parameters()?;
        if !self.eat('(') {
            return None;
        }
        let mut params = Vec::new();
        while self.peek() != Some(')') {
            let GenericType::Display(param) = self.type_signature()?;
            params.push(param);
        }
        self.next()?;
        let GenericType::Display(return_type) = self.type_signature()?;
        // Ignore throws signatures (`^...`).
        Some((type_params, type_param_bounds, params, return_type))
    }
}

fn parse_class_signature(signature: &str) -> Option<(Vec<String>, Vec<Vec<String>>, Vec<String>)> {
    SignatureParser::new(signature).class_signature()
}

fn parse_class_signature_qualified(
    signature: &str,
) -> Option<(Vec<String>, Vec<Vec<String>>, Vec<String>)> {
    SignatureParser::new_qualified(signature).class_signature()
}

fn parse_field_signature(signature: &str) -> Option<String> {
    let mut parser = SignatureParser::new(signature);
    match parser.type_signature()? {
        GenericType::Display(display) => Some(display),
    }
}

fn parse_method_signature(
    signature: &str,
) -> Option<(Vec<String>, Vec<Vec<String>>, Vec<String>, String)> {
    SignatureParser::new(signature).method_signature()
}

fn parse_field_signature_qualified(signature: &str) -> Option<String> {
    let mut parser = SignatureParser::new_qualified(signature);
    match parser.type_signature()? {
        GenericType::Display(display) => Some(display),
    }
}

fn parse_method_signature_qualified(
    signature: &str,
) -> Option<(Vec<String>, Vec<Vec<String>>, Vec<String>, String)> {
    SignatureParser::new_qualified(signature).method_signature()
}

fn member_visibility(flags: u16) -> bool {
    flags & ACC_PRIVATE == 0
}

fn parse_class_attributes(reader: &mut Reader, cp: &[CpEntry]) -> Option<(Option<String>, bool)> {
    let count = reader.read_u2()?;
    let mut signature = None;
    let mut is_record = false;
    for _ in 0..count {
        let name = cp_utf8(cp, reader.read_u2()?)?;
        let len = reader.read_u4()? as usize;
        let bytes = reader.read_bytes(len)?;
        if name == "Signature" {
            if let Some(index) = u2_at(bytes, 0) {
                signature = cp_utf8(cp, index);
            }
        } else if name == "Record" {
            is_record = true;
        }
    }
    Some((signature, is_record))
}

fn parse_field_attributes(reader: &mut Reader, cp: &[CpEntry]) -> Option<Option<String>> {
    let count = reader.read_u2()?;
    let mut signature = None;
    for _ in 0..count {
        let name = cp_utf8(cp, reader.read_u2()?)?;
        let len = reader.read_u4()? as usize;
        let bytes = reader.read_bytes(len)?;
        if name == "Signature"
            && let Some(index) = u2_at(bytes, 0)
        {
            signature = cp_utf8(cp, index);
        }
    }
    Some(signature)
}

fn parse_method_attributes(
    reader: &mut Reader,
    cp: &[CpEntry],
) -> Option<(Option<String>, Vec<Option<String>>, Vec<String>)> {
    let count = reader.read_u2()?;
    let mut signature = None;
    let mut param_names = Vec::new();
    let mut throws = Vec::new();
    for _ in 0..count {
        let name = cp_utf8(cp, reader.read_u2()?)?;
        let len = reader.read_u4()? as usize;
        let bytes = reader.read_bytes(len)?;
        if name == "Exceptions" {
            let number = u2_at(bytes, 0)? as usize;
            for index in 0..number {
                if let Some(class_index) = u2_at(bytes, 2 + index * 2)
                    && let Some(internal) = cp_class(cp, class_index)
                {
                    throws.push(internal_to_qualified(&internal));
                }
            }
        } else if name == "Signature"
            && let Some(index) = u2_at(bytes, 0)
        {
            signature = cp_utf8(cp, index);
        } else if name == "MethodParameters" {
            let count = bytes.first().copied()? as usize;
            let mut names = Vec::new();
            for index in 0..count {
                let name_index = u2_at(bytes, 1 + index * 4)?;
                if name_index == 0 {
                    names.push(None);
                } else {
                    names.push(cp_utf8(cp, name_index));
                }
            }
            param_names = names;
        }
    }
    Some((signature, param_names, throws))
}

/// Parses a `.class` file into a [`BuiltinType`] usable by the semantic model.
pub fn parse_class(bytes: &[u8]) -> Option<BuiltinType> {
    let mut reader = Reader::new(bytes);
    if reader.read_u4()? != 0xCAFE_BABE {
        return None;
    }
    reader.read_u2()?; // minor
    reader.read_u2()?; // major
    let cp_count = reader.read_u2()?;
    let cp = parse_constant_pool(&mut reader, cp_count)?;
    let access_flags = reader.read_u2()?;
    let this_class = reader.read_u2()?;
    let super_class = reader.read_u2()?;
    let this_internal = cp_class(&cp, this_class)?;
    let (package, name) = split_internal_name(&this_internal);
    let super_internal = if super_class == 0 {
        None
    } else {
        cp_class(&cp, super_class)
    };
    let interface_count = reader.read_u2()?;
    let mut interfaces = Vec::new();
    for _ in 0..interface_count {
        interfaces.push(cp_class(&cp, reader.read_u2()?)?);
    }
    let field_count = reader.read_u2()?;
    let mut members = Vec::new();
    for _ in 0..field_count {
        let flags = reader.read_u2()?;
        let field_name = cp_utf8(&cp, reader.read_u2()?)?;
        let descriptor = cp_utf8(&cp, reader.read_u2()?)?;
        let signature = parse_field_attributes(&mut reader, &cp)?;
        if !member_visibility(flags) || flags & ACC_SYNTHETIC != 0 || field_name.starts_with("$") {
            continue;
        }
        let display = signature
            .as_deref()
            .and_then(parse_field_signature)
            .or_else(|| {
                let mut pos = 0usize;
                descriptor_type(&descriptor, &mut pos)
            });
        let Some(display) = display else {
            continue;
        };
        let (type_name, _) = crate::model::split_type_display(&display);
        let qualified_display = signature
            .as_deref()
            .and_then(parse_field_signature_qualified)
            .or_else(|| {
                let mut pos = 0usize;
                descriptor_type_with(&descriptor, &mut pos, true)
            })
            .unwrap_or_else(|| display.clone());
        members.push(MemberType {
            name: field_name.clone(),
            kind: SymbolKind::Field,
            type_name: type_name.to_owned(),
            type_display: display.clone(),
            detail: format!("{display} {field_name}"),
            qualified_detail: Some(format!("{qualified_display} {field_name}")),
            name_start: 0,
            name_end: 0,
            is_static: flags & ACC_STATIC != 0,
            is_final: flags & ACC_FINAL != 0,
            type_params: Vec::new(),
            type_param_bounds: Vec::new(),
            is_abstract: false,
            is_default: false,
            is_private: flags & ACC_PRIVATE != 0,
            is_public: flags & ACC_PUBLIC != 0,
            is_protected: flags & ACC_PROTECTED != 0,
            is_deprecated: false,
            throws: Vec::new(),
        });
    }

    let method_count = reader.read_u2()?;
    for _ in 0..method_count {
        let flags = reader.read_u2()?;
        let raw_name = cp_utf8(&cp, reader.read_u2()?)?;
        let descriptor = cp_utf8(&cp, reader.read_u2()?)?;
        let (signature, param_names, throws) = parse_method_attributes(&mut reader, &cp)?;
        if !member_visibility(flags)
            || flags & ACC_SYNTHETIC != 0
            || flags & ACC_BRIDGE != 0
            || raw_name == "<clinit>"
            || raw_name.starts_with("$")
        {
            continue;
        }
        let is_constructor = raw_name == "<init>";
        let descriptor_types = descriptor_method(&descriptor);
        let signature_types = signature.as_deref().and_then(parse_method_signature);
        let qualified_signature_types = signature
            .as_deref()
            .and_then(parse_method_signature_qualified);
        let qualified_descriptor_types = descriptor_method_with(&descriptor, true);
        let (method_type_params, mut method_type_bounds, mut param_types, return_display) =
            if let Some((params, bounds, types, return_type)) = signature_types {
                (params, bounds, types, return_type)
            } else if let Some((types, return_type)) = descriptor_types {
                (Vec::new(), Vec::new(), types, return_type)
            } else {
                continue;
            };
        if let Some((_, qualified_bounds, _, _)) = &qualified_signature_types
            && !qualified_bounds.is_empty()
        {
            method_type_bounds.clone_from(qualified_bounds);
        }
        let (mut qualified_param_types, qualified_return_display) =
            if let Some((_, _, types, return_type)) = qualified_signature_types {
                (types, return_type)
            } else if let Some((types, return_type)) = qualified_descriptor_types {
                (types, return_type)
            } else {
                (param_types.clone(), return_display.clone())
            };
        let is_varargs = flags & ACC_VARARGS != 0;
        if is_varargs
            && let Some(last) = param_types.last_mut()
            && let Some(stripped) = last.strip_suffix("[]")
        {
            *last = format!("{stripped}...");
        }
        if is_varargs
            && let Some(last) = qualified_param_types.last_mut()
            && let Some(stripped) = last.strip_suffix("[]")
        {
            *last = format!("{stripped}...");
        }
        let rendered_params = param_types
            .iter()
            .enumerate()
            .map(|(index, param_type)| {
                let param_name = param_names
                    .get(index)
                    .and_then(|name| name.clone())
                    .unwrap_or_else(|| format!("arg{index}"));
                format!("{param_type} {param_name}")
            })
            .collect::<Vec<_>>()
            .join(", ");
        let qualified_rendered_params = qualified_param_types
            .iter()
            .enumerate()
            .map(|(index, param_type)| {
                let param_name = param_names
                    .get(index)
                    .and_then(|name| name.clone())
                    .unwrap_or_else(|| format!("arg{index}"));
                format!("{param_type} {param_name}")
            })
            .collect::<Vec<_>>()
            .join(", ");
        let member_kind = if is_constructor {
            SymbolKind::Constructor
        } else {
            SymbolKind::Method
        };
        let detail = if is_constructor {
            format!("{name}({rendered_params})")
        } else {
            format!("{return_display} {raw_name}({rendered_params})")
        };
        let qualified_detail = if is_constructor {
            format!("{name}({qualified_rendered_params})")
        } else {
            format!("{qualified_return_display} {raw_name}({qualified_rendered_params})")
        };
        let (return_base, _) = crate::model::split_type_display(&return_display);
        members.push(MemberType {
            name: if is_constructor {
                name.clone()
            } else {
                raw_name
            },
            kind: member_kind,
            type_name: if is_constructor {
                name.clone()
            } else {
                return_base.to_owned()
            },
            type_display: if is_constructor {
                name.clone()
            } else {
                return_display
            },
            detail,
            qualified_detail: Some(qualified_detail),
            name_start: 0,
            name_end: 0,
            is_static: flags & ACC_STATIC != 0,
            is_final: false,
            type_params: method_type_params,
            type_param_bounds: method_type_bounds,
            is_abstract: flags & ACC_ABSTRACT != 0,
            is_default: access_flags & ACC_INTERFACE != 0
                && flags & ACC_ABSTRACT == 0
                && flags & ACC_STATIC == 0
                && !is_constructor,
            is_private: flags & ACC_PRIVATE != 0,
            is_public: flags & ACC_PUBLIC != 0,
            is_protected: flags & ACC_PROTECTED != 0,
            is_deprecated: false,
            throws: throws.clone(),
        });
    }

    let (class_signature, is_record) = parse_class_attributes(&mut reader, &cp)?;

    let kind = if access_flags & ACC_ANNOTATION != 0 {
        SymbolKind::Interface
    } else if access_flags & ACC_INTERFACE != 0 {
        SymbolKind::Interface
    } else if access_flags & ACC_ENUM != 0 {
        SymbolKind::Enum
    } else if is_record {
        SymbolKind::Record
    } else {
        SymbolKind::Class
    };

    let mut type_params = Vec::new();
    let mut type_param_bounds = Vec::new();
    let mut type_param_bounds_qualified = Vec::new();
    let mut supertypes_full = Vec::new();
    let mut signature_used = false;
    let mut supertypes_qualified = Vec::new();
    if let Some(signature) = class_signature.as_deref()
        && let Some((params, bounds, supertypes)) = parse_class_signature(signature)
    {
        type_params = params;
        type_param_bounds = bounds;
        supertypes_full = supertypes;
        if let Some((_, qualified_bounds, qualified)) = parse_class_signature_qualified(signature) {
            supertypes_qualified = qualified;
            type_param_bounds_qualified = qualified_bounds;
        }
        signature_used = true;
    }
    if !signature_used || supertypes_full.is_empty() {
        let mut fallback = Vec::new();
        let mut fallback_qualified = Vec::new();
        if kind != SymbolKind::Interface
            && let Some(super_internal) = &super_internal
        {
            fallback.push(internal_to_display(super_internal));
            fallback_qualified.push(internal_to_qualified(super_internal));
        }
        for interface in &interfaces {
            fallback.push(internal_to_display(interface));
            fallback_qualified.push(internal_to_qualified(interface));
        }
        if supertypes_full.is_empty() {
            supertypes_full = fallback;
        }
        if supertypes_qualified.is_empty() {
            supertypes_qualified = fallback_qualified;
        }
    }
    if supertypes_qualified.is_empty() {
        supertypes_qualified = supertypes_full.clone();
    }
    if type_param_bounds_qualified.is_empty() {
        type_param_bounds_qualified = type_param_bounds.clone();
    }
    if kind != SymbolKind::Interface
        && supertypes_full.is_empty()
        && !this_internal.ends_with("/Object")
        && this_internal != "Object"
    {
        supertypes_full.push("Object".to_owned());
    }
    let supertypes: Vec<String> = supertypes_full
        .iter()
        .map(|supertype| {
            let (base, _) = crate::model::split_type_display(supertype);
            base.to_owned()
        })
        .filter(|base| !base.is_empty())
        .collect();

    let detail = format!("public {} {name}", kind.label());
    Some(BuiltinType {
        name,
        package,
        kind,
        detail,
        supertypes,
        supertypes_full,
        supertypes_qualified,
        type_params,
        type_param_bounds,
        type_param_bounds_qualified,
        members,
        is_final: access_flags & ACC_FINAL != 0,
        is_abstract: access_flags & ACC_ABSTRACT != 0,
        is_sealed: false,
        is_non_sealed: false,
        permits: Vec::new(),
    })
}

/// Parsed members grouped by name; used in tests.
#[allow(dead_code)]
pub fn members_by_name(ty: &BuiltinType) -> HashMap<String, Vec<&MemberType>> {
    let mut result: HashMap<String, Vec<&MemberType>> = HashMap::new();
    for member in &ty.members {
        result.entry(member.name.clone()).or_default().push(member);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ClassBuilder {
        bytes: Vec<u8>,
        cp: Vec<Vec<u8>>,
    }

    impl ClassBuilder {
        fn new() -> Self {
            let mut builder = Self {
                bytes: Vec::new(),
                cp: Vec::new(),
            };
            builder
                .bytes
                .extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
            builder.bytes.extend_from_slice(&0u16.to_be_bytes());
            builder.bytes.extend_from_slice(&65u16.to_be_bytes());
            builder.bytes.extend_from_slice(&0u16.to_be_bytes()); // placeholder count
            builder
        }

        fn utf8(&mut self, text: &str) -> u16 {
            let mut entry = vec![1u8];
            entry.extend_from_slice(&(text.len() as u16).to_be_bytes());
            entry.extend_from_slice(text.as_bytes());
            self.cp.push(entry);
            self.cp.len() as u16
        }

        fn class(&mut self, name: &str) -> u16 {
            let name_index = self.utf8(name);
            let mut entry = vec![7u8];
            entry.extend_from_slice(&name_index.to_be_bytes());
            self.cp.push(entry);
            self.cp.len() as u16
        }

        fn finish(mut self, build: impl FnOnce(&mut Self)) -> Vec<u8> {
            build(&mut self);
            let count = (self.cp.len() + 1) as u16;
            let count_bytes = count.to_be_bytes();
            self.bytes[8] = count_bytes[0];
            self.bytes[9] = count_bytes[1];
            // Body bytes were appended after the fixed 10-byte header; the
            // constant pool must be placed between header and body.
            let body = self.bytes[10..].to_vec();
            let mut out = self.bytes[..10].to_vec();
            for entry in &self.cp {
                out.extend_from_slice(entry);
            }
            out.extend_from_slice(&body);
            out
        }

        fn attr(&mut self, name: &str, payload: Vec<u8>) -> Vec<u8> {
            let name_index = self.utf8(name);
            let mut attr = Vec::new();
            attr.extend_from_slice(&name_index.to_be_bytes());
            attr.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            attr.extend_from_slice(&payload);
            attr
        }
    }

    #[test]
    fn parses_generic_class_fields_and_methods() {
        let mut b = ClassBuilder::new();
        let this = b.class("com/example/Box");
        let object = b.class("java/lang/Object");
        let signature = b.utf8("<T:Ljava/lang/Object;>Ljava/lang/Object;");
        let value_name = b.utf8("value");
        let value_desc = b.utf8("Ljava/lang/Object;");
        let value_sig = b.utf8("TT;");
        let init_name = b.utf8("<init>");
        let init_desc = b.utf8("(Ljava/lang/Object;)V");
        let init_sig = b.utf8("(TT;)V");
        let init_param = b.utf8("initial");
        let get_name = b.utf8("get");
        let get_desc = b.utf8("()Ljava/lang/Object;");
        let get_sig = b.utf8("()TT;");
        let set_name = b.utf8("set");
        let set_desc = b.utf8("(Ljava/lang/Object;)V");
        let set_sig = b.utf8("(TT;)V");
        let set_param = b.utf8("next");
        let bytes = b.finish(|b| {
            b.bytes.extend_from_slice(&ACC_PUBLIC.to_be_bytes());
            b.bytes.extend_from_slice(&this.to_be_bytes());
            b.bytes.extend_from_slice(&object.to_be_bytes());
            b.bytes.extend_from_slice(&0u16.to_be_bytes());
            // one field
            b.bytes.extend_from_slice(&1u16.to_be_bytes());
            b.bytes
                .extend_from_slice(&(ACC_PUBLIC | ACC_FINAL).to_be_bytes());
            b.bytes.extend_from_slice(&value_name.to_be_bytes());
            b.bytes.extend_from_slice(&value_desc.to_be_bytes());
            let fattr = b.attr("Signature", value_sig.to_be_bytes().to_vec());
            b.bytes.extend_from_slice(&1u16.to_be_bytes());
            b.bytes.extend_from_slice(&fattr);
            // three methods
            b.bytes.extend_from_slice(&3u16.to_be_bytes());
            // constructor
            b.bytes.extend_from_slice(&ACC_PUBLIC.to_be_bytes());
            b.bytes.extend_from_slice(&init_name.to_be_bytes());
            b.bytes.extend_from_slice(&init_desc.to_be_bytes());
            let mut params = vec![1u8];
            params.extend_from_slice(&init_param.to_be_bytes());
            params.extend_from_slice(&0u16.to_be_bytes());
            let mattr = b.attr("MethodParameters", params);
            let cattr = b.attr("Signature", init_sig.to_be_bytes().to_vec());
            b.bytes.extend_from_slice(&2u16.to_be_bytes());
            b.bytes.extend_from_slice(&mattr);
            b.bytes.extend_from_slice(&cattr);
            // get()
            b.bytes.extend_from_slice(&ACC_PUBLIC.to_be_bytes());
            b.bytes.extend_from_slice(&get_name.to_be_bytes());
            b.bytes.extend_from_slice(&get_desc.to_be_bytes());
            let gattr = b.attr("Signature", get_sig.to_be_bytes().to_vec());
            b.bytes.extend_from_slice(&1u16.to_be_bytes());
            b.bytes.extend_from_slice(&gattr);
            // set(T)
            b.bytes.extend_from_slice(&ACC_PUBLIC.to_be_bytes());
            b.bytes.extend_from_slice(&set_name.to_be_bytes());
            b.bytes.extend_from_slice(&set_desc.to_be_bytes());
            let mut params = vec![1u8];
            params.extend_from_slice(&set_param.to_be_bytes());
            params.extend_from_slice(&0u16.to_be_bytes());
            let mattr = b.attr("MethodParameters", params);
            let sattr = b.attr("Signature", set_sig.to_be_bytes().to_vec());
            b.bytes.extend_from_slice(&2u16.to_be_bytes());
            b.bytes.extend_from_slice(&mattr);
            b.bytes.extend_from_slice(&sattr);
            // class attributes: Signature
            let attr = b.attr("Signature", signature.to_be_bytes().to_vec());
            b.bytes.extend_from_slice(&1u16.to_be_bytes());
            b.bytes.extend_from_slice(&attr);
        });
        let ty = parse_class(&bytes).expect("class");
        assert_eq!(ty.package, "com.example");
        assert_eq!(ty.name, "Box");
        assert_eq!(ty.kind, SymbolKind::Class);
        assert_eq!(ty.type_params, ["T"]);
        assert_eq!(ty.supertypes_full, ["Object"]);
        assert_eq!(ty.supertypes, ["Object"]);
        let by_name = members_by_name(&ty);
        assert!(by_name.contains_key("value"));
        assert_eq!(by_name["value"][0].type_display, "T");
        assert!(by_name["value"][0].is_final);
        assert_eq!(by_name["get"][0].detail, "T get()");
        assert_eq!(by_name["set"][0].detail, "void set(T next)");
        assert_eq!(by_name["Box"][0].detail, "Box(T initial)");
        assert_eq!(by_name["Box"][0].kind, SymbolKind::Constructor);
    }

    #[test]
    fn parses_varargs_and_nested_generic_descriptors() {
        let mut b = ClassBuilder::new();
        let this = b.class("com/example/Util");
        let object = b.class("java/lang/Object");
        let method_name = b.utf8("printAll");
        let method_desc = b.utf8("([Ljava/lang/String;)V");
        let sig = b.utf8("([Ljava/lang/String;)V");
        let _ = sig;
        let bytes = b.finish(|b| {
            b.bytes.extend_from_slice(&ACC_PUBLIC.to_be_bytes());
            b.bytes.extend_from_slice(&this.to_be_bytes());
            b.bytes.extend_from_slice(&object.to_be_bytes());
            b.bytes.extend_from_slice(&0u16.to_be_bytes());
            b.bytes.extend_from_slice(&0u16.to_be_bytes()); // fields
            b.bytes.extend_from_slice(&1u16.to_be_bytes());
            b.bytes
                .extend_from_slice(&(ACC_PUBLIC | ACC_STATIC | ACC_VARARGS).to_be_bytes());
            b.bytes.extend_from_slice(&method_name.to_be_bytes());
            b.bytes.extend_from_slice(&method_desc.to_be_bytes());
            b.bytes.extend_from_slice(&0u16.to_be_bytes());
            b.bytes.extend_from_slice(&0u16.to_be_bytes()); // class attributes
        });
        let ty = parse_class(&bytes).expect("class");
        let method = ty
            .members
            .iter()
            .find(|member| member.name == "printAll")
            .unwrap();
        assert_eq!(method.detail, "void printAll(String... arg0)");
        assert!(method.is_static);
    }
}
