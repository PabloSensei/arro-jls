//! `java/classFileContents` and the read-only Java outline of a compiled class.

use super::*;
use crate::builtins::{BuiltinType, ExternalKind};

fn percent_encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/' | b'$') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub(crate) fn jdt_uri_for_fqn(fqn: &str) -> String {
    let origin = crate::builtins::external_class_origin(fqn);
    let (module, package, name) = if let Some(origin) = &origin {
        let module = match origin.kind {
            ExternalKind::Jmod => origin.module.clone().unwrap_or_else(|| "jmod".to_owned()),
            ExternalKind::Jar => origin
                .archive
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "jar".to_owned()),
            ExternalKind::JImage => origin.module.clone().unwrap_or_else(|| "jimage".to_owned()),
        };
        let (pkg, rest) = fqn.rsplit_once('.').unwrap_or(("", fqn));
        (module, pkg.to_owned(), rest.replace('.', "$"))
    } else {
        let (pkg, rest) = fqn.rsplit_once('.').unwrap_or(("", fqn));
        ("jdk".to_owned(), pkg.to_owned(), rest.replace('.', "$"))
    };
    let package_path = if package.is_empty() {
        String::new()
    } else {
        format!("{}/", package.replace('.', "/"))
    };
    let query = percent_encode(fqn);
    format!("jdt://contents/{module}/{package_path}{name}.class?fqn={query}")
}

pub(super) fn fqn_from_jdt_uri_public(uri: &str) -> Option<String> {
    if let Some(query) = uri.split_once('?').map(|(_, query)| query) {
        for part in query.split('&') {
            let part = part.trim_start_matches('=');
            if let Some(fqn) = part.strip_prefix("fqn=") {
                return Some(percent_decode(fqn));
            }
        }
    }
    let rest = uri.strip_prefix("jdt://")?;
    let path = rest.split(['?', '#']).next()?;
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    if parts.is_empty() {
        return None;
    }
    let last = parts
        .last()?
        .strip_suffix(".class")
        .unwrap_or(parts.last()?);
    let package_start = if parts.first() == Some(&"contents") {
        2
    } else {
        0
    };
    let package_parts = &parts[package_start.min(parts.len().saturating_sub(1))..parts.len() - 1];
    let package = package_parts.join(".");
    let name = last.replace('$', ".");
    Some(if package.is_empty() {
        name
    } else {
        format!("{package}.{name}")
    })
}

fn class_bytes(origin: &crate::builtins::ExternalOrigin) -> Option<Vec<u8>> {
    match origin.kind {
        ExternalKind::JImage => {
            let image = crate::jimage::JImage::open(&origin.archive)?;
            let entry = origin.entry.trim_start_matches('/');
            image
                .read_class(entry)
                .or_else(|| image.read_class(&format!("/{entry}")))
        }
        ExternalKind::Jar | ExternalKind::Jmod => {
            let archive = crate::archive::Archive::open_all(&origin.archive)?;
            let entry = origin.entry.trim_start_matches('/').to_owned();
            let stripped = entry.strip_prefix("classes/").unwrap_or(&entry).to_owned();
            for candidate in [
                entry.clone(),
                format!("classes/{stripped}"),
                stripped.clone(),
            ] {
                if let Some(bytes) = archive.read_entry(&candidate) {
                    return Some(bytes);
                }
            }
            archive.read_class(&stripped)
        }
    }
}

fn source_text_of(
    server: &mut Server,
    origin: &crate::builtins::ExternalOrigin,
    fqn: &str,
) -> Option<String> {
    let source_archive = super::misc::attached_source(origin);
    let (archive_path, module) = match source_archive {
        Some(path) => (path, origin.module.clone()),
        None => default_source_archive(origin)?,
    };
    if archive_path.is_dir() {
        let package_path = fqn.replace('.', "/") + ".java";
        let candidate = archive_path.join(&package_path);
        if let Ok(text) = fs::read_to_string(&candidate) {
            return Some(text);
        }
        // Nested class uses the outer source.
        let outer = fqn.split('.').next().unwrap_or(fqn);
        let package_path = if let Some((pkg, _)) = fqn.rsplit_once('.') {
            format!("{}/{}.java", pkg.replace('.', "/"), outer)
        } else {
            format!("{outer}.java")
        };
        let candidate = archive_path.join(package_path);
        return fs::read_to_string(candidate).ok();
    }
    let archive = crate::archive::Archive::open_all(&archive_path)?;
    let class_stem = origin.entry.strip_suffix(".class")?;
    let outer = class_stem.split('$').next()?;
    let source_relative = format!("{outer}.java");
    let mut candidates = Vec::new();
    if let Some(module) = &module
        && !module.is_empty()
    {
        candidates.push(format!("{module}/{source_relative}"));
    }
    candidates.push(source_relative);
    for candidate in &candidates {
        if let Some(bytes) = archive.read_entry(candidate) {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let _ = server;
            return Some(text);
        }
    }
    None
}

fn default_source_archive(
    origin: &crate::builtins::ExternalOrigin,
) -> Option<(PathBuf, Option<String>)> {
    match origin.kind {
        ExternalKind::Jar => {
            let file_name = origin.archive.file_name()?.to_str()?;
            let stem = file_name.strip_suffix(".jar")?;
            let candidate = origin.archive.with_file_name(format!("{stem}-sources.jar"));
            candidate.is_file().then_some((candidate, None))
        }
        ExternalKind::Jmod => {
            let jdk = origin.archive.parent()?.parent()?;
            let candidate = jdk.join("lib").join("src.zip");
            candidate
                .is_file()
                .then_some((candidate, origin.module.clone()))
        }
        ExternalKind::JImage => {
            let lib = origin.archive.parent()?;
            let candidate = lib.join("src.zip");
            candidate
                .is_file()
                .then_some((candidate, origin.module.clone()))
        }
    }
}

fn primitive_or_object_default(text: &str) -> Option<String> {
    if !text.contains("[]") {
        match text {
            "boolean" => return Some("false".to_owned()),
            "byte" | "short" | "int" | "long" | "char" | "float" | "double" => {
                return Some("0".to_owned());
            }
            _ => {}
        }
    }
    None
}

fn render_type_params(params: &[String], bounds: &[Vec<String>]) -> String {
    if params.is_empty() {
        return String::new();
    }
    let mut rendered = Vec::new();
    for (index, param) in params.iter().enumerate() {
        let name = if param.contains(' ') || param.contains("extends") {
            param.clone()
        } else if let Some(bounds) = bounds.get(index).filter(|bounds| !bounds.is_empty()) {
            format!("{param} extends {}", bounds.join(" & "))
        } else {
            param.clone()
        };
        rendered.push(name);
    }
    format!("<{}> ", rendered.join(", "))
}

fn render_member_signature(
    member: &crate::model::MemberType,
    ty: &BuiltinType,
    interface: bool,
    constant: Option<&str>,
) -> String {
    if member.kind == SymbolKind::Constructor {
        let (_, params) = split_signature_text(&member.detail);
        return format!("    public {}({}) {{ }}\n", ty.name, params);
    }
    let mut line = String::from("    ");
    if member.is_deprecated {
        line.push_str("@Deprecated\n    ");
    }
    let visibility = if member.is_private {
        "private "
    } else if member.is_protected {
        "protected "
    } else if interface {
        ""
    } else {
        "public "
    };
    line.push_str(visibility);
    if member.is_static {
        line.push_str("static ");
    }
    if member.is_final && member.kind == SymbolKind::Field {
        line.push_str("final ");
    }
    if member.kind == SymbolKind::Method && member.is_abstract && !interface {
        line.push_str("abstract ");
    }
    if member.kind == SymbolKind::Method && member.type_params.is_empty() {
        // no generic prefix
    }
    if member.kind == SymbolKind::Method {
        line.push_str(&render_type_params(
            &member.type_params,
            &member.type_param_bounds,
        ));
    }
    let (return_type, params) = split_signature_text(&member.detail);
    if member.kind == SymbolKind::Field {
        line.push_str(&format!("{} {}", return_type, member.name));
        if let Some(value) = constant {
            line.push_str(&format!(" = {value}"));
        } else if let Some(value) = primitive_or_object_default(&return_type) {
            if !member.type_display.ends_with("[]") && is_primitive(&return_type) {
                line.push_str(&format!(" = {value}"));
            }
        }
        line.push_str(";\n");
    } else {
        let return_type = if return_type.is_empty() {
            member.type_display.clone()
        } else {
            return_type
        };
        let mut call_params = params.clone();
        if call_params.trim().is_empty() {
            // nothing
        }
        if !interface && !member.is_abstract {
            line.push_str(&format!("{} {}({})", return_type, member.name, call_params));
            if !member.throws.is_empty() {
                line.push_str(&format!(" throws {}", member.throws.join(", ")));
            }
            if member.is_static {
                line.push_str(" { throw new UnsupportedOperationException(); }\n");
            } else {
                line.push_str(" = 0;\n");
                let trimmed = line.trim_end_matches(" = 0;\n").to_owned();
                line = format!("{trimmed} {{ throw new UnsupportedOperationException(); }}\n");
            }
        } else {
            if !member.is_abstract && !member.is_static && interface && !member.is_default {
                line.push_str("default ");
            }
            if member.is_abstract && !interface {
                // already wrote abstract
            }
            line.push_str(&format!("{} {}({})", return_type, member.name, call_params));
            if !member.throws.is_empty() {
                line.push_str(&format!(" throws {}", member.throws.join(", ")));
            }
            if member.is_default && interface {
                line.push_str(" { throw new UnsupportedOperationException(); }\n");
            } else {
                line.push_str(";\n");
            }
        }
        let _ = &mut call_params;
    }
    line
}

fn is_primitive(text: &str) -> bool {
    matches!(
        text,
        "boolean" | "byte" | "short" | "int" | "long" | "char" | "float" | "double"
    )
}

fn split_signature_text(detail: &str) -> (String, String) {
    let Some(open) = detail.find('(') else {
        return (detail.trim().to_owned(), String::new());
    };
    let Some(close) = detail.rfind(')') else {
        return (detail.trim().to_owned(), String::new());
    };
    let before = detail[..open].trim();
    let name = before.split_whitespace().last().unwrap_or("");
    let return_type = before[..before.len().saturating_sub(name.len())]
        .trim()
        .to_owned();
    (return_type, detail[open + 1..close].trim().to_owned())
}

fn render_outline(
    ty: &BuiltinType,
    fqn: &str,
    nested: &[BuiltinType],
    extras: Option<&ClassExtras>,
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "// Compiled class file outline for {fqn}.\n// Method bodies are not available in the class file.\n"
    ));
    if !ty.package.is_empty() {
        out.push_str(&format!("package {};\n\n", ty.package));
    }
    if let Some(extras) = extras {
        for annotation in &extras.annotations {
            out.push_str(&format!("@{annotation}\n"));
        }
    }
    for member in ty
        .members
        .iter()
        .filter(|m| m.kind == SymbolKind::Field && m.is_deprecated)
    {
        let _ = member;
    }
    let interface = ty.kind == SymbolKind::Interface;
    let modifiers = if interface {
        "public ".to_owned()
    } else if ty.is_abstract {
        "public abstract ".to_owned()
    } else if ty.is_final {
        "public final ".to_owned()
    } else {
        "public ".to_owned()
    };
    let keyword = match ty.kind {
        SymbolKind::Interface => {
            if ty.detail.contains("@interface") {
                "@interface"
            } else {
                "interface"
            }
        }
        SymbolKind::Enum => "enum",
        SymbolKind::Record => "record",
        _ => "class",
    };
    out.push_str(&format!(
        "{modifiers}{keyword} {}{}",
        ty.name,
        render_type_params(&ty.type_params, &ty.type_param_bounds)
    ));
    let mut clauses = Vec::new();
    if !ty.supertypes_full.is_empty() {
        if keyword == "interface" {
            clauses.push(format!("extends {}", ty.supertypes_full.join(", ")));
        } else {
            let mut supers = ty.supertypes_full.iter();
            if let Some(first) = supers.next() {
                if first != "Object" {
                    clauses.push(format!("extends {first}"));
                }
            }
            let interfaces: Vec<&String> =
                supers.filter(|item| item.as_str() != "Object").collect();
            if !interfaces.is_empty() {
                clauses.push(format!(
                    "implements {}",
                    interfaces
                        .iter()
                        .map(|item| item.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
    }
    if !clauses.is_empty() {
        out.push(' ');
        out.push_str(&clauses.join(" "));
    }
    out.push_str(" {\n");
    for member in &ty.members {
        if member.kind == SymbolKind::Field && member.name == "$values" {
            continue;
        }
        let field_extra = extras.and_then(|extras| extras.fields.get(&member.name));
        let method_annotations = if member.kind == SymbolKind::Method {
            extras.and_then(|extras| extras.methods.get(&member.name))
        } else {
            None
        };
        if let Some(annotations) = method_annotations {
            for annotation in annotations {
                if annotation == "Deprecated" && member.is_deprecated {
                    continue;
                }
                out.push_str(&format!("    @{annotation}\n"));
            }
        }
        if let Some(extra) = field_extra {
            for annotation in &extra.annotations {
                if annotation == "Deprecated" && member.is_deprecated {
                    continue;
                }
                out.push_str(&format!("    @{annotation}\n"));
            }
        }
        out.push_str(&render_member_signature(
            member,
            ty,
            interface,
            field_extra.and_then(|extra| extra.constant.as_deref()),
        ));
    }
    for inner in nested {
        let simple = inner.name.rsplit('.').next().unwrap_or(&inner.name);
        out.push_str(&format!(
            "\n    public static {} {} {{\n",
            if inner.kind == SymbolKind::Interface {
                "interface"
            } else {
                "class"
            },
            simple
        ));
        for member in inner.members.iter().take(200) {
            let rendered =
                render_member_signature(member, inner, inner.kind == SymbolKind::Interface, None);
            out.push_str("    ");
            out.push_str(&rendered);
        }
        out.push_str("    }\n");
    }
    out.push_str("}\n");
    out
}

fn nested_types(origin: &crate::builtins::ExternalOrigin, ty: &BuiltinType) -> Vec<BuiltinType> {
    let mut nested = Vec::new();
    let Some(bytes) = class_bytes(origin) else {
        return nested;
    };
    let _ = bytes;
    // Enumerate sibling class entries of the archive that are direct nested
    // types of this class.
    let archive_path = &origin.archive;
    if archive_path.is_file()
        && let Some(archive) = crate::archive::Archive::open_all(archive_path)
    {
        let outer_name = ty.name.clone();
        let prefix = format!("{outer_name}$");
        let mut names: Vec<String> = archive
            .class_names()
            .filter(|name| {
                let file = name.rsplit('/').next().unwrap_or(name);
                file.starts_with(&prefix)
                    && file.ends_with(".class")
                    && !file
                        .trim_end_matches(".class")
                        .strip_prefix(&prefix)
                        .is_some_and(|rest| {
                            rest.chars().next().is_some_and(|ch| ch.is_ascii_digit())
                        })
            })
            .map(str::to_owned)
            .collect();
        names.sort();
        for name in names.into_iter().take(32) {
            if let Some(bytes) = archive.read_entry(&name)
                && let Some(parsed) = crate::classfile::parse_class(&bytes)
            {
                nested.push(parsed);
            }
        }
    }
    nested
}

pub(super) fn outline_for_fqn(fqn: &str) -> Option<String> {
    let index = builtins();
    let ty = index.find_type(fqn).or_else(|| {
        let simple = fqn.rsplit('.').next().unwrap_or(fqn);
        index.find_type(simple)
    })?;
    let origin = crate::builtins::external_class_origin(fqn);
    let extras = origin.as_ref().and_then(|origin| {
        let bytes = class_bytes(origin)?;
        class_extras(&bytes)
    });
    let nested = origin
        .as_ref()
        .map(|origin| nested_types(origin, &ty))
        .unwrap_or_default();
    Some(render_outline(&ty, fqn, &nested, extras.as_ref()))
}

pub(super) fn class_file_contents(server: &mut Server, params: &Value) -> Value {
    let Some(uri) = params.get("uri").and_then(Value::as_str) else {
        return Value::String(String::new());
    };
    let Some(fqn) = fqn_from_jdt_uri_public(uri) else {
        return Value::String(String::new());
    };
    let jsource = crate::builtins::external_class_origin(&fqn)
        .and_then(|origin| source_text_of(server, &origin, &fqn));
    let source = jsource.or_else(|| {
        // The URI may name a nested class with `$`; the builtin lookup uses `.`.
        let dotted = fqn.replace('$', ".");
        if dotted != fqn {
            crate::builtins::external_class_origin(&dotted)
                .and_then(|origin| source_text_of(server, &origin, &dotted))
        } else {
            None
        }
    });
    if let Some(source) = source {
        return Value::String(source);
    }
    let outline = outline_for_fqn(&fqn)
        .or_else(|| outline_for_fqn(&fqn.replace('$', ".")))
        .or_else(|| outline_for_fqn(&fqn.replace('.', "$")))
        .unwrap_or_else(|| {
            format!(
                "// Compiled class file outline for {fqn}.\n// The class file is not available in the configured classpath.\n"
            )
        });
    let _ = server;
    Value::String(outline)
}

/// Finds the declaration range of `name` in a generated outline.
pub(super) fn outline_declaration_range(outline: &str, name: &str) -> Range {
    let lines = LineIndex::new(outline);
    let mut fallback = None;
    for (index, line) in outline.lines().enumerate() {
        if let Some(column) = line.find(name) {
            let start = lines.line_start(index) + column;
            let range = lines.range(outline, start, start + name.len());
            if line.contains(&format!("{name}("))
                || line.contains(&format!(" {name};"))
                || line.contains(&format!("class {name}"))
                || line.contains(&format!("interface {name}"))
            {
                return range;
            }
            if fallback.is_none() {
                fallback = Some(range);
            }
        }
    }
    fallback.unwrap_or(Range {
        start: Position {
            line: 0,
            character: 0,
        },
        end: Position {
            line: 0,
            character: 0,
        },
    })
}

// ---------------------------------------------------------------------------
// Class attributes that the outline shows: annotations (class, field, method)
// and ConstantValue of fields. Parsed directly from the class file bytes.

struct ClassExtras {
    annotations: Vec<String>,
    fields: HashMap<String, FieldExtras>,
    methods: HashMap<String, Vec<String>>,
}

struct FieldExtras {
    annotations: Vec<String>,
    constant: Option<String>,
}

#[derive(Clone)]
enum ExtraConstant {
    Utf8(String),
    Class(u16),
    Integer(i32),
    Float(f32),
    Long(i64),
    Double(f64),
    StringRef(u16),
    Other,
}

struct ExtraReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> ExtraReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }
    fn u1(&mut self) -> Option<u8> {
        let value = *self.data.get(self.pos)?;
        self.pos += 1;
        Some(value)
    }
    fn u2(&mut self) -> Option<u16> {
        let bytes = self.bytes(2)?;
        Some(u16::from_be_bytes([bytes[0], bytes[1]]))
    }
    fn u4(&mut self) -> Option<u32> {
        let bytes = self.bytes(4)?;
        Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }
    fn bytes(&mut self, len: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(len)?;
        if end > self.data.len() {
            return None;
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Some(slice)
    }
}

fn extra_utf8(cp: &[ExtraConstant], index: u16) -> Option<String> {
    match cp.get(index as usize)? {
        ExtraConstant::Utf8(text) => Some(text.clone()),
        _ => None,
    }
}

fn extra_class(cp: &[ExtraConstant], index: u16) -> Option<String> {
    match cp.get(index as usize)? {
        ExtraConstant::Class(name) => extra_utf8(cp, *name),
        _ => None,
    }
}

fn descriptor_simple(descriptor: &str) -> String {
    let descriptor = descriptor.trim();
    let base = descriptor
        .strip_prefix('L')
        .and_then(|rest| rest.strip_suffix(';'))
        .unwrap_or(descriptor)
        .replace('/', ".");
    if base.is_empty() {
        descriptor.to_owned()
    } else {
        base.rsplit('.').next().unwrap_or(&base).to_owned()
    }
}

fn render_constant(cp: &[ExtraConstant], descriptor: &str, index: u16) -> Option<String> {
    let value = cp.get(index as usize)?;
    match descriptor {
        "Z" => match value {
            ExtraConstant::Integer(number) => {
                Some(if *number != 0 { "true" } else { "false" }.to_owned())
            }
            _ => None,
        },
        "C" => match value {
            ExtraConstant::Integer(number) => Some(format!(
                "'{}'",
                char::from_u32(*number as u32).unwrap_or('?')
            )),
            _ => None,
        },
        "I" | "S" | "B" => match value {
            ExtraConstant::Integer(number) => Some(number.to_string()),
            _ => None,
        },
        "J" => match value {
            ExtraConstant::Long(number) => Some(format!("{number}L")),
            _ => None,
        },
        "F" => match value {
            ExtraConstant::Float(number) => Some(format!("{number}f")),
            _ => None,
        },
        "D" => match value {
            ExtraConstant::Double(number) => Some(format!("{number}")),
            _ => None,
        },
        "Ljava/lang/String;" => match value {
            ExtraConstant::StringRef(utf8) => {
                Some(format!("{:?}", extra_utf8(cp, *utf8).unwrap_or_default()))
            }
            _ => None,
        },
        _ => None,
    }
}

fn parse_extra_annotations<'a>(
    reader: &mut ExtraReader<'a>,
    cp: &[ExtraConstant],
) -> Option<Vec<String>> {
    let count = reader.u2()? as usize;
    let mut rendered = Vec::new();
    for _ in 0..count {
        rendered.push(parse_extra_annotation(reader, cp)?);
    }
    Some(rendered)
}

fn parse_extra_annotation<'a>(
    reader: &mut ExtraReader<'a>,
    cp: &[ExtraConstant],
) -> Option<String> {
    let type_index = reader.u2()?;
    let name = extra_utf8(cp, type_index)?;
    let simple = descriptor_simple(&name);
    let pairs = reader.u2()? as usize;
    let mut values = Vec::new();
    for _ in 0..pairs {
        let key = extra_utf8(cp, reader.u2()?)?;
        let value = parse_extra_element_value(reader, cp)?;
        values.push((key, value));
    }
    if values.is_empty() {
        Some(simple)
    } else {
        Some(format!(
            "{simple}({})",
            values
                .into_iter()
                .map(|(key, value)| if key == "value" {
                    value
                } else {
                    format!("{key} = {value}")
                })
                .collect::<Vec<_>>()
                .join(", ")
        ))
    }
}

fn parse_extra_element_value<'a>(
    reader: &mut ExtraReader<'a>,
    cp: &[ExtraConstant],
) -> Option<String> {
    let tag = reader.u1()? as char;
    match tag {
        'B' | 'C' | 'D' | 'F' | 'I' | 'J' | 'S' | 'Z' => {
            let index = reader.u2()?;
            let descriptor = match tag {
                'C' => "C",
                'D' => "D",
                'F' => "F",
                'I' | 'S' | 'B' => "I",
                'J' => "J",
                _ => "Z",
            };
            Some(render_constant(cp, descriptor, index).unwrap_or_else(|| "0".to_owned()))
        }
        's' => {
            let text = extra_utf8(cp, reader.u2()?)?;
            Some(format!("{text:?}"))
        }
        'e' => {
            let kind = extra_utf8(cp, reader.u2()?)?;
            let name = extra_utf8(cp, reader.u2()?)?;
            let _ = kind;
            Some(name)
        }
        'c' => {
            let descriptor = extra_utf8(cp, reader.u2()?)?;
            Some(format!("{}.class", descriptor_simple(&descriptor)))
        }
        '@' => parse_extra_annotation(reader, cp),
        '[' => {
            let count = reader.u2()? as usize;
            let mut items = Vec::new();
            for _ in 0..count {
                items.push(parse_extra_element_value(reader, cp)?);
            }
            Some(format!("{{{}}}", items.join(", ")))
        }
        _ => None,
    }
}

fn collect_extra_annotations(
    name: &str,
    bytes: &[u8],
    cp: &[ExtraConstant],
    annotations: &mut Vec<String>,
) -> Option<()> {
    if !matches!(
        name,
        "RuntimeVisibleAnnotations" | "RuntimeInvisibleAnnotations"
    ) {
        return Some(());
    }
    let mut reader = ExtraReader::new(bytes);
    annotations.extend(parse_extra_annotations(&mut reader, cp)?);
    Some(())
}

fn class_extras(bytes: &[u8]) -> Option<ClassExtras> {
    let mut reader = ExtraReader::new(bytes);
    if reader.u4()? != 0xCAFE_BABE {
        return None;
    }
    reader.u2()?;
    reader.u2()?;
    let count = reader.u2()? as usize;
    let mut cp = vec![ExtraConstant::Other; count];
    let mut index = 1usize;
    while index < count {
        let tag = reader.u1()?;
        let entry = match tag {
            1 => {
                let len = reader.u2()? as usize;
                let bytes = reader.bytes(len)?;
                ExtraConstant::Utf8(String::from_utf8_lossy(bytes).into_owned())
            }
            3 => {
                let bytes = reader.bytes(4)?;
                ExtraConstant::Integer(i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
            }
            4 => {
                let bytes = reader.bytes(4)?;
                ExtraConstant::Float(f32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
            }
            5 => {
                let bytes = reader.bytes(8)?;
                ExtraConstant::Long(i64::from_be_bytes([
                    bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
                ]))
            }
            6 => {
                let bytes = reader.bytes(8)?;
                ExtraConstant::Double(f64::from_be_bytes([
                    bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
                ]))
            }
            7 => ExtraConstant::Class(reader.u2()?),
            8 => ExtraConstant::StringRef(reader.u2()?),
            16 => {
                reader.u2()?;
                ExtraConstant::Other
            }
            19 | 20 => {
                reader.u2()?;
                ExtraConstant::Other
            }
            9 | 10 | 11 | 12 | 17 | 18 => {
                reader.u2()?;
                reader.u2()?;
                ExtraConstant::Other
            }
            15 => {
                reader.u1()?;
                reader.u2()?;
                ExtraConstant::Other
            }
            _ => return None,
        };
        if index < cp.len() {
            cp[index] = entry;
        }
        if matches!(tag, 5 | 6) {
            index += 1;
        }
        index += 1;
    }
    reader.u2()?; // access
    reader.u2()?; // this
    reader.u2()?; // super
    let interfaces = reader.u2()? as usize;
    for _ in 0..interfaces {
        reader.u2()?;
    }
    let mut extras = ClassExtras {
        annotations: Vec::new(),
        fields: HashMap::new(),
        methods: HashMap::new(),
    };
    let fields = reader.u2()? as usize;
    for _ in 0..fields {
        reader.u2()?; // flags
        let name = extra_utf8(&cp, reader.u2()?)?;
        let descriptor = extra_utf8(&cp, reader.u2()?)?;
        let attr_count = reader.u2()? as usize;
        let mut field = FieldExtras {
            annotations: Vec::new(),
            constant: None,
        };
        for _ in 0..attr_count {
            let attr_name = extra_utf8(&cp, reader.u2()?)?;
            let len = reader.u4()? as usize;
            let bytes = reader.bytes(len)?;
            if attr_name == "ConstantValue"
                && let Some(const_index) = bytes
                    .get(0..2)
                    .map(|slice| u16::from_be_bytes([slice[0], slice[1]]))
            {
                field.constant = render_constant(&cp, &descriptor, const_index);
            }
            if attr_name == "Deprecated" && !field.annotations.iter().any(|a| a == "Deprecated") {
                field.annotations.push("Deprecated".to_owned());
            }
            collect_extra_annotations(&attr_name, bytes, &cp, &mut field.annotations);
        }
        if !field.annotations.is_empty() || field.constant.is_some() {
            extras.fields.insert(name, field);
        }
    }
    let methods = reader.u2()? as usize;
    for _ in 0..methods {
        reader.u2()?; // flags
        let name = extra_utf8(&cp, reader.u2()?)?;
        reader.u2()?; // descriptor
        let attr_count = reader.u2()? as usize;
        let mut annotations = Vec::new();
        for _ in 0..attr_count {
            let attr_name = extra_utf8(&cp, reader.u2()?)?;
            let len = reader.u4()? as usize;
            let bytes = reader.bytes(len)?;
            if attr_name == "Deprecated" && !annotations.iter().any(|a| a == "Deprecated") {
                annotations.push("Deprecated".to_owned());
            }
            collect_extra_annotations(&attr_name, bytes, &cp, &mut annotations);
        }
        if !annotations.is_empty() {
            extras.methods.insert(name, annotations);
        }
    }
    let class_attr_count = reader.u2()? as usize;
    for _ in 0..class_attr_count {
        let attr_name = extra_utf8(&cp, reader.u2()?)?;
        let len = reader.u4()? as usize;
        let bytes = reader.bytes(len)?;
        if attr_name == "Deprecated" && !extras.annotations.iter().any(|a| a == "Deprecated") {
            extras.annotations.push("Deprecated".to_owned());
        }
        collect_extra_annotations(&attr_name, bytes, &cp, &mut extras.annotations);
    }
    Some(extras)
}
