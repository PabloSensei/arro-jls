//! Lombok annotation expansion without running Lombok or a JVM.
//!
//! The expansion inspects the Java AST and source text of an open/closed file
//! and adds the members Lombok would generate to the semantic model. Only
//! annotations imported from `lombok.*` are considered.
#![allow(
    clippy::type_complexity,
    clippy::too_many_arguments,
    clippy::collapsible_if,
    clippy::if_same_then_else,
    clippy::single_match,
    clippy::useless_format
)]

use std::path::Path;
use std::sync::{OnceLock, RwLock};

use java_lang::ast::{Annotation, ClassBodyDecl, ClassDecl, CompilationUnit, Modifier, TypeDecl};

use crate::java::SymbolKind;
use crate::model::{MemberType, SemanticModel, TypeInfo};

#[derive(Clone, Debug)]
pub struct Config {
    pub fluent: Option<bool>,
    pub chain: Option<bool>,
    pub prefixes: Vec<String>,
    pub no_is_prefix: bool,
    pub log_field_name: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            fluent: None,
            chain: None,
            prefixes: Vec::new(),
            no_is_prefix: false,
            log_field_name: "log".to_owned(),
        }
    }
}

fn config_lock() -> &'static RwLock<Config> {
    static CONFIG: OnceLock<RwLock<Config>> = OnceLock::new();
    CONFIG.get_or_init(|| RwLock::new(Config::default()))
}

pub fn config() -> Config {
    config_lock()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Loads `lombok.config` files from the filesystem hierarchy of `root`.
pub fn configure(root: &Path) {
    let mut files: Vec<std::path::PathBuf> = Vec::new();
    let mut current = Some(root);
    while let Some(dir) = current {
        let file = dir.join("lombok.config");
        if file.is_file() {
            files.push(file.clone());
            if std::fs::read_to_string(&file)
                .map(|text| {
                    text.lines().any(|line| {
                        line.trim()
                            .eq_ignore_ascii_case("config.stopBubbling = true")
                            || line.trim().eq_ignore_ascii_case("config.stopBubbling=true")
                    })
                })
                .unwrap_or(false)
            {
                break;
            }
        }
        current = dir.parent();
    }
    files.reverse();
    let mut config = Config::default();
    for file in files {
        if let Ok(text) = std::fs::read_to_string(&file) {
            apply_config_text(&mut config, &text);
        }
    }
    {
        let mut guard = config_lock().write().unwrap_or_else(|e| e.into_inner());
        *guard = config;
    }
}

fn apply_config_text(config: &mut Config, text: &str) {
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        match key.as_str() {
            "lombok.accessors.fluent" => config.fluent = parse_bool_text(value),
            "lombok.accessors.chain" => config.chain = parse_bool_text(value),
            "lombok.getter.noisprefix" => {
                config.no_is_prefix = parse_bool_text(value).unwrap_or(false)
            }
            "lombok.log.fieldname" => {
                if !value.is_empty() {
                    config.log_field_name = value.to_owned();
                }
            }
            "lombok.accessors.prefix" => {
                for prefix in value
                    .trim_matches(|ch| ch == '{' || ch == '}')
                    .split(',')
                    .map(|item| item.trim().trim_matches('"'))
                    .filter(|item| !item.is_empty())
                {
                    if !config.prefixes.iter().any(|known| known == prefix) {
                        config.prefixes.push(prefix.to_owned());
                    }
                }
            }
            _ => {}
        }
    }
    // Handle `+=` / `-=` prefixes from raw assignment lines.
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("lombok.accessors.prefix") {
            let original_rest = &line[line.len() - rest.len()..];
            let (op, value) = if let Some(v) = original_rest.strip_prefix("+=") {
                ("+", v)
            } else if let Some(v) = original_rest.strip_prefix("-=") {
                ("-", v)
            } else {
                continue;
            };
            let value = value.trim().trim_matches('"');
            if op == "+" {
                if !config.prefixes.iter().any(|p| p == value) {
                    config.prefixes.push(value.to_owned());
                }
            } else {
                config.prefixes.retain(|p| p != value);
            }
        }
    }
}

fn parse_bool_text(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

#[derive(Clone, Debug)]
struct Ann {
    name: String,
    raw: String,
}

impl Ann {
    fn access(&self) -> Option<Access> {
        let raw = &self.raw;
        for (text, access) in [
            ("AccessLevel.NONE", Access::None),
            ("AccessLevel.PUBLIC", Access::Public),
            ("AccessLevel.PROTECTED", Access::Protected),
            ("AccessLevel.PACKAGE", Access::Package),
            ("AccessLevel.PRIVATE", Access::Private),
        ] {
            if raw.contains(text) {
                return Some(access);
            }
        }
        let lower = raw.to_ascii_lowercase();
        if lower.contains("access = \"none\"") || lower.contains("value = \"none\"") {
            return Some(Access::None);
        }
        None
    }

    fn string_arg(&self, key: &str) -> Option<String> {
        let bytes = self.raw.as_bytes();
        let mut search = 0usize;
        while let Some(found) = self.raw[search..].find(key) {
            let start = search + found;
            let after = start + key.len();
            let boundary_before = self.raw[..start]
                .chars()
                .next_back()
                .is_none_or(|ch| !ch.is_alphanumeric() && ch != '_');
            if !boundary_before {
                search = after;
                continue;
            }
            let rest = self.raw[after..].trim_start();
            let rest = rest.strip_prefix('=').unwrap_or(rest).trim_start();
            if let Some(rest) = rest.strip_prefix('"') {
                if let Some(end) = rest.find('"').filter(|_| true) {
                    return Some(rest[..end].to_owned());
                }
            }
            let _ = bytes;
            search = after;
        }
        None
    }

    fn string_list_arg(&self, key: &str) -> Option<Vec<String>> {
        let bytes = self.raw.as_bytes();
        let mut search = 0usize;
        while let Some(found) = self.raw[search..].find(key) {
            let start = search + found;
            let after = start + key.len();
            let boundary_before = self.raw[..start]
                .chars()
                .next_back()
                .is_none_or(|ch| !ch.is_alphanumeric() && ch != '_');
            let boundary_after = self.raw[after..]
                .chars()
                .next()
                .is_none_or(|ch| !ch.is_alphanumeric() && ch != '_');
            if !boundary_before || !boundary_after {
                search = after;
                continue;
            }
            let rest = self.raw[after..].trim_start();
            let rest = rest.strip_prefix('=').unwrap_or(rest).trim_start();
            if let Some(body) = rest.strip_prefix('{') {
                let end = body.find('}').unwrap_or(body.len());
                let mut result = Vec::new();
                let mut cursor = &body[..end];
                while let Some(open) = cursor.find('"') {
                    let after_open = &cursor[open + 1..];
                    let Some(close) = after_open.find('"') else {
                        break;
                    };
                    let value = after_open[..close].trim();
                    if !value.is_empty() {
                        result.push(value.to_owned());
                    }
                    cursor = &after_open[close + 1..];
                }
                if !result.is_empty() {
                    return Some(result);
                }
            } else if let Some(body) = rest.strip_prefix('"') {
                if let Some(end) = body.find('"') {
                    let value = body[..end].trim();
                    if !value.is_empty() {
                        return Some(vec![value.to_owned()]);
                    }
                }
            }
            let _ = bytes;
            search = after;
        }
        None
    }

    fn bool_arg(&self, key: &str) -> Option<bool> {
        let found = self.raw.find(key)?;
        let rest = self.raw[found + key.len()..].trim_start();
        let rest = rest.strip_prefix('=').unwrap_or(rest).trim_start();
        if rest.starts_with("true") {
            Some(true)
        } else if rest.starts_with("false") {
            Some(false)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Access {
    None,
    Public,
    Protected,
    Package,
    Private,
}

fn annotation_name(annotation: &Annotation) -> String {
    let path = annotation.path();
    path.segments
        .iter()
        .map(|segment| segment.ident.name.as_str())
        .collect::<Vec<_>>()
        .join(".")
}

fn collect_annotations(modifiers: &[Modifier], text: &str) -> Vec<Ann> {
    let mut result = Vec::new();
    for modifier in modifiers {
        if let Modifier::Annotation(annotation) = modifier {
            let full = annotation_name(annotation);
            let name = full.rsplit('.').next().unwrap_or(&full).to_owned();
            let span = annotation.span();
            let raw = text.get(span.start()..span.end()).unwrap_or("").to_owned();
            result.push(Ann { name, raw });
        }
    }
    result
}

fn find_ann<'a>(anns: &'a [Ann], name: &str) -> Option<&'a Ann> {
    anns.iter().find(|ann| ann.name == name)
}

fn has_ann(anns: &[Ann], name: &str) -> bool {
    anns.iter().any(|ann| ann.name == name)
}

fn uses_lombok(model: &SemanticModel) -> bool {
    model
        .import_decls
        .iter()
        .any(|import| import.path.starts_with("lombok."))
}

fn type_params_base(ty: &TypeInfo) -> String {
    if ty.type_params.is_empty() {
        String::new()
    } else {
        format!("<{}>", ty.type_params.join(", "))
    }
}

#[allow(clippy::too_many_arguments)]
fn make_member(
    name: &str,
    kind: SymbolKind,
    type_name: &str,
    type_display: &str,
    detail: String,
    name_start: usize,
    name_end: usize,
    is_static: bool,
    is_final: bool,
    access: Access,
) -> MemberType {
    MemberType {
        name: name.to_owned(),
        kind,
        type_name: type_name.to_owned(),
        type_display: type_display.to_owned(),
        detail,
        qualified_detail: None,
        name_start,
        name_end,
        is_static,
        is_final,
        type_params: Vec::new(),
        type_param_bounds: Vec::new(),
        is_abstract: false,
        is_default: false,
        is_private: access == Access::Private,
        is_public: access == Access::Public,
        is_protected: access == Access::Protected,
        is_deprecated: false,
        throws: Vec::new(),
    }
}

struct FieldInfo {
    member: MemberType,
    annotations: Vec<Ann>,
    initialized: bool,
}

fn is_boolean_display(display: &str) -> bool {
    matches!(display.trim(), "boolean" | "Boolean" | "java.lang.Boolean")
}

fn strip_prefix<'a>(name: &'a str, prefixes: &'a [String]) -> &'a str {
    let mut best: Option<&str> = None;
    for prefix in prefixes {
        if let Some(rest) = name.strip_prefix(prefix.as_str())
            && !rest.is_empty()
            && rest
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_uppercase())
        {
            best = Some(rest);
        }
    }
    best.unwrap_or(name)
}

fn capitalize(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

fn getter_name(
    field: &str,
    display: &str,
    class_cfg: &AccessorConfig,
    no_is_prefix: bool,
) -> String {
    let stripped = strip_prefix(field, &class_cfg.prefixes);
    if class_cfg.fluent {
        return stripped.to_owned();
    }
    let boolean = is_boolean_display(display);
    if boolean
        && !no_is_prefix
        && !(stripped.starts_with("is")
            && stripped
                .chars()
                .nth(2)
                .is_some_and(|ch| ch.is_ascii_uppercase()))
    {
        format!("is{}", capitalize(stripped))
    } else if boolean && stripped.starts_with("is") {
        stripped.to_owned()
    } else {
        format!("get{}", capitalize(stripped))
    }
}

fn setter_name(field: &str, class_cfg: &AccessorConfig) -> String {
    let stripped = strip_prefix(field, &class_cfg.prefixes);
    if class_cfg.fluent {
        stripped.to_owned()
    } else {
        format!("set{}", capitalize(stripped))
    }
}

#[derive(Clone)]
struct AccessorConfig {
    fluent: bool,
    chain: bool,
    no_is_prefix: bool,
    prefixes: Vec<String>,
}

fn apply_accessors(anns: &[Ann], mut result: AccessorConfig) -> AccessorConfig {
    if let Some(ann) = find_ann(anns, "Accessors") {
        if let Some(value) = ann.bool_arg("fluent") {
            result.fluent = value;
        }
        if let Some(value) = ann.bool_arg("chain") {
            result.chain = value;
        }
        if let Some(prefixes) = ann.string_list_arg("prefix") {
            result.prefixes = prefixes;
        }
    }
    result
}

fn class_accessors(class_anns: &[Ann], cfg: &Config) -> AccessorConfig {
    let base = AccessorConfig {
        fluent: cfg.fluent.unwrap_or(false),
        chain: cfg.chain.unwrap_or(false),
        no_is_prefix: cfg.no_is_prefix,
        prefixes: cfg.prefixes.clone(),
    };
    apply_accessors(class_anns, base)
}

fn has_method(ty: &TypeInfo, name: &str, params: usize) -> bool {
    ty.members.iter().any(|member| {
        member.kind == SymbolKind::Method
            && member.name == name
            && parameter_count(&member.detail) == params
    })
}

fn parameter_count(detail: &str) -> usize {
    let Some(open) = detail.find('(') else {
        return 0;
    };
    let Some(close) = detail.rfind(')') else {
        return 0;
    };
    if close <= open + 1 {
        return 0;
    }
    let inside = &detail[open + 1..close];
    let mut depth = 0i32;
    let mut count = 1usize;
    for ch in inside.chars() {
        match ch {
            '<' => depth += 1,
            '>' => depth = (depth - 1).max(0),
            ',' if depth == 0 => count += 1,
            _ => {}
        }
    }
    count
}

fn has_constructor(ty: &TypeInfo, params: usize) -> bool {
    ty.members.iter().any(|member| {
        member.kind == SymbolKind::Constructor && parameter_count(&member.detail) == params
    })
}

fn add_member_if_absent(model: &mut SemanticModel, type_index: usize, member: MemberType) {
    let exists = model.types[type_index].members.iter().any(|existing| {
        existing.name == member.name
            && existing.kind == member.kind
            && parameter_count(&existing.detail) == parameter_count(&member.detail)
    });
    if !exists {
        model.types[type_index].members.push(member);
    }
}

/// Expands Lombok annotations for every type declaration in the unit.
pub fn expand(model: &mut SemanticModel, unit: &CompilationUnit, text: &str) {
    if !uses_lombok(model) {
        return;
    }
    let cfg = config();
    let mut sneaky_spans = Vec::new();
    if let java_lang::ast::CompilationUnitKind::Ordinary { type_decls, .. } = &unit.kind {
        for decl in type_decls {
            process_decl(model, decl, text, &cfg, &mut sneaky_spans);
        }
    }
    model.has_lombok = true;
    model.sneaky_throws = !sneaky_spans.is_empty();
    model.sneaky_throw_spans = sneaky_spans;
}

fn process_decl(
    model: &mut SemanticModel,
    decl: &TypeDecl,
    text: &str,
    cfg: &Config,
    sneaky: &mut Vec<(usize, usize)>,
) {
    match decl {
        TypeDecl::Class(class) => process_class(model, class, text, cfg, sneaky),
        TypeDecl::Interface(_)
        | TypeDecl::Enum(_)
        | TypeDecl::Record(_)
        | TypeDecl::AnnotationType(_)
        | TypeDecl::Empty(_) => {}
    }
}

fn process_class(
    model: &mut SemanticModel,
    class: &ClassDecl,
    text: &str,
    cfg: &Config,
    sneaky: &mut Vec<(usize, usize)>,
) {
    let name_span = (class.name.span.start(), class.name.span.end());
    let Some(type_index) = model
        .types
        .iter()
        .position(|ty| ty.name_start == name_span.0 && ty.name_end == name_span.1)
    else {
        return;
    };
    let class_anns = collect_annotations(&class.modifiers, text);
    if class_anns.iter().any(|ann| ann.name == "SneakyThrows") {
        let span = class.span();
        sneaky.push((span.start(), span.end()));
    }
    let class_name = model.types[type_index].name.clone();
    let class_display = format!(
        "{}{}",
        class_name.rsplit('.').next().unwrap_or(&class_name),
        type_params_base(&model.types[type_index])
    );
    let class_base = class_name
        .rsplit('.')
        .next()
        .unwrap_or(&class_name)
        .to_owned();
    let type_params = model.types[type_index].type_params.clone();

    let mut fields: Vec<FieldInfo> = Vec::new();
    let mut nested_decls: Vec<&ClassBodyDecl> = Vec::new();
    for member in &class.body.declarations {
        match member {
            ClassBodyDecl::Field(field) => {
                let field_anns = collect_annotations(&field.modifiers, text);
                for declarator in &field.declarators {
                    let Some(ident) = &declarator.name else {
                        continue;
                    };
                    let Some(member) = model.types[type_index]
                        .members
                        .iter()
                        .find(|m| {
                            m.kind == SymbolKind::Field
                                && m.name_start == ident.span.start()
                                && m.name_end == ident.span.end()
                        })
                        .cloned()
                    else {
                        continue;
                    };
                    fields.push(FieldInfo {
                        member,
                        annotations: field_anns.clone(),
                        initialized: declarator.initializer.is_some(),
                    });
                }
            }
            ClassBodyDecl::Method(method) => {
                let anns = collect_annotations(&method.modifiers, text);
                if anns.iter().any(|ann| ann.name == "SneakyThrows") {
                    let span = method.span();
                    sneaky.push((span.start(), span.end()));
                }
            }
            ClassBodyDecl::Constructor(constructor) => {
                let anns = collect_annotations(&constructor.modifiers, text);
                if anns.iter().any(|ann| ann.name == "SneakyThrows") {
                    let span = constructor.span();
                    sneaky.push((span.start(), span.end()));
                }
            }
            ClassBodyDecl::Class(_) => nested_decls.push(member),
            _ => {}
        }
    }
    for nested in nested_decls {
        if let ClassBodyDecl::Class(inner) = nested {
            process_class(model, inner, text, cfg, sneaky);
        }
    }
    // Process nested interface/enum/record declarations recursively only for
    // their own nested classes; their Lombok handling is minor.
    for member in &class.body.declarations {
        match member {
            ClassBodyDecl::Class(inner) => {
                // Already processed above.
                let _ = inner;
            }
            _ => {}
        }
    }

    let class_accessors = class_accessors(&class_anns, cfg);
    let data = has_ann(&class_anns, "Data");
    let value = has_ann(&class_anns, "Value");
    let getter_class = has_ann(&class_anns, "Getter") || data || value;
    let setter_class = has_ann(&class_anns, "Setter") || data;
    let with_class = has_ann(&class_anns, "With");
    let class_getter_ann = find_ann(&class_anns, "Getter").cloned();
    let class_setter_ann = find_ann(&class_anns, "Setter").cloned();
    let utility = has_ann(&class_anns, "UtilityClass");
    let value_class = value;

    if utility {
        model.types[type_index].is_final = true;
        for member in &mut model.types[type_index].members {
            if member.kind == SymbolKind::Field || member.kind == SymbolKind::Method {
                member.is_static = true;
            }
        }
        add_member_if_absent(
            model,
            type_index,
            make_member(
                &class_base,
                SymbolKind::Constructor,
                &class_base,
                &class_base,
                format!("{class_base}()"),
                name_span.0,
                name_span.1,
                false,
                false,
                Access::Package,
            ),
        );
    }
    if value_class {
        model.types[type_index].is_final = true;
        for member in &mut model.types[type_index].members {
            if member.kind == SymbolKind::Field && !member.is_static {
                member.is_private = true;
                member.is_public = false;
                member.is_protected = false;
                member.is_final = true;
            }
        }
    }

    let no_is_prefix = class_accessors.no_is_prefix;

    // Accessors: getters, setters and withers.
    for field in &fields {
        let member = &field.member;
        if member.is_static || member.name.starts_with('$') || member.name.is_empty() {
            continue;
        }
        let field_getter = find_ann(&field.annotations, "Getter");
        let field_setter = find_ann(&field.annotations, "Setter");
        let field_with = find_ann(&field.annotations, "With");
        let getter_mode = if let Some(ann) = field_getter {
            Some(ann.access().unwrap_or(Access::Public))
        } else if getter_class {
            match class_getter_ann.as_ref().and_then(Ann::access) {
                Some(Access::None) => None,
                other => Some(other.unwrap_or(Access::Public)),
            }
        } else {
            None
        };
        let setter_mode = if let Some(ann) = field_setter {
            Some(ann.access().unwrap_or(Access::Public))
        } else if setter_class {
            match class_setter_ann.as_ref().and_then(Ann::access) {
                Some(Access::None) => None,
                other => Some(other.unwrap_or(Access::Public)),
            }
        } else {
            None
        };
        let with_mode = if let Some(ann) = field_with {
            Some(ann.access().unwrap_or(Access::Public))
        } else if with_class {
            Some(Access::Public)
        } else {
            None
        };
        let field_accessors = apply_accessors(&field.annotations, class_accessors.clone());
        if let Some(access) = getter_mode
            && access != Access::None
            && getter_mode.is_some()
            && !(value_class && !getter_class && false)
        {
            if !(value_class || getter_class || field_getter.is_some()) {
                continue;
            }
            let name = getter_name(
                &member.name,
                &member.type_display,
                &field_accessors,
                no_is_prefix,
            );
            let detail = format!("{} {}()", member.type_display, name);
            add_member_if_absent(
                model,
                type_index,
                make_member(
                    &name,
                    SymbolKind::Method,
                    &member.type_name,
                    &member.type_display,
                    detail,
                    member.name_start,
                    member.name_end,
                    false,
                    false,
                    access,
                ),
            );
        }
        if let Some(access) = setter_mode
            && access != Access::None
            && !value_class
            && !member.is_final
        {
            let name = setter_name(&member.name, &field_accessors);
            let (ret_name, ret_display) = if field_accessors.chain {
                (class_name.clone(), class_display.clone())
            } else {
                ("void".to_owned(), "void".to_owned())
            };
            let detail = format!(
                "{} {}({} {})",
                ret_display, name, member.type_display, member.name
            );
            add_member_if_absent(
                model,
                type_index,
                make_member(
                    &name,
                    SymbolKind::Method,
                    &ret_name,
                    &ret_display,
                    detail,
                    member.name_start,
                    member.name_end,
                    false,
                    false,
                    access,
                ),
            );
        }
        if let Some(access) = with_mode
            && access != Access::None
            && !member.is_final
            && !value_class
        {
            let stripped = strip_prefix(&member.name, &field_accessors.prefixes);
            let name = format!("with{}", capitalize(stripped));
            let detail = format!(
                "{} {}({} {})",
                class_display, name, member.type_display, member.name
            );
            add_member_if_absent(
                model,
                type_index,
                make_member(
                    &name,
                    SymbolKind::Method,
                    &class_name,
                    &class_display,
                    detail,
                    member.name_start,
                    member.name_end,
                    false,
                    false,
                    access,
                ),
            );
        }
    }

    // Constructors.
    let non_static: Vec<&FieldInfo> = fields
        .iter()
        .filter(|field| !field.member.is_static)
        .collect();
    let required: Vec<&FieldInfo> = non_static
        .iter()
        .copied()
        .filter(|field| {
            (field.member.is_final && !field.initialized) || has_ann(&field.annotations, "NonNull")
        })
        .collect();
    let all_args: Vec<&FieldInfo> = non_static
        .iter()
        .copied()
        .filter(|field| !(field.member.is_final && field.initialized))
        .collect();
    let explicit_ctor = model.types[type_index]
        .members
        .iter()
        .any(|m| m.kind == SymbolKind::Constructor && m.name_start != name_span.0);
    let ctor_annotation = find_ann(&class_anns, "NoArgsConstructor")
        .or_else(|| find_ann(&class_anns, "RequiredArgsConstructor"))
        .or_else(|| find_ann(&class_anns, "AllArgsConstructor"));
    let generate_no_args = has_ann(&class_anns, "NoArgsConstructor");
    let generate_required = has_ann(&class_anns, "RequiredArgsConstructor")
        || (data && !explicit_ctor && !generate_no_args && ctor_annotation.is_none());
    let generate_all = has_ann(&class_anns, "AllArgsConstructor")
        || (value
            && !explicit_ctor
            && !has_ann(&class_anns, "NoArgsConstructor")
            && !has_ann(&class_anns, "RequiredArgsConstructor"));
    let has_ctor_annotation = ctor_annotation.is_some();
    let mut add_ctor = |fields: &[&FieldInfo], anns: &[Ann]| {
        if fields.is_empty() {
            if has_constructor(&model.types[type_index], 0) {
                return;
            }
        } else if has_constructor(&model.types[type_index], fields.len()) {
            return;
        }
        let ann = anns.iter().find(|a| {
            matches!(
                a.name.as_str(),
                "NoArgsConstructor" | "RequiredArgsConstructor" | "AllArgsConstructor"
            )
        });
        let access = ann.and_then(Ann::access).unwrap_or(Access::Public);
        let static_name = ann.and_then(|a| a.string_arg("staticName"));
        let params: Vec<String> = fields
            .iter()
            .map(|field| format!("{} {}", field.member.type_display, field.member.name))
            .collect();
        let param_names: Vec<String> = fields.iter().map(|f| f.member.name.clone()).collect();
        let ctor_access = if static_name.is_some() {
            Access::Private
        } else {
            access
        };
        add_member_if_absent(
            model,
            type_index,
            make_member(
                &class_base,
                SymbolKind::Constructor,
                &class_base,
                &class_base,
                format!("{class_base}({})", params.join(", ")),
                name_span.0,
                name_span.1,
                false,
                false,
                ctor_access,
            ),
        );
        if let Some(static_name) = static_name {
            let detail = format!(
                "static {} {}({})",
                class_display,
                static_name,
                params.join(", ")
            );
            add_member_if_absent(
                model,
                type_index,
                make_member(
                    &static_name,
                    SymbolKind::Method,
                    &class_name,
                    &class_display,
                    detail,
                    name_span.0,
                    name_span.1,
                    true,
                    false,
                    access,
                ),
            );
        }
        let _ = param_names;
    };
    if generate_no_args && !has_ctor_annotation {
        let anns = vec![find_ann(&class_anns, "NoArgsConstructor").unwrap().clone()];
        add_ctor(&[], &anns);
    } else if generate_no_args {
        add_ctor(&[], &class_anns);
    }
    if generate_required {
        add_ctor(&required, &class_anns);
    }
    if generate_all {
        add_ctor(&all_args, &class_anns);
    }

    // toString / equals / hashCode.
    let to_string = has_ann(&class_anns, "ToString") || data || value;
    let equals_hash = has_ann(&class_anns, "EqualsAndHashCode") || data || value;
    if to_string && !has_method(&model.types[type_index], "toString", 0) {
        let detail = format!("String toString()");
        add_member_if_absent(
            model,
            type_index,
            make_member(
                "toString",
                SymbolKind::Method,
                "String",
                "String",
                detail,
                name_span.0,
                name_span.1,
                false,
                false,
                Access::Public,
            ),
        );
    }
    if equals_hash {
        if !has_method(&model.types[type_index], "equals", 1) {
            let detail = format!("boolean equals(Object other)");
            add_member_if_absent(
                model,
                type_index,
                make_member(
                    "equals",
                    SymbolKind::Method,
                    "boolean",
                    "boolean",
                    detail,
                    name_span.0,
                    name_span.1,
                    false,
                    false,
                    Access::Public,
                ),
            );
        }
        if !has_method(&model.types[type_index], "hashCode", 0) {
            let detail = format!("int hashCode()");
            add_member_if_absent(
                model,
                type_index,
                make_member(
                    "hashCode",
                    SymbolKind::Method,
                    "int",
                    "int",
                    detail,
                    name_span.0,
                    name_span.1,
                    false,
                    false,
                    Access::Public,
                ),
            );
        }
        if !model.types[type_index].is_final && !has_method(&model.types[type_index], "canEqual", 1)
        {
            let detail = format!("boolean canEqual(Object other)");
            add_member_if_absent(
                model,
                type_index,
                make_member(
                    "canEqual",
                    SymbolKind::Method,
                    "boolean",
                    "boolean",
                    detail,
                    name_span.0,
                    name_span.1,
                    false,
                    false,
                    Access::Protected,
                ),
            );
        }
    }

    // Logger fields.
    let log_annotations = [
        ("Slf4j", "org.slf4j.Logger"),
        ("XSlf4j", "org.slf4j.ext.XLogger"),
        ("Log", "java.util.logging.Logger"),
        ("Log4j", "org.apache.log4j.Logger"),
        ("Log4j2", "org.apache.logging.log4j.Logger"),
        ("CommonsLog", "org.apache.commons.logging.Log"),
        ("Flogger", "com.google.common.flogger.FluentLogger"),
        ("JBossLog", "org.jboss.logging.Logger"),
    ];
    for (ann_name, type_name) in log_annotations {
        if has_ann(&class_anns, ann_name) {
            let field_name = cfg.log_field_name.clone();
            let display = type_name.to_owned();
            let detail = format!("static final {} {}", type_name, field_name);
            add_member_if_absent(
                model,
                type_index,
                make_member(
                    &field_name,
                    SymbolKind::Field,
                    type_name,
                    &display,
                    detail,
                    name_span.0,
                    name_span.1,
                    true,
                    true,
                    Access::Package,
                ),
            );
        }
    }

    // Builders.
    let builder_ann = find_ann(&class_anns, "Builder");
    let super_builder_ann = find_ann(&class_anns, "SuperBuilder");
    if builder_ann.is_some() || super_builder_ann.is_some() {
        let is_super = super_builder_ann.is_some();
        let ann = if is_super {
            super_builder_ann.unwrap()
        } else {
            builder_ann.unwrap()
        };
        let builder_name = ann
            .string_arg("builderClassName")
            .unwrap_or_else(|| format!("{class_base}Builder"));
        let builder_method = ann
            .string_arg("builderMethodName")
            .unwrap_or_else(|| "builder".to_owned());
        let build_method = ann
            .string_arg("buildMethodName")
            .unwrap_or_else(|| "build".to_owned());
        let to_builder =
            ann.bool_arg("toBuilder").unwrap_or(false) || ann.raw.contains("toBuilder=true");
        let builder_display = format!(
            "{builder_name}{}",
            type_params_base(&model.types[type_index])
        );
        // All-args constructor for @Builder if there is no explicit constructor.
        if !explicit_ctor
            && !has_ctor_annotation
            && !has_constructor(&model.types[type_index], all_args.len())
        {
            let params: Vec<String> = all_args
                .iter()
                .map(|f| format!("{} {}", f.member.type_display, f.member.name))
                .collect();
            add_member_if_absent(
                model,
                type_index,
                make_member(
                    &class_base,
                    SymbolKind::Constructor,
                    &class_base,
                    &class_base,
                    format!("{class_base}({})", params.join(", ")),
                    name_span.0,
                    name_span.1,
                    false,
                    false,
                    Access::Package,
                ),
            );
        }
        if !has_method(&model.types[type_index], &builder_method, 0) {
            let detail = format!("static {} {}()", builder_display, builder_method);
            add_member_if_absent(
                model,
                type_index,
                make_member(
                    &builder_method,
                    SymbolKind::Method,
                    &builder_name,
                    &builder_display,
                    detail,
                    name_span.0,
                    name_span.1,
                    true,
                    false,
                    Access::Public,
                ),
            );
        }
        if to_builder && !has_method(&model.types[type_index], "toBuilder", 0) {
            let detail = format!("{} toBuilder()", builder_display);
            add_member_if_absent(
                model,
                type_index,
                make_member(
                    "toBuilder",
                    SymbolKind::Method,
                    &builder_name,
                    &builder_display,
                    detail,
                    name_span.0,
                    name_span.1,
                    false,
                    false,
                    Access::Public,
                ),
            );
        }
        let builder_key = if model.package.is_empty() {
            format!("{class_name}.{builder_name}")
        } else {
            format!("{}.{}.{}", model.package, class_name, builder_name)
        };
        let mut builder_members: Vec<MemberType> = Vec::new();
        for field in &all_args {
            let member = &field.member;
            let is_singular = has_ann(&field.annotations, "Singular");
            if is_singular {
                let singular = singular_name(&member.name);
                let (type_display, elem_display) = singular_types(&member.type_display);
                let detail = format!("{} {}({} value)", builder_display, singular, elem_display);
                builder_members.push(make_member(
                    &singular,
                    SymbolKind::Method,
                    &builder_name,
                    &builder_display,
                    detail,
                    member.name_start,
                    member.name_end,
                    false,
                    false,
                    Access::Public,
                ));
                let detail = format!(
                    "{} {}({} values)",
                    builder_display, member.name, type_display
                );
                builder_members.push(make_member(
                    &member.name,
                    SymbolKind::Method,
                    &builder_name,
                    &builder_display,
                    detail,
                    member.name_start,
                    member.name_end,
                    false,
                    false,
                    Access::Public,
                ));
                let clear_name = format!("clear{}", capitalize(&member.name));
                let detail = format!("{} {}()", builder_display, clear_name);
                builder_members.push(make_member(
                    &clear_name,
                    SymbolKind::Method,
                    &builder_name,
                    &builder_display,
                    detail,
                    member.name_start,
                    member.name_end,
                    false,
                    false,
                    Access::Public,
                ));
            } else {
                let detail = format!(
                    "{} {}({} {})",
                    builder_display, member.name, member.type_display, member.name
                );
                builder_members.push(make_member(
                    &member.name,
                    SymbolKind::Method,
                    &builder_name,
                    &builder_display,
                    detail,
                    member.name_start,
                    member.name_end,
                    false,
                    false,
                    Access::Public,
                ));
            }
        }
        let build_detail = format!("{} {}()", class_display, build_method);
        builder_members.push(make_member(
            &build_method,
            SymbolKind::Method,
            &class_name,
            &class_display,
            build_detail,
            name_span.0,
            name_span.1,
            false,
            false,
            Access::Public,
        ));
        if !builder_name.is_empty() {
            let mut supertypes = Vec::new();
            let mut supertypes_full = Vec::new();
            if is_super
                && let Some(parent) = model
                    .types
                    .get(type_index)
                    .and_then(|ty| ty.supertypes_full.first())
                    .cloned()
            {
                let parent_base = parent.split('<').next().unwrap_or(&parent);
                let parent_builder = format!("{parent_base}Builder");
                supertypes.push(parent_builder.clone());
                supertypes_full.push(parent_builder);
            }
            model.types.push(TypeInfo {
                name: builder_name.clone(),
                kind: SymbolKind::Class,
                name_start: name_span.0,
                name_end: name_span.1,
                span_start: name_span.0,
                span_end: name_span.1,
                supertypes,
                supertypes_full,
                type_params: type_params.clone(),
                type_param_bounds: Vec::new(),
                members: builder_members,
                is_final: false,
                is_abstract: false,
                is_sealed: false,
                is_non_sealed: false,
                is_static_type: true,
                is_public: true,
                is_protected: false,
                is_private: false,
            });
            let _ = builder_key;
        }
    }
}

fn singular_name(name: &str) -> String {
    if let Some(base) = name.strip_suffix("ies")
        && !base.is_empty()
    {
        return format!("{base}y");
    }
    if let Some(base) = name.strip_suffix("ses")
        && !base.is_empty()
    {
        return base.to_owned();
    }
    if let Some(base) = name.strip_suffix('s')
        && !base.is_empty()
    {
        return base.to_owned();
    }
    name.to_owned()
}

fn singular_types(display: &str) -> (String, String) {
    let base = display.split('<').next().unwrap_or(display).trim();
    if let Some(inner) = display
        .find('<')
        .and_then(|start| display.rfind('>').map(|end| display[start + 1..end].trim()))
    {
        if base.ends_with("Map") {
            if let Some((key, value)) = split_two(inner) {
                return (display.to_owned(), format!("{key}, {value}"));
            }
        }
        return (display.to_owned(), inner.to_owned());
    }
    (display.to_owned(), "Object".to_owned())
}

fn split_two(text: &str) -> Option<(&str, &str)> {
    let mut depth = 0i32;
    for (index, ch) in text.char_indices() {
        match ch {
            '<' => depth += 1,
            '>' => depth -= 1,
            ',' if depth == 0 => return Some((text[..index].trim(), text[index + 1..].trim())),
            _ => {}
        }
    }
    None
}

/// Returns whether a local declaration type is Lombok's `val`/`var`.
pub fn is_lombok_var(type_name: &str) -> bool {
    type_name == "val" || type_name == "var"
}
