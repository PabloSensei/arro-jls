//! The debugger of arro-jls: LSP commands, a DAP server on loopback and a JDWP
//! client that drives a JVM the editor started.

#![allow(
    clippy::collapsible_if,
    clippy::collapsible_match,
    clippy::too_many_arguments,
    clippy::if_same_then_else,
    clippy::manual_inspect,
    clippy::manual_is_multiple_of,
    clippy::manual_strip,
    clippy::manual_unwrap_or_default,
    clippy::map_identity,
    clippy::match_like_matches_macro,
    clippy::needless_question_mark,
    clippy::needless_return,
    clippy::single_match,
    clippy::useless_conversion,
    clippy::useless_format,
    clippy::wrong_self_convention,
    clippy::bool_comparison,
    clippy::drain_collect,
    clippy::identity_op,
    clippy::io_other_error
)]
pub mod classwriter;
pub mod evaluate;
pub mod format;
pub mod names;
pub mod oracle;
pub mod protocol;
pub mod session;
pub mod sources;

use std::collections::HashMap;
use std::fs;
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

use session::SessionConfig;

const SKIPPED_DIRS: &[&str] = &[
    ".git",
    "target",
    "build",
    "out",
    "bin",
    "node_modules",
    ".idea",
    ".gradle",
    ".mvn",
    ".settings",
    "src-super",
];

#[derive(Clone)]
pub struct DebugManager {
    root: Arc<std::sync::RwLock<Option<PathBuf>>>,
}

impl Default for DebugManager {
    fn default() -> Self {
        Self::new()
    }
}

impl DebugManager {
    pub fn new() -> Self {
        Self {
            root: Arc::new(std::sync::RwLock::new(None)),
        }
    }

    pub fn set_root(&self, root: Option<PathBuf>) {
        *self.root.write().unwrap_or_else(|error| error.into_inner()) = root;
    }

    pub fn root(&self) -> Option<PathBuf> {
        self.root
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Runs a workspace/executeCommand request. An unknown command is an error.
    pub fn execute(&self, params: &Value) -> Result<Value, (i64, String)> {
        let command = params
            .get("command")
            .and_then(Value::as_str)
            .ok_or((-32602, "missing command".to_owned()))?;
        let arguments = params
            .get("arguments")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        match command {
            "vscode.java.startDebugSession" => self
                .start_debug_session()
                .map(|port| json!(port))
                .map_err(|message| (-32603, message)),
            "vscode.java.resolveMainClass" => Ok(self.resolve_main_class(&arguments)),
            _ => Err((-32602, format!("unknown command '{command}'"))),
        }
    }

    fn start_debug_session(&self) -> Result<u16, String> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .map_err(|error| format!("cannot listen for the debug client: {error}"))?;
        let port = listener
            .local_addr()
            .map_err(|error| format!("cannot read the debug listener address: {error}"))?
            .port();
        let root = self.root();
        std::thread::Builder::new()
            .name("arro-jls-dap-accept".to_owned())
            .spawn(move || accept_debug_client(listener, root))
            .map_err(|error| format!("cannot start the debug listener thread: {error}"))?;
        Ok(port)
    }

    fn resolve_main_class(&self, arguments: &[Value]) -> Value {
        let root = self.root();
        let Some(root) = root else {
            return json!([]);
        };
        let wanted = arguments.iter().find_map(|value| {
            let text = value.as_str()?;
            Some(uri_or_path_to_path(text))
        });
        let found = find_main_classes(&root);
        let entries: Vec<Value> = found
            .into_iter()
            .filter(|entry| match &wanted {
                Some(wanted) => sources::same_path(&entry.file_path, wanted),
                None => true,
            })
            .map(|entry| {
                json!({
                    "mainClass": entry.main_class,
                    "projectName": entry.project_name,
                    "filePath": entry.file_path.to_string_lossy().replace('\\', "/"),
                })
            })
            .collect();
        Value::Array(entries)
    }
}

fn accept_debug_client(listener: TcpListener, root: Option<PathBuf>) {
    crate::panic_guard::install_hook();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Ok((stream, _)) = listener.accept() else {
            return;
        };
        drop(listener);
        let _ = stream.set_nodelay(true);
        let config = SessionConfig {
            root,
            project: None,
        };
        if let Err(error) = session::spawn(stream, config) {
            eprintln!("arro-jls: cannot start the debug session: {error}");
        }
    }));
    let _ = outcome;
}

/// Whether a workspace/executeCommand request belongs to the debugger.
pub fn owns_command(params: &Value) -> bool {
    params
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(|command| command.starts_with("vscode.java."))
}

/// One candidate returned by `vscode.java.resolveMainClass`.
#[derive(Clone, Debug)]
pub struct MainEntry {
    pub main_class: String,
    pub project_name: String,
    pub file_path: PathBuf,
}

#[derive(Default)]
struct TypeScan {
    fqn: String,
    file: PathBuf,
    package: String,
    superclass: Option<String>,
    has_main: bool,
    is_interface: bool,
}

fn find_main_classes(root: &Path) -> Vec<MainEntry> {
    let mut files = Vec::new();
    collect_java_files(root, &mut files, 0);
    files.sort();
    let mut types: Vec<TypeScan> = Vec::new();
    for file in &files {
        let Ok(text) = fs::read_to_string(file) else {
            continue;
        };
        if text.len() > 4 * 1024 * 1024 {
            continue;
        }
        let parsed = crate::resilient::parse_repaired(&text);
        let Some(parsed) = parsed else {
            continue;
        };
        let unit = &parsed.unit;
        let package = unit
            .package()
            .map(|pkg| {
                pkg.name
                    .segments
                    .iter()
                    .map(|segment| segment.ident.name.as_str())
                    .collect::<Vec<_>>()
                    .join(".")
            })
            .unwrap_or_default();
        match &unit.kind {
            java_lang::ast::CompilationUnitKind::Ordinary { type_decls, .. } => {
                for decl in type_decls {
                    collect_type(decl, &package, "", file, &mut types);
                }
            }
            java_lang::ast::CompilationUnitKind::Compact(implicit) => {
                let name = file
                    .file_stem()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let fqn = if package.is_empty() {
                    name
                } else {
                    format!("{package}.{name}")
                };
                let has_main = implicit.members.iter().any(member_has_main);
                types.push(TypeScan {
                    fqn,
                    file: file.clone(),
                    package: package.clone(),
                    superclass: None,
                    has_main,
                    is_interface: false,
                });
            }
            _ => {}
        }
    }
    let by_fqn: HashMap<String, usize> = types
        .iter()
        .enumerate()
        .map(|(index, ty)| (ty.fqn.clone(), index))
        .collect();
    let project_name = root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut entries = Vec::new();
    for (index, ty) in types.iter().enumerate() {
        if ty.is_interface {
            continue;
        }
        if type_can_run_main(index, &types, &by_fqn) {
            entries.push(MainEntry {
                main_class: ty.fqn.clone(),
                project_name: project_name.clone(),
                file_path: ty.file.clone(),
            });
        }
    }
    entries
}

fn type_can_run_main(index: usize, types: &[TypeScan], by_fqn: &HashMap<String, usize>) -> bool {
    let mut current = index;
    for _ in 0..32 {
        let ty = &types[current];
        if ty.has_main {
            return true;
        }
        let Some(super_name) = ty.superclass.as_deref() else {
            return false;
        };
        let resolved = if super_name.contains('.') {
            super_name.to_owned()
        } else if ty.package.is_empty() {
            super_name.to_owned()
        } else {
            format!("{}.{super_name}", ty.package)
        };
        let Some(next) = by_fqn.get(&resolved) else {
            return false;
        };
        if *next == current {
            return false;
        }
        current = *next;
    }
    false
}

fn collect_type(
    decl: &java_lang::ast::TypeDecl,
    package: &str,
    outer: &str,
    file: &Path,
    out: &mut Vec<TypeScan>,
) {
    let qualify = |name: &str| -> String {
        let local = if outer.is_empty() {
            name.to_owned()
        } else {
            format!("{outer}${name}")
        };
        if package.is_empty() {
            local
        } else {
            format!("{package}.{local}")
        }
    };
    match decl {
        java_lang::ast::TypeDecl::Class(class) => {
            let fqn = qualify(&class.name.name);
            let has_main = class.body.declarations.iter().any(member_has_main);
            out.push(TypeScan {
                fqn: fqn.clone(),
                file: file.to_path_buf(),
                package: package.to_owned(),
                superclass: class
                    .extends_clause
                    .as_ref()
                    .map(|clause| type_name(&clause.supertype)),
                has_main,
                is_interface: false,
            });
            for member in &class.body.declarations {
                match member {
                    java_lang::ast::ClassBodyDecl::Class(inner) => collect_type(
                        &java_lang::ast::TypeDecl::Class(inner.clone()),
                        package,
                        &fqn,
                        file,
                        out,
                    ),
                    java_lang::ast::ClassBodyDecl::Interface(inner) => collect_type(
                        &java_lang::ast::TypeDecl::Interface(inner.clone()),
                        package,
                        &fqn,
                        file,
                        out,
                    ),
                    java_lang::ast::ClassBodyDecl::Enum(inner) => collect_type(
                        &java_lang::ast::TypeDecl::Enum(inner.clone()),
                        package,
                        &fqn,
                        file,
                        out,
                    ),
                    java_lang::ast::ClassBodyDecl::Record(inner) => collect_type(
                        &java_lang::ast::TypeDecl::Record(inner.clone()),
                        package,
                        &fqn,
                        file,
                        out,
                    ),
                    _ => {}
                }
            }
        }
        java_lang::ast::TypeDecl::Interface(interface) => {
            let fqn = qualify(&interface.name.name);
            let has_main = interface.body.members.iter().any(|member| match member {
                java_lang::ast::InterfaceMemberDecl::Method(method) => method_is_main(method),
                _ => false,
            });
            out.push(TypeScan {
                fqn: fqn.clone(),
                file: file.to_path_buf(),
                package: package.to_owned(),
                superclass: None,
                has_main,
                is_interface: true,
            });
        }
        java_lang::ast::TypeDecl::Enum(enum_decl) => {
            let fqn = qualify(&enum_decl.name.name);
            let has_main = enum_decl.body.members.iter().any(member_has_main);
            out.push(TypeScan {
                fqn: fqn.clone(),
                file: file.to_path_buf(),
                package: package.to_owned(),
                superclass: None,
                has_main,
                is_interface: false,
            });
        }
        java_lang::ast::TypeDecl::Record(record) => {
            let fqn = qualify(&record.name.name);
            let has_main = record.body.members.iter().any(|member| match member {
                java_lang::ast::RecordBodyDecl::Method(method) => method_is_main(method),
                _ => false,
            });
            out.push(TypeScan {
                fqn,
                file: file.to_path_buf(),
                package: package.to_owned(),
                superclass: Some("java.lang.Record".to_owned()),
                has_main,
                is_interface: false,
            });
        }
        _ => {}
    }
}

fn member_has_main(member: &impl MainMember) -> bool {
    member.main_method()
}

trait MainMember {
    fn main_method(&self) -> bool;
}

impl MainMember for java_lang::ast::ClassBodyDecl {
    fn main_method(&self) -> bool {
        match self {
            Self::Method(method) => method_is_main(method),
            _ => false,
        }
    }
}

impl MainMember for java_lang::ast::InterfaceMemberDecl {
    fn main_method(&self) -> bool {
        match self {
            Self::Method(method) => method_is_main(method),
            _ => false,
        }
    }
}

fn method_is_main(method: &java_lang::ast::MethodDecl) -> bool {
    if method.name.name != "main" {
        return false;
    }
    if !matches!(
        method.return_type,
        java_lang::ast::MethodReturnType::Void(_)
    ) {
        return false;
    }
    if has_modifier(&method.modifiers, false) {
        return false;
    }
    match method.params.as_slice() {
        [] => true,
        [param] => {
            let ty = match param {
                java_lang::ast::FormalParameter::Normal { ty, .. }
                | java_lang::ast::FormalParameter::VarArgs { ty, .. } => ty,
            };
            let text = type_name(ty);
            matches!(param, java_lang::ast::FormalParameter::VarArgs { .. })
                || text == "String[]"
                || text.ends_with("String[]")
        }
        _ => false,
    }
}

fn has_modifier(modifiers: &[java_lang::ast::Modifier], public: bool) -> bool {
    modifiers.iter().any(|modifier| match (modifier, public) {
        (java_lang::ast::Modifier::Public(_), true) => true,
        (java_lang::ast::Modifier::Private(_), false) => true,
        _ => false,
    })
}

fn type_name(ty: &java_lang::ast::Type) -> String {
    match ty {
        java_lang::ast::Type::Primitive(primitive) => primitive.kind.as_str().to_owned(),
        java_lang::ast::Type::Void(_) => "void".to_owned(),
        java_lang::ast::Type::Reference(reference) => match reference {
            java_lang::ast::ReferenceType::ClassOrInterfaceType(class) => {
                let mut name = class
                    .path
                    .segments
                    .iter()
                    .map(|segment| segment.ident.name.as_str())
                    .collect::<Vec<_>>()
                    .join(".");
                for segment in &class.path.segments {
                    if segment.args.is_some() {
                        name.clear();
                    }
                }
                name
            }
            java_lang::ast::ReferenceType::TypeVar(ident) => ident.name.clone(),
            java_lang::ast::ReferenceType::Array(array) => {
                format!("{}[]", type_name(&array.elem_type))
            }
        },
    }
}

fn collect_java_files(directory: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 16 || out.len() > 20_000 {
        return;
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if file_type.is_dir() {
            if SKIPPED_DIRS.contains(&name.as_str()) {
                continue;
            }
            collect_java_files(&path, out, depth + 1);
        } else if file_type.is_file()
            && path.extension().is_some_and(|ext| ext == "java")
            && name != "module-info.java"
        {
            out.push(path);
        }
    }
}

pub fn uri_or_path_to_path(text: &str) -> PathBuf {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix("file://") {
        let rest = rest.strip_prefix('/').unwrap_or(rest);
        let decoded = percent_decode(rest);
        // On Windows a drive letter follows the leading slash (`/C:/...`).
        if decoded.len() >= 2 && decoded.as_bytes()[1] == b':' {
            return PathBuf::from(decoded);
        }
        if cfg!(windows) {
            let decoded = format!("/{}", decoded.trim_start_matches('/'));
            return PathBuf::from(decoded);
        }
        return PathBuf::from(format!("/{decoded}"));
    }
    PathBuf::from(trimmed)
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(value) = u8::from_str_radix(&text[i + 1..i + 3], 16)
        {
            out.push(value);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
