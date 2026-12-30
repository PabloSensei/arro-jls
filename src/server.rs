//! LSP state and handlers. One thread owns the documents and the compact workspace
//! index; requests are answered immediately from the in-memory index.
#![allow(
    dead_code,
    clippy::type_complexity,
    clippy::too_many_arguments,
    clippy::collapsible_if,
    clippy::clone_on_copy,
    clippy::op_ref,
    clippy::option_map_unit_fn,
    clippy::obfuscated_if_else
)]

use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::builtins::{BuiltinIndex, BuiltinType, builtins};
use crate::comments;
use crate::formatter;
use crate::generate;
use crate::java::{self, JavaIndex, Symbol, SymbolKind, TokKind, Token};
use crate::javadoc::{self, DocComment};
use crate::model::{ImportInfo, SemanticModel, split_type_display};
use crate::overrides;
use crate::protocol::{error, notification, response};
use crate::text::{LineIndex, Position, Range};
use crate::types::TypeId;
use crate::unresolved;

#[path = "refactor/mod.rs"]
mod refactor;

const MAX_SCAN_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_COMPLETION_ITEMS: usize = 512;
const MAX_REFERENCES: usize = 2000;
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

fn declaration_fingerprint(document: &Document) -> Vec<(String, String)> {
    document
        .index
        .symbols
        .iter()
        .filter(|symbol| symbol.kind != SymbolKind::Local)
        .map(|symbol| (symbol.name.clone(), symbol.detail.clone()))
        .collect()
}

fn is_delimiter_cascade_issue(issue: &crate::java::Issue) -> bool {
    issue.message.starts_with("unclosed '")
        || issue.message.starts_with("mismatched '")
        || issue.message.starts_with("unexpected '")
}

fn attach_model_issue(index: &mut JavaIndex, issue: &crate::java::Issue) {
    if issue.message == "')' expected" {
        // The lightweight delimiter checker cascades when a closer is missing;
        // the parser already pinpointed the single missing token.
        index
            .issues
            .retain(|existing| !is_delimiter_cascade_issue(existing));
    }
    if !index
        .issues
        .iter()
        .any(|existing| existing.start == issue.start && existing.message == issue.message)
    {
        index.issues.push(issue.clone());
    }
}

#[derive(Clone)]
pub(crate) struct Document {
    path: Option<PathBuf>,
    text: String,
    lines: LineIndex,
    index: JavaIndex,
    model: Option<SemanticModel>,
    docs: Vec<DocComment>,
    version: Option<i64>,
    dirty: bool,
    model_issue: Option<crate::java::Issue>,
    model_workspace: bool,
}

/// Transient parsed source for closed workspace files, reused by all symbols
/// during a single code-lens/reference batch and dropped afterwards.
struct CachedSourceFile {
    text: String,
    lines: LineIndex,
    tokens: Vec<Token>,
}

fn cached_source_file<'a>(
    cache: &'a mut HashMap<PathBuf, CachedSourceFile>,
    path: &Path,
) -> Option<&'a CachedSourceFile> {
    if !cache.contains_key(path) {
        let text = fs::read_to_string(path).ok()?;
        let lines = LineIndex::new(&text);
        let tokens = java::tokenize(&text);
        cache.insert(
            path.to_path_buf(),
            CachedSourceFile {
                text,
                lines,
                tokens,
            },
        );
    }
    cache.get(path)
}

impl Document {
    fn new(uri: &str, text: String, version: Option<i64>, workspace_ready: bool) -> Self {
        let lines = LineIndex::new(&text);
        let mut index = java::parse(&text);
        // Make sure the embedded JDK index is loaded before semantic parsing
        // enables builtin-aware `var` inference.
        let _ = builtins();
        let parse = || {
            if workspace_ready {
                SemanticModel::parse_with_error_analyzed_with_workspace(&text)
            } else {
                SemanticModel::parse_with_error_analyzed(&text)
            }
        };
        let (model, model_issue) =
            crate::model::with_flow_analysis(|| crate::model::with_builtin_fallback(parse));
        if let Some(model) = &model {
            index.issues.extend(model.issues.iter().cloned());
        }
        if let Some(issue) = &model_issue {
            attach_model_issue(&mut index, issue);
        }
        index.issues.sort_by_key(|issue| (issue.start, issue.end));
        let path = uri_to_path(uri);
        let docs = javadoc::scan_javadocs(&text);
        Self {
            path,
            text,
            lines,
            index,
            model,
            docs,
            version,
            dirty: false,
            model_issue,
            model_workspace: workspace_ready,
        }
    }

    fn update(&mut self, changes: &[Value], workspace_ready: bool) {
        let old_text = self.text.clone();
        for change in changes {
            let Some(new_text) = change.get("text").and_then(Value::as_str) else {
                continue;
            };
            if let Some(range) = change
                .get("range")
                .and_then(|value| serde_json::from_value::<Range>(value.clone()).ok())
            {
                let start = self.lines.offset(&self.text, range.start);
                let end = self.lines.offset(&self.text, range.end);
                let (start, end) = (start.min(end), start.max(end));
                self.text.replace_range(start..end, new_text);
            } else {
                self.text = new_text.to_owned();
            }
            // A batch of incremental edits refers to the text after every earlier edit.
            self.lines = LineIndex::new(&self.text);
        }
        if crate::panic_guard::test_marker(&self.text) {
            panic!("test document update panic");
        }
        let new_index = java::parse(&self.text);
        let same_tokens = self.model_issue.is_none()
            && self.model_workspace == workspace_ready
            && self
                .model
                .as_ref()
                .is_some_and(|model| model.issues.is_empty() && model.repaired_spans.is_empty())
            && self.index.tokens.len() == new_index.tokens.len()
            && self
                .index
                .tokens
                .iter()
                .zip(&new_index.tokens)
                .all(|(old, new)| {
                    old == new
                        && old_text.get(old.start..old.end) == self.text.get(new.start..new.end)
                });
        self.index = new_index;
        let _ = builtins();
        if !same_tokens {
            let previous_model = self.model.take();
            let previous = previous_model
                .as_ref()
                .map(|model| (model, old_text.as_str()));
            let assume_broken = self.model_issue.is_some()
                || self.model.as_ref().is_some_and(|model| {
                    !model.issues.is_empty() || !model.repaired_spans.is_empty()
                });
            let parse = || {
                if assume_broken {
                    SemanticModel::parse_with_error_analyzed_incremental_broken(
                        &self.text,
                        previous,
                        workspace_ready,
                    )
                } else {
                    SemanticModel::parse_with_error_analyzed_incremental(
                        &self.text,
                        previous,
                        workspace_ready,
                    )
                }
            };
            let (model, model_issue) =
                crate::model::with_flow_analysis(|| crate::model::with_builtin_fallback(parse));
            drop(previous_model);
            self.model = model;
            self.model_issue = model_issue;
            self.model_workspace = workspace_ready;
        }
        if let Some(model) = &self.model {
            self.index.issues.extend(model.issues.iter().cloned());
        }
        if let Some(issue) = &self.model_issue {
            attach_model_issue(&mut self.index, issue);
        }
        self.index
            .issues
            .sort_by_key(|issue| (issue.start, issue.end));
        self.docs = javadoc::scan_javadocs(&self.text);
        self.dirty = true;
    }

    /// Re-parses the semantic model from scratch for the current text after a
    /// background verification found stale diagnostics.
    fn reparse_fresh(&mut self, workspace_ready: bool) {
        crate::typeenv::clear_workspace_class_info_cache();
        self.index = java::parse(&self.text);
        let _ = builtins();
        let parse = || {
            if workspace_ready {
                SemanticModel::parse_with_error_analyzed_with_workspace(&self.text)
            } else {
                SemanticModel::parse_with_error_analyzed(&self.text)
            }
        };
        let (model, model_issue) =
            crate::model::with_flow_analysis(|| crate::model::with_builtin_fallback(parse));
        if let Some(model) = &model {
            self.index.issues.extend(model.issues.iter().cloned());
        }
        if let Some(issue) = &model_issue {
            attach_model_issue(&mut self.index, issue);
        }
        self.index
            .issues
            .sort_by_key(|issue| (issue.start, issue.end));
        self.model = model;
        self.model_issue = model_issue;
        self.model_workspace = workspace_ready;
    }

    /// Re-parses the semantic model after project-wide types became available.
    fn reparse_model(&mut self) {
        crate::typeenv::clear_workspace_class_info_cache();
        self.index = java::parse(&self.text);
        let _ = builtins();
        let (model, model_issue) = crate::model::with_flow_analysis(|| {
            crate::model::with_builtin_fallback(|| {
                SemanticModel::parse_with_error_analyzed_with_workspace(&self.text)
            })
        });
        if let Some(model) = &model {
            self.index.issues.extend(model.issues.iter().cloned());
        }
        if let Some(issue) = &model_issue {
            attach_model_issue(&mut self.index, issue);
        }
        self.index
            .issues
            .sort_by_key(|issue| (issue.start, issue.end));
        self.model = model;
        self.model_issue = model_issue;
        self.model_workspace = true;
    }
}

#[derive(Clone)]
struct WorkspaceSymbol {
    name: String,
    kind: SymbolKind,
    detail: String,
    selection_range: Range,
    container: Option<String>,
    start: usize,
    end: usize,
    name_start: usize,
    name_end: usize,
    supertypes: Vec<String>,
}

struct WorkspaceFile {
    uri: String,
    path: PathBuf,
    package: String,
    symbols: Vec<WorkspaceSymbol>,
    /// Compact semantic model parsed for closed workspace files.
    semantics: Option<Arc<SemanticModel>>,
}

struct ScanOutput {
    files: Vec<WorkspaceFile>,
    foreign: Vec<crate::foreign::ForeignFile>,
}

#[derive(Clone)]
struct Location {
    uri: String,
    range: Range,
}

#[derive(Clone)]
struct Target {
    name: String,
    kind: SymbolKind,
    detail: String,
    uri: String,
    path: Option<PathBuf>,
    name_range: Range,
    container: Option<String>,
    package: String,
    /// Byte range of the declaring type when the target is a member.
    owner_range: Option<(usize, usize)>,
    /// Lexical scope range for local variables/parameters.
    search_range: Option<(usize, usize)>,
    /// Byte range of a local declaration's name for identity checks.
    local_decl: Option<(usize, usize)>,
    /// True for embedded JDK signature entries (no source file to open).
    is_builtin: bool,
}

#[derive(Clone, Debug)]
enum ImportLayoutEntry {
    EmptyLine,
    Package { name: String, static_import: bool },
}

#[derive(Clone, Debug)]
struct ImportSettings {
    order: Vec<String>,
    threshold: usize,
    static_threshold: usize,
    packages_on_demand: HashSet<String>,
    layout: Vec<ImportLayoutEntry>,
}

impl Default for ImportSettings {
    fn default() -> Self {
        Self {
            order: Vec::new(),
            threshold: 99,
            static_threshold: 99,
            packages_on_demand: HashSet::new(),
            layout: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
struct ServerSettings {
    background_diagnostics: bool,
    code_lens: bool,
    inlay_hints: bool,
    unresolved_diagnostics: bool,
    code_vision_usages: bool,
    code_vision_implementations: bool,
    inlay_parameter_names: String,
    inlay_types: bool,
    completion_postfix: bool,
    filtered_types: Vec<String>,
    completion_import_order: Vec<String>,
    inspections: HashMap<String, String>,
    imports: ImportSettings,
}

impl Default for ServerSettings {
    fn default() -> Self {
        Self {
            background_diagnostics: true,
            code_lens: true,
            inlay_hints: true,
            unresolved_diagnostics: true,
            code_vision_usages: true,
            code_vision_implementations: true,
            inlay_parameter_names: "all".to_owned(),
            inlay_types: true,
            completion_postfix: true,
            filtered_types: Vec::new(),
            completion_import_order: Vec::new(),
            inspections: HashMap::new(),
            imports: ImportSettings::default(),
        }
    }
}

fn config_bool(settings: &Value, names: &[&str]) -> Option<bool> {
    for prefix in ["", "arro", "java", "arroJls"] {
        for name in names {
            let pointer = if prefix.is_empty() {
                format!("/{name}")
            } else {
                format!("/{prefix}/{name}")
            };
            if let Some(value) = settings.pointer(&pointer) {
                if let Some(enabled) = value.as_bool() {
                    return Some(enabled);
                }
                if let Some(enabled) = value.get("enabled").and_then(Value::as_bool) {
                    return Some(enabled);
                }
            }
        }
    }
    None
}

fn config_value<'a>(settings: &'a Value, names: &[&str]) -> Option<&'a Value> {
    for prefix in ["", "java", "arro", "arroJls"] {
        for name in names {
            let path = name.replace('.', "/");
            let pointer = if prefix.is_empty() {
                format!("/{path}")
            } else {
                format!("/{prefix}/{path}")
            };
            if let Some(value) = settings.pointer(&pointer)
                && !value.is_null()
            {
                return Some(value);
            }
        }
    }
    None
}

fn config_string(settings: &Value, names: &[&str]) -> Option<String> {
    config_value(settings, names)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn config_usize(settings: &Value, names: &[&str]) -> Option<usize> {
    let value = config_value(settings, names)?;
    value
        .as_u64()
        .map(|number| number as usize)
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
}

fn config_string_list(settings: &Value, names: &[&str]) -> Option<Vec<String>> {
    let value = config_value(settings, names)?;
    value.as_array().map(|items| {
        items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect()
    })
}

impl ServerSettings {
    fn from_value(settings: &Value) -> Self {
        let mut result = Self::default();
        if let Some(value) = config_bool(settings, &["backgroundDiagnostics"]) {
            result.background_diagnostics = value;
        }
        if let Some(value) = config_bool(settings, &["codeLens", "codeLensEnabled"]) {
            result.code_lens = value;
        }
        if let Some(value) = config_bool(settings, &["inlayHints", "inlayHintsEnabled"]) {
            result.inlay_hints = value;
        }
        if let Some(value) = config_bool(
            settings,
            &["unresolvedDiagnostics", "unresolvedDiagnosticsEnabled"],
        ) {
            result.unresolved_diagnostics = value;
        }
        if let Some(value) = config_bool(
            settings,
            &["codeVision.usages", "codeVision.usages.enabled"],
        ) {
            result.code_vision_usages = value;
        }
        if let Some(value) = config_bool(
            settings,
            &[
                "codeVision.implementations",
                "codeVision.implementations.enabled",
            ],
        ) {
            result.code_vision_implementations = value;
        }
        if let Some(value) = config_bool(
            settings,
            &[
                "inlayHintsSettings.types",
                "inlayHints.variableTypes.enabled",
            ],
        ) {
            result.inlay_types = value;
        }
        if let Some(value) = config_string(
            settings,
            &[
                "inlayHintsSettings.parameters",
                "inlayHints.parameterNames.enabled",
            ],
        ) {
            result.inlay_parameter_names = match value.to_ascii_lowercase().as_str() {
                "none" | "false" => "none".to_owned(),
                "literals" => "literals".to_owned(),
                "all" | "true" => "all".to_owned(),
                _ => result.inlay_parameter_names,
            };
        }
        if let Some(value) = config_bool(
            settings,
            &[
                "java.completion.postfix.enabled",
                "completion.postfix.enabled",
                "completionPostfix",
            ],
        ) {
            result.completion_postfix = value;
        }
        if let Some(values) = config_string_list(
            settings,
            &[
                "java.completion.filteredTypes",
                "completion.filteredTypes",
                "filteredTypes",
            ],
        ) {
            result.filtered_types = values;
        }
        if let Some(values) = config_string_list(
            settings,
            &[
                "java.completion.importOrder",
                "completion.importOrder",
                "importOrder",
            ],
        ) {
            result.completion_import_order = values.clone();
            if result.imports.order.is_empty() {
                result.imports.order = values;
            }
        }
        if let Some(value) = config_value(settings, &["inspections", "java.inspections"])
            && let Some(map) = value.as_object()
        {
            for (key, value) in map {
                if let Some(text) = value.as_str() {
                    result.inspections.insert(key.clone(), text.to_owned());
                } else if let Some(enabled) = value.as_bool() {
                    result.inspections.insert(
                        key.clone(),
                        if enabled { "warning" } else { "ignore" }.to_owned(),
                    );
                } else if let Some(enabled) = value.get("enabled").and_then(Value::as_bool) {
                    result.inspections.insert(
                        key.clone(),
                        if enabled { "warning" } else { "ignore" }.to_owned(),
                    );
                }
            }
        }
        if let Some(value) = config_usize(
            settings,
            &[
                "importOnDemandThreshold",
                "java.importOnDemandThreshold",
                "imports.threshold",
            ],
        ) {
            result.imports.threshold = value.max(1);
        }
        if let Some(value) = config_usize(
            settings,
            &[
                "staticImportOnDemandThreshold",
                "java.staticImportOnDemandThreshold",
                "imports.staticThreshold",
            ],
        ) {
            result.imports.static_threshold = value.max(1);
        }
        if let Some(values) = config_string_list(
            settings,
            &[
                "packagesToUseImportOnDemand",
                "java.packagesToUseImportOnDemand",
                "imports.packagesOnDemand",
            ],
        ) {
            result.imports.packages_on_demand = values.into_iter().collect();
        }
        if let Some(layout) = config_value(
            settings,
            &["importLayout", "java.importLayout", "imports.layout"],
        )
        .and_then(Value::as_array)
        {
            for entry in layout {
                if entry.get("emptyLine").is_some() {
                    result.imports.layout.push(ImportLayoutEntry::EmptyLine);
                } else if let Some(name) = entry.get("name").and_then(Value::as_str) {
                    result.imports.layout.push(ImportLayoutEntry::Package {
                        name: name.to_owned(),
                        static_import: entry
                            .get("static")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    });
                }
            }
        }
        result
    }

    /// Severity of a diagnostic by the JDT compiler problem suffix (`unusedImport`),
    /// from the `.prefs`-style choices as plain `"inspections"` settings.
    fn inspection_severity(&self, suffix: &str, default: u64) -> Option<u64> {
        let full = format!("org.eclipse.jdt.core.compiler.problem.{suffix}");
        let value = self
            .inspections
            .get(&full)
            .or_else(|| self.inspections.get(suffix))?;
        match value.trim().to_ascii_lowercase().as_str() {
            "ignore" | "off" | "false" | "disabled" => None,
            "error" | "true" => Some(1),
            "warning" => Some(2),
            "info" | "information" => Some(3),
            _ => Some(default),
        }
    }

    fn import_group_rank(&self, package: &str) -> usize {
        for (index, group) in self.imports.order.iter().enumerate() {
            if !group.is_empty() && (package == group || package.starts_with(&format!("{group}.")))
            {
                return index;
            }
        }
        self.imports.order.len()
    }

    fn type_is_filtered(&self, package: &str, name: &str) -> bool {
        let fqn = if package.is_empty() {
            name.to_owned()
        } else {
            format!("{package}.{name}")
        };
        self.filtered_types.iter().any(|pattern| {
            if let Some(prefix) = pattern.strip_suffix(".*") {
                fqn == prefix || fqn.starts_with(&format!("{prefix}."))
            } else {
                fqn == *pattern
            }
        })
    }
}

/// Events delivered to the main loop over one blocking channel.
pub(crate) enum Event {
    Client(Result<Value, String>),
    InputClosed,
    ScanReady,
    Background(crate::background::Result),
    Verified(crate::background::VerifyResult),
}

pub struct Server {
    open: HashMap<String, Arc<Document>>,
    root: Option<PathBuf>,
    files: Option<Vec<WorkspaceFile>>,
    scan_receiver: Option<Receiver<ScanOutput>>,
    scanned_files: Option<ScanOutput>,
    hierarchical_symbols: bool,
    shutdown: bool,
    debug: bool,
    semantic_token_cache: HashMap<String, (String, Vec<u32>)>,
    code_lens_cache: HashMap<String, (u64, Value)>,
    member_completion_cache: HashMap<(TypeId, bool, u64, String), Option<Vec<Value>>>,
    next_semantic_token_id: u64,
    watch_registration: bool,
    watch_registered: bool,
    settings: ServerSettings,
    format_options: formatter::FormatOptions,
    events: Sender<Event>,
    background: crate::background::Background,
    background_generation: u64,
    background_published: HashSet<String>,
    background_pending_empty: Vec<String>,
    /// Open documents were diagnosed before the workspace scan landed; full
    /// unresolved checks have to be published once the index is ready.
    diagnostics_stale: bool,
    /// Newest document version accepted for publication per open document.
    publication: crate::publication::PublicationJournal,
    /// Newest background request revision per URI; older worker results are
    /// discarded even when the file was reopened or closed in between.
    background_revisions: HashMap<String, u64>,
    open_job_generations: HashMap<String, u64>,
    next_open_job_generation: u64,
    next_background_revision: u64,
    /// Workspace paths changed on disk while the initial scan was running.
    dirty_disk_paths: HashSet<PathBuf>,
    verify_tokens: HashMap<String, u64>,
    next_verify_token: u64,
    verify_due: HashMap<String, Instant>,
    open_published: HashMap<String, (Option<i64>, Vec<Value>, bool)>,
    /// The debugger commands and sessions.
    debugger: crate::debug::DebugManager,
}

impl Server {
    pub fn new(events: Sender<Event>) -> Self {
        Self {
            open: HashMap::new(),
            root: None,
            files: None,
            scan_receiver: None,
            scanned_files: None,
            hierarchical_symbols: true,
            shutdown: false,
            debug: std::env::var_os("ARRO_JLS_DEBUG").is_some(),
            semantic_token_cache: HashMap::new(),
            code_lens_cache: HashMap::new(),
            member_completion_cache: HashMap::new(),
            next_semantic_token_id: 0,
            watch_registration: false,
            watch_registered: false,
            settings: ServerSettings::default(),
            format_options: formatter::FormatOptions::default(),
            background: crate::background::Background::new(events.clone()),
            events,
            background_generation: 0,
            background_published: HashSet::new(),
            background_pending_empty: Vec::new(),
            diagnostics_stale: false,
            publication: crate::publication::PublicationJournal::new(),
            background_revisions: HashMap::new(),
            open_job_generations: HashMap::new(),
            next_open_job_generation: 0,
            next_background_revision: 0,
            dirty_disk_paths: HashSet::new(),
            verify_tokens: HashMap::new(),
            next_verify_token: 0,
            verify_due: HashMap::new(),
            open_published: HashMap::new(),
            debugger: crate::debug::DebugManager::new(),
        }
    }

    pub fn was_shutdown(&self) -> bool {
        self.shutdown
    }

    /// Handles one JSON-RPC message, containing panics so one request or
    /// notification cannot terminate the server. Returns false when it should exit.
    pub fn handle(&mut self, message: Value, send: &mut dyn FnMut(Value)) -> bool {
        let id = message.get("id").cloned();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.handle_inner(message, send)
        }));
        match result {
            Ok(keep_running) => keep_running,
            Err(_) => {
                self.recover_after_panic();
                if let Some(id) = id {
                    send(error(id, -32603, "internal error"));
                }
                true
            }
        }
    }

    fn recover_after_panic(&mut self) {
        crate::typeenv::clear_workspace_classes();
        crate::types::reset_store();
        self.member_completion_cache.clear();
        self.semantic_token_cache.clear();
        self.code_lens_cache.clear();
        self.open_published.clear();
        self.background_pending_empty.clear();
        let workspace_known = self.files.is_some();
        let uris: Vec<String> = self.open.keys().cloned().collect();
        self.next_open_job_generation = self.next_open_job_generation.wrapping_add(1);
        for uri in uris {
            if let Some(document) = self.open.get_mut(&uri) {
                Arc::make_mut(document).reparse_fresh(workspace_known);
            }
            self.open_job_generations
                .insert(uri.clone(), self.next_open_job_generation);
            self.update_cached_document(&uri);
        }
        for uri in self.open.keys().cloned().collect::<Vec<_>>() {
            self.schedule_verification(&uri);
        }
    }

    fn handle_inner(&mut self, message: Value, send: &mut dyn FnMut(Value)) -> bool {
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        if crate::panic_guard::test_hook_enabled() && method == "$/__arroTestPanic" {
            panic!("test request panic");
        }
        if self.debug {
            eprintln!("arro-jls: <- {method}");
        }
        let id = message.get("id").cloned();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        if method == "exit" {
            return false;
        }
        if method.is_empty() && (message.get("result").is_some() || message.get("error").is_some())
        {
            // Response to a server-initiated request (e.g. dynamic registration).
            return true;
        }
        if let Some(id) = id {
            let result = match method {
                "initialize" => Some(self.initialize(&params)),
                "shutdown" => {
                    self.shutdown = true;
                    Some(Value::Null)
                }
                "textDocument/hover" => Some(self.hover(&params)),
                "textDocument/definition" => Some(self.definition(&params)),
                "textDocument/references" => Some(self.references(&params)),
                "textDocument/prepareRename" => Some(self.prepare_rename(&params)),
                "textDocument/rename" => Some(self.rename(&params)),
                "textDocument/documentSymbol" => Some(self.document_symbol(&params)),
                "textDocument/completion" => Some(self.completion(&params)),
                "textDocument/signatureHelp" => Some(self.signature_help(&params)),
                "textDocument/codeAction" => Some(self.code_action(&params)),
                "textDocument/inlayHint" => Some(self.inlay_hints(&params)),
                "textDocument/documentLink" => Some(self.document_links(&params)),
                "textDocument/codeLens" => Some(self.code_lens(&params)),
                "textDocument/documentHighlight" => Some(self.document_highlight(&params)),
                "textDocument/formatting" => Some(self.formatting(&params)),
                "textDocument/foldingRange" => Some(self.folding_range(&params)),
                "textDocument/selectionRange" => Some(self.selection_range(&params)),
                "textDocument/prepareTypeHierarchy" => Some(self.prepare_type_hierarchy(&params)),
                "typeHierarchy/supertypes" => Some(self.type_hierarchy_supertypes(&params)),
                "typeHierarchy/subtypes" => Some(self.type_hierarchy_subtypes(&params)),
                "textDocument/implementation" => Some(self.implementation(&params)),
                "textDocument/typeDefinition" => Some(self.type_definition(&params)),
                "textDocument/semanticTokens/full" => Some(self.semantic_tokens(&params)),
                "textDocument/semanticTokens/full/delta" => {
                    Some(self.semantic_tokens_delta(&params))
                }
                "textDocument/semanticTokens/range" => Some(self.semantic_tokens_range(&params)),
                "textDocument/prepareCallHierarchy" => Some(self.prepare_call_hierarchy(&params)),
                "callHierarchy/incomingCalls" => Some(self.call_hierarchy_incoming(&params)),
                "callHierarchy/outgoingCalls" => Some(self.call_hierarchy_outgoing(&params)),
                "workspace/symbol" => Some(self.workspace_symbol(&params)),
                "workspace/executeCommand" if crate::debug::owns_command(&params) => {
                    match self.debugger.execute(&params) {
                        Ok(result) => {
                            self.flush_pending_diagnostics(send);
                            send(response(id, result));
                            return true;
                        }
                        Err((code, message)) => {
                            send(error(id, code, message.as_str()));
                            return true;
                        }
                    }
                }
                "workspace/executeCommand" => {
                    match refactor::execute_command(self, &params, send) {
                        Ok(result) => Some(result),
                        Err(message) => {
                            send(error(id, -32602, &message));
                            return true;
                        }
                    }
                }
                "completionItem/resolve" => Some(refactor::complete_resolve(self, &params)),
                "textDocument/rangeFormatting" => Some(refactor::range_formatting(self, &params)),
                "textDocument/onTypeFormatting" => {
                    Some(refactor::on_type_formatting(self, &params))
                }
                "textDocument/willRenameFiles" | "workspace/willRenameFiles" => {
                    Some(refactor::will_rename_files(self, &params))
                }
                _ if method.starts_with("java/") => {
                    match refactor::handle_request(self, method, &params, send) {
                        Ok(result) => Some(result),
                        Err((code, message)) => {
                            send(error(id, code, &message));
                            return true;
                        }
                    }
                }
                _ => {
                    send(error(id, -32601, "method not found"));
                    return true;
                }
            };
            self.flush_pending_diagnostics(send);
            send(response(id, result.unwrap_or(Value::Null)));
            return true;
        }
        match method {
            "initialized" => self.initialized(send),
            "textDocument/didOpen" => self.did_open(&params, send),
            "textDocument/didChange" => self.did_change(&params, send),
            "textDocument/didClose" => self.did_close(&params, send),
            "textDocument/didSave" => self.did_save(&params),
            "workspace/didChangeWatchedFiles" => self.did_change_watched_files(&params, send),
            "workspace/didChangeConfiguration" => self.did_change_configuration(&params, send),
            "$/cancelRequest" => {}
            _ => {}
        }
        true
    }

    /// Publishes the full unresolved diagnostics of the open documents once a request
    /// made the workspace scan land. The documents were diagnosed before the index
    /// existed; an editor that opens files right after `initialize` needs the update
    /// without editing them first.
    fn flush_pending_diagnostics(&mut self, send: &mut dyn FnMut(Value)) {
        if !self.diagnostics_stale {
            return;
        }
        self.diagnostics_stale = false;
        self.publish_open_diagnostics(true, send);
    }

    fn publish_open_document(
        &mut self,
        uri: &str,
        workspace_known: bool,
        send: &mut dyn FnMut(Value),
    ) {
        let version = match self.open.get(uri) {
            Some(document) => document.version,
            None => return,
        };
        let Some(document) = self.open.get(uri) else {
            return;
        };
        let mut params = document_diagnostics_params(
            uri,
            document,
            workspace_known,
            self.settings.unresolved_diagnostics,
            &self.settings.inspections,
        );
        if version.is_none() {
            params["version"] = Value::Null;
        }
        if !self.publication.admit(uri, version) {
            return;
        }
        let diagnostics = params
            .get("diagnostics")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        self.open_published
            .insert(uri.to_owned(), (version, diagnostics, true));
        send(notification("textDocument/publishDiagnostics", params));
    }

    fn publish_open_diagnostics(&mut self, workspace_known: bool, send: &mut dyn FnMut(Value)) {
        let uris: Vec<String> = self.open.keys().cloned().collect();
        for uri in uris {
            self.publish_open_document(&uri, workspace_known, send);
        }
    }

    fn schedule_verification(&mut self, uri: &str) {
        self.next_verify_token = self.next_verify_token.wrapping_add(1);
        let token = self.next_verify_token;
        self.verify_tokens.insert(uri.to_owned(), token);
        self.verify_due
            .insert(uri.to_owned(), Instant::now() + Duration::from_millis(400));
    }

    fn cancel_verification(&mut self, uri: &str) {
        self.verify_tokens.remove(uri);
        self.verify_due.remove(uri);
        self.open_published.remove(uri);
    }

    pub fn next_verify_timeout(&self) -> Option<Duration> {
        let now = Instant::now();
        self.verify_due
            .values()
            .map(|due| due.saturating_duration_since(now))
            .min()
    }

    pub fn fire_due_verifications(&mut self) {
        let now = Instant::now();
        let due: Vec<String> = self
            .verify_due
            .iter()
            .filter(|(_, at)| **at <= now)
            .map(|(uri, _)| uri.clone())
            .collect();
        for uri in due {
            self.verify_due.remove(&uri);
            let Some(token) = self.verify_tokens.get(&uri).copied() else {
                continue;
            };
            let Some(document) = self.open.get(&uri).cloned() else {
                continue;
            };
            let version = document.version;
            self.background.submit_verify(crate::background::VerifyJob {
                uri,
                document,
                workspace_known: self.files.is_some(),
                unresolved: self.settings.unresolved_diagnostics,
                inspections: self.settings.inspections.clone(),
                token,
                version,
            });
        }
    }

    pub fn on_verified_result(&mut self, result: crate::background::VerifyResult) -> Vec<Value> {
        if self.verify_tokens.get(&result.uri).copied() != Some(result.token) {
            return Vec::new();
        }
        let Some(document) = self.open.get(&result.uri) else {
            return Vec::new();
        };
        if document.version != result.version {
            return Vec::new();
        }
        let unchanged = matches!(
            self.open_published.get(&result.uri),
            Some((version, diagnostics, _))
                if *version == result.version && *diagnostics == result.diagnostics
        );
        if unchanged {
            if let Some(document) = self.open.get_mut(&result.uri) {
                let document = Arc::make_mut(document);
                if let Some(analysis) = document
                    .model
                    .as_mut()
                    .and_then(|model| model.analysis.as_mut())
                {
                    analysis.cache = None;
                }
            }
            return Vec::new();
        }
        let workspace_known = self.files.is_some();
        if let Some(document) = self.open.get_mut(&result.uri) {
            Arc::make_mut(document).reparse_fresh(workspace_known);
        } else {
            return Vec::new();
        }
        self.semantic_token_cache.remove(&result.uri);
        self.update_cached_document(&result.uri);
        let Some(document) = self.open.get(&result.uri) else {
            return Vec::new();
        };
        if document.version != result.version {
            return Vec::new();
        }
        let mut params = document_diagnostics_params(
            &result.uri,
            document,
            workspace_known,
            self.settings.unresolved_diagnostics,
            &self.settings.inspections,
        );
        if result.version.is_none() {
            params["version"] = Value::Null;
        }
        if !self.publication.admit(&result.uri, result.version) {
            return Vec::new();
        }
        let diagnostics = params
            .get("diagnostics")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        self.open_published
            .insert(result.uri.clone(), (result.version, diagnostics, true));
        vec![notification("textDocument/publishDiagnostics", params)]
    }

    fn schedule_open_diagnostics(&self, uri: &str, document: Arc<Document>, workspace_known: bool) {
        let Some(&generation) = self.open_job_generations.get(uri) else {
            return;
        };
        let version = document.version;
        self.background.submit_open(crate::background::OpenJob {
            uri: uri.to_owned(),
            document,
            workspace_known,
            unresolved: self.settings.unresolved_diagnostics,
            inspections: self.settings.inspections.clone(),
            generation,
            version,
        });
    }

    fn next_background_revision(&mut self, uri: &str) -> u64 {
        self.next_background_revision = self.next_background_revision.wrapping_add(1);
        let revision = self.next_background_revision;
        self.background_revisions.insert(uri.to_owned(), revision);
        revision
    }

    fn submit_background_files(&mut self, files: Vec<(String, PathBuf)>) {
        if files.is_empty() {
            return;
        }
        let generation = self.background_generation;
        let files: Vec<(String, PathBuf, u64)> = files
            .into_iter()
            .map(|(uri, path)| {
                let revision = self.next_background_revision(&uri);
                (uri, path, revision)
            })
            .collect();
        self.background.submit_files(
            generation,
            files,
            self.settings.unresolved_diagnostics,
            self.settings.inspections.clone(),
        );
    }

    fn initialized(&mut self, send: &mut dyn FnMut(Value)) {
        if !self.watch_registration || self.watch_registered || self.root.is_none() {
            return;
        }
        self.watch_registered = true;
        send(json!({
            "jsonrpc": "2.0",
            "id": "arro-jls-register-watchers",
            "method": "client/registerCapability",
            "params": {
                "registrations": [{
                    "id": "arro-jls-watched-files",
                    "method": "workspace/didChangeWatchedFiles",
                    "registerOptions": {
                        "watchers": [
                            {"globPattern": "**/*.java", "kind": 7},
                            {"globPattern": "**/*.kt", "kind": 7},
                            {"globPattern": "**/*.groovy", "kind": 7},
                            {"globPattern": "**/*.scala", "kind": 7},
                            {"globPattern": "**/pom.xml", "kind": 7},
                            {"globPattern": "**/build.gradle", "kind": 7},
                            {"globPattern": "**/build.gradle.kts", "kind": 7},
                            {"globPattern": "**/libs.versions.toml", "kind": 7},
                            {"globPattern": "**/.classpath", "kind": 7},
                            {"globPattern": "**/*.jar", "kind": 7}
                        ]
                    }
                }]
            }
        }));
    }

    fn did_change_configuration(&mut self, params: &Value, send: &mut dyn FnMut(Value)) {
        let settings = params.get("settings").unwrap_or(&Value::Null);
        self.settings = ServerSettings::from_value(settings);
        self.format_options = self
            .root
            .as_ref()
            .map(|root| formatter::read_project_options(root))
            .unwrap_or_default();
        apply_format_settings(&mut self.format_options, settings);
        if self.files.is_some() {
            self.start_background_full_diagnostics();
        }
        let workspace_known = self.files.is_some();
        self.publish_open_diagnostics(workspace_known, send);
    }

    fn initialize(&mut self, params: &Value) -> Value {
        self.hierarchical_symbols = params
            .pointer("/capabilities/textDocument/documentSymbol/hierarchicalDocumentSymbolSupport")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        self.watch_registration = params
            .pointer("/capabilities/workspace/didChangeWatchedFiles/dynamicRegistration")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.watch_registered = false;
        self.settings =
            ServerSettings::from_value(params.get("initializationOptions").unwrap_or(&Value::Null));
        let root = params
            .get("rootUri")
            .and_then(Value::as_str)
            .and_then(uri_to_path)
            .or_else(|| {
                params
                    .get("rootPath")
                    .and_then(Value::as_str)
                    .map(PathBuf::from)
            })
            .or_else(|| {
                params
                    .get("workspaceFolders")
                    .and_then(Value::as_array)
                    .and_then(|folders| folders.first())
                    .and_then(|folder| folder.get("uri"))
                    .and_then(Value::as_str)
                    .and_then(uri_to_path)
            });
        self.root = root;
        self.debugger.set_root(self.root.clone());
        self.files = None;
        self.scanned_files = None;
        self.scan_receiver = None;
        self.format_options = self
            .root
            .as_ref()
            .map(|root| formatter::read_project_options(root))
            .unwrap_or_default();
        apply_format_settings(
            &mut self.format_options,
            params.get("initializationOptions").unwrap_or(&Value::Null),
        );
        crate::semantic::clear();
        crate::foreign::clear();
        if let Some(root) = &self.root {
            crate::lombok::configure(root);
            let project = crate::project::detect(root);
            crate::builtins::configure_external(&project);
        }
        self.start_background_scan();
        if self.debug {
            eprintln!("arro-jls: initialize root={:?}", self.root);
        }
        json!({
            "capabilities": {
                "textDocumentSync": {
                    "openClose": true,
                    "change": 1,
                    "save": {"includeText": false}
                },
                "hoverProvider": true,
                "definitionProvider": true,
                "referencesProvider": true,
                "renameProvider": {"prepareProvider": true},
                "documentSymbolProvider": true,
                "workspaceSymbolProvider": true,
                "completionProvider": {
                    "triggerCharacters": [".", "@"],
                    "resolveProvider": true
                },
                "signatureHelpProvider": {
                    "triggerCharacters": ["(", ","]
                },
                "codeActionProvider": {
                    "codeActionKinds": [
                        "quickfix",
                        "refactor",
                        "refactor.extract",
                        "refactor.extract.variable",
                        "refactor.extract.constant",
                        "refactor.extract.field",
                        "refactor.extract.function",
                        "refactor.extract.interface",
                        "refactor.inline",
                        "refactor.change.signature",
                        "source.organizeImports",
                        "source.generate"
                    ]
                },
                "inlayHintProvider": true,
                "documentLinkProvider": {"resolveProvider": false},
                "codeLensProvider": {"resolveProvider": false},
                "documentHighlightProvider": true,
                "documentFormattingProvider": true,
                "documentRangeFormattingProvider": true,
                "documentOnTypeFormattingProvider": {
                    "firstTriggerCharacter": "}",
                    "moreTriggerCharacter": [";", "
        "]
                },
                "foldingRangeProvider": true,
                "selectionRangeProvider": true,
                "typeHierarchyProvider": true,
                "implementationProvider": true,
                "typeDefinitionProvider": true,
                "semanticTokensProvider": {
                    "legend": {
                        "tokenTypes": [
                            "namespace", "type", "class", "enum", "interface", "struct",
                            "typeParameter", "parameter", "variable", "property", "enumMember",
                            "event", "function", "method", "macro", "keyword", "modifier",
                            "comment", "string", "number", "regexp", "operator"
                        ],
                        "tokenModifiers": []
                    },
                    "full": {"delta": true},
                    "range": true
                },
                "callHierarchyProvider": true,
                "executeCommandProvider": {
                    "commands": refactor::advertised_commands()
                },
                "workspace": {
                    "workspaceEdit": {
                        "documentChanges": true,
                        "resourceOperations": ["create", "rename", "delete"]
                    },
                    "fileOperations": {
                        "willRename": {"filters": [
                            {"pattern": {"glob": "**/*.java"}}
                        ]}
                    }
                }
            },
            "serverInfo": {
                "name": "arro-jls",
                "version": env!("CARGO_PKG_VERSION")
            }
        })
    }

    fn did_open(&mut self, params: &Value, send: &mut dyn FnMut(Value)) {
        self.code_lens_cache.clear();
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return;
        };
        let text = params
            .pointer("/textDocument/text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let version = params
            .pointer("/textDocument/version")
            .and_then(Value::as_i64);
        let workspace_known = self.files.is_some();
        self.cancel_verification(uri);
        crate::typeenv::clear_workspace_class_info_cache();
        let mut document = Document::new(uri, text, version, workspace_known);
        if let Some(path) = &document.path
            && fs::read_to_string(path).ok().as_deref() != Some(document.text.as_str())
        {
            document.dirty = true;
        }
        let document = Arc::new(document);
        self.open.insert(uri.to_owned(), Arc::clone(&document));
        self.member_completion_cache.clear();
        self.next_open_job_generation = self.next_open_job_generation.wrapping_add(1);
        self.open_job_generations
            .insert(uri.to_owned(), self.next_open_job_generation);
        self.publication.opened(uri);
        // Opening invalidates a background check that may already be reading
        // the file, even if the document is closed again before it finishes.
        self.next_background_revision(uri);
        self.update_cached_document(uri);
        self.publish_open_document(uri, workspace_known, send);
    }

    fn did_change(&mut self, params: &Value, send: &mut dyn FnMut(Value)) {
        self.code_lens_cache.clear();
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return;
        };
        let version = params
            .pointer("/textDocument/version")
            .and_then(Value::as_i64);
        let Some(changes) = params.get("contentChanges").and_then(Value::as_array) else {
            return;
        };
        let workspace_known = self.files.is_some();
        let mut changed_type_names: HashSet<String> = self
            .open
            .get(uri)
            .and_then(|document| document.model.as_ref())
            .map(|model| {
                model
                    .types
                    .iter()
                    .map(|ty| ty.name.rsplit('.').next().unwrap_or(&ty.name).to_owned())
                    .collect()
            })
            .unwrap_or_default();
        let fingerprint_before = self
            .open
            .get(uri)
            .map(|document| declaration_fingerprint(document));
        let Some(document_arc) = self.open.get_mut(uri) else {
            return;
        };
        let document = Arc::make_mut(document_arc);
        document.update(changes, workspace_known);
        if let Some(model) = document.model.as_ref() {
            changed_type_names.extend(
                model
                    .types
                    .iter()
                    .map(|ty| ty.name.rsplit('.').next().unwrap_or(&ty.name).to_owned()),
            );
        }
        crate::builtins::invalidate_external_names(&changed_type_names);
        self.member_completion_cache.retain(|(ty, _, _, _), _| {
            crate::types::class_name(*ty)
                .is_none_or(|name| !changed_type_names.contains(name.as_ref()))
        });
        if version.is_some() {
            document.version = version;
        }
        // Only the changed document is re-parsed; the workspace cache is updated per file.
        let fingerprint_after = self
            .open
            .get(uri)
            .map(|document| declaration_fingerprint(document));
        self.update_cached_document(uri);
        if fingerprint_before != fingerprint_after {
            // A changed declaration (signature, field, type) invalidates the
            // cached workspace class shapes and the diagnostics of other open
            // documents that use it.
            crate::typeenv::clear_workspace_class_info_cache();
            if let Some(document) = self.open.get_mut(uri) {
                Arc::make_mut(document).reparse_fresh(workspace_known);
            }
            self.update_cached_document(uri);
            let others: Vec<String> = self
                .open
                .keys()
                .filter(|other| other.as_str() != uri)
                .cloned()
                .collect();
            for other in &others {
                if let Some(document) = self.open.get_mut(other) {
                    Arc::make_mut(document).reparse_model();
                }
            }
            for other in others {
                self.publish_open_document(&other, workspace_known, send);
            }
            self.schedule_affected_files(&changed_type_names);
        }
        let snapshot = self.open.get(uri).cloned();
        if let Some(snapshot) = snapshot {
            // Diagnostics run on a worker so a completion request never waits for them.
            self.schedule_open_diagnostics(uri, snapshot, workspace_known);
        }
        self.schedule_verification(uri);
    }

    fn did_save(&mut self, params: &Value) {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return;
        };
        let path = self
            .open
            .get(uri)
            .and_then(|document| document.path.clone())
            .or_else(|| uri_to_path(uri));
        let Some(path) = path else {
            return;
        };
        if self.files.is_none() {
            self.dirty_disk_paths.insert(path);
            return;
        }
        if let Some(document) = self.open.get(uri)
            && let Some(model) = document.model.as_ref()
        {
            let names: HashSet<String> = model
                .types
                .iter()
                .map(|ty| ty.name.rsplit('.').next().unwrap_or(&ty.name).to_owned())
                .collect();
            self.schedule_affected_files(&names);
        }
        if !self.open.contains_key(uri) {
            if let Some(file) = scan_single_file(&path) {
                let registration_uri = file.uri.clone();
                let semantics = file.semantics.clone();
                if let Some(files) = self.files.as_mut() {
                    upsert_workspace_file(files, file);
                }
                match semantics {
                    Some(model) => crate::semantic::register_file(&registration_uri, model),
                    None => crate::semantic::unregister_file(&registration_uri),
                }
            }
            if self.settings.background_diagnostics {
                self.submit_background_files(vec![(uri.to_owned(), path)]);
            }
        } else {
            self.update_cached_document(uri);
        }
    }

    fn did_close(&mut self, params: &Value, send: &mut dyn FnMut(Value)) {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return;
        };
        let Some(document) = self.open.remove(uri) else {
            return;
        };
        self.publication.closed(uri);
        self.open_job_generations.remove(uri);
        self.cancel_verification(uri);
        self.next_background_revision(uri);
        if self.files.is_none()
            && let Some(path) = &document.path
        {
            self.dirty_disk_paths.insert(path.clone());
        }
        self.code_lens_cache.clear();
        self.member_completion_cache.clear();
        if document.dirty {
            let changed_type_names: HashSet<String> = document
                .model
                .as_ref()
                .map(|model| {
                    model
                        .types
                        .iter()
                        .map(|ty| ty.name.rsplit('.').next().unwrap_or(&ty.name).to_owned())
                        .collect()
                })
                .unwrap_or_default();
            self.member_completion_cache.retain(|(ty, _, _, _), _| {
                crate::types::class_name(*ty)
                    .is_none_or(|name| !changed_type_names.contains(name.as_ref()))
            });
        }
        self.semantic_token_cache.remove(uri);
        if let Some(model) = document.model.as_ref() {
            let names: HashSet<String> = model
                .types
                .iter()
                .map(|ty| ty.name.rsplit('.').next().unwrap_or(&ty.name).to_owned())
                .collect();
            crate::builtins::invalidate_external_names(&names);
        }
        send(notification(
            "textDocument/publishDiagnostics",
            json!({"uri": uri, "diagnostics": []}),
        ));
        if self.open.is_empty() {
            crate::types::maybe_reset_store();
        }
        if let Some(path) = document.path.clone() {
            if self.files.is_some() && document.dirty {
                let scanned = scan_single_file(&path);
                if let Some(files) = self.files.as_mut() {
                    if let Some(pos) = files.iter().position(|file| file.path == path) {
                        match scanned {
                            Some(file) => files[pos] = file,
                            None => {
                                files.remove(pos);
                            }
                        }
                    } else if let Some(file) = scanned {
                        files.push(file);
                    }
                }
                let semantics = self.files.as_ref().and_then(|files| {
                    files
                        .iter()
                        .find(|file| file.path == path)
                        .and_then(|file| file.semantics.clone())
                });
                match semantics {
                    Some(model) => crate::semantic::register_file(uri, model),
                    None => crate::semantic::unregister_file(uri),
                }
            }
            if self.files.is_some() && self.settings.background_diagnostics {
                self.submit_background_files(vec![(uri.to_owned(), path)]);
            }
        }
    }

    fn did_change_watched_files(&mut self, params: &Value, send: &mut dyn FnMut(Value)) {
        self.code_lens_cache.clear();
        self.member_completion_cache.clear();
        let Some(changes) = params.get("changes").and_then(Value::as_array) else {
            self.files = None;
            self.scanned_files = None;
            crate::semantic::clear();
            crate::foreign::clear();
            return;
        };
        if changes.is_empty() {
            self.files = None;
            self.scanned_files = None;
            crate::semantic::clear();
            crate::foreign::clear();
            self.start_background_scan();
            return;
        }
        if changes
            .iter()
            .filter_map(|change| change.get("uri").and_then(Value::as_str))
            .filter_map(uri_to_path)
            .any(|path| is_project_metadata_path(&path))
        {
            self.files = None;
            self.scanned_files = None;
            crate::semantic::clear();
            crate::foreign::clear();
            if let Some(root) = &self.root {
                let project = crate::project::detect(root);
                crate::builtins::configure_external(&project);
            }
            self.start_background_scan();
            return;
        }
        let open_paths: HashSet<PathBuf> = self
            .open
            .values()
            .filter_map(|document| document.path.clone())
            .collect();
        if self.files.is_none() {
            for change in changes {
                if let Some(path) = change
                    .get("uri")
                    .and_then(Value::as_str)
                    .and_then(uri_to_path)
                {
                    self.dirty_disk_paths.insert(path);
                }
            }
            return;
        }
        let mut changed_files: Vec<(String, PathBuf)> = Vec::new();
        let mut foreign_changed = false;
        for change in changes {
            let Some(uri) = change.get("uri").and_then(Value::as_str) else {
                continue;
            };
            let Some(path) = uri_to_path(uri) else {
                continue;
            };
            let deleted = change.get("type").and_then(Value::as_u64) == Some(3);
            if crate::foreign::is_foreign_source(&path) {
                if deleted {
                    crate::foreign::remove_file(&path);
                    foreign_changed = true;
                } else if crate::foreign::is_source_path(&path) {
                    match crate::foreign::scan_file(&path) {
                        Some(file) => crate::foreign::upsert_file(file),
                        None => crate::foreign::remove_file(&path),
                    }
                    foreign_changed = true;
                }
                continue;
            }
            if open_paths.contains(&path) {
                continue;
            }
            let old_uri = self
                .files
                .as_ref()
                .and_then(|files| files.iter().find(|file| file.path == path))
                .map(|file| file.uri.clone());
            if deleted {
                if let Some(files) = self.files.as_mut()
                    && let Some(index) = files.iter().position(|file| file.path == path)
                {
                    files.remove(index);
                }
                crate::semantic::unregister_file(old_uri.as_deref().unwrap_or(uri));
                let removed_uri = old_uri.unwrap_or_else(|| uri.to_owned());
                self.next_background_revision(&removed_uri);
                self.background_pending_empty.push(removed_uri);
                continue;
            }
            match scan_single_file(&path) {
                Some(file) => {
                    let registration_uri = file.uri.clone();
                    let semantics = file.semantics.clone();
                    if let Some(files) = self.files.as_mut() {
                        if let Some(index) = files.iter().position(|file| file.path == path) {
                            files[index] = file;
                        } else {
                            files.push(file);
                        }
                    }
                    match semantics {
                        Some(model) => {
                            crate::semantic::register_file(&registration_uri, model);
                        }
                        None => crate::semantic::unregister_file(&registration_uri),
                    }
                }
                None => {
                    if let Some(files) = self.files.as_mut()
                        && let Some(index) = files.iter().position(|file| file.path == path)
                    {
                        files.remove(index);
                    }
                    crate::semantic::unregister_file(old_uri.as_deref().unwrap_or(uri));
                }
            }
            changed_files.push((uri.to_owned(), path));
        }
        if foreign_changed {
            let open_uris: Vec<String> = self.open.keys().cloned().collect();
            for open_uri in open_uris {
                if let Some(document) = self.open.get_mut(&open_uri) {
                    Arc::make_mut(document).reparse_model();
                }
            }
            self.publish_open_diagnostics(true, send);
            if self.files.is_some() && self.settings.background_diagnostics {
                self.start_background_full_diagnostics();
            }
        }
        if self.settings.background_diagnostics {
            self.submit_background_files(changed_files);
        }
    }

    fn update_cached_document(&mut self, uri: &str) {
        if self.files.is_none() {
            return;
        }
        let Some(document) = self.open.get(uri) else {
            return;
        };
        if document.path.is_none() {
            return;
        }
        let already_scanned = self
            .files
            .as_ref()
            .is_some_and(|files| files.iter().any(|file| file.uri == uri));
        if already_scanned
            && !document.dirty
            && let Some(path) = &document.path
            && fs::read_to_string(path).ok().as_deref() == Some(document.text.as_str())
        {
            // The scanned model already describes this unchanged file; replacing
            // it would make concurrent readers observe two equivalent models.
            return;
        }
        let workspace_file = workspace_file_from_document(uri, document);
        let semantics = workspace_file.semantics.clone();
        if let Some(files) = self.files.as_mut() {
            upsert_workspace_file(files, workspace_file);
        }
        match semantics {
            Some(model) => crate::semantic::register_file(uri, model),
            None => crate::semantic::unregister_file(uri),
        }
    }

    fn javadoc_for_target(&self, target: &Target) -> Option<String> {
        if target.is_builtin {
            return None;
        }
        if let Some(document) = self.open.get(&target.uri) {
            let name_start = document
                .lines
                .offset(&document.text, target.name_range.start);
            return javadoc::doc_for_declaration(&document.docs, &document.text, name_start)
                .map(|doc| javadoc::render_markdown(&doc.markdown));
        }
        let path = target.path.as_ref()?;
        let text = fs::read_to_string(path).ok()?;
        let lines = LineIndex::new(&text);
        let name_start = lines.offset(&text, target.name_range.start);
        let docs = javadoc::scan_javadocs(&text);
        javadoc::doc_for_declaration(&docs, &text, name_start)
            .map(|doc| javadoc::render_markdown(&doc.markdown))
    }

    /// Resolves the identifier under `offset` to a local symbol or workspace symbol.
    fn resolve_target(&mut self, uri: &str, offset: usize) -> Option<(Target, Range)> {
        let _ = self.workspace_files();
        if let Some(document) = self.open.get(uri)
            && let Some(token_index) =
                java::token_at(&document.index.tokens, &document.text, offset)
        {
            let token = document.index.tokens[token_index];
            let token_range = document.lines.range(&document.text, token.start, token.end);
            if let Some(target) =
                self.engine_target_for_token(uri, token.start, token.end, token_range.clone())
            {
                return Some((target, token_range));
            }
        }
        let (
            name,
            token_range,
            current_path,
            cur_pkg,
            cur_imports,
            target,
            qualified_type,
            qualified_display,
        ) = {
            let document = self.open.get(uri)?;
            let token_index = java::token_at(&document.index.tokens, &document.text, offset)?;
            let token = document.index.tokens[token_index];
            let name = java::token_text(&document.text, &token).to_owned();
            let token_range = document.lines.range(&document.text, token.start, token.end);
            let mut local_symbol = None;
            let mut qualified_type: Option<String> = None;
            let mut qualified_display: Option<String> = None;
            let mut member_detail: Option<String> = None;
            let in_import = document.model.as_ref().is_some_and(|model| {
                model
                    .import_decls
                    .iter()
                    .any(|import| token.start >= import.span_start && token.end <= import.span_end)
            });

            // Local variables and parameters from the semantic model take precedence.
            let semantic_target = document.model.as_ref().and_then(|model| {
                let local = model
                    .local_decl_at(token.start, token.end)
                    .or_else(|| model.resolve_local(&name, offset))?;
                Some(Target {
                    name: local.name.clone(),
                    kind: SymbolKind::Local,
                    detail: local.detail.clone(),
                    uri: uri.to_owned(),
                    path: document.path.clone(),
                    name_range: document.lines.range(
                        &document.text,
                        local.name_start,
                        local.name_end,
                    ),
                    container: if local.owner_type.is_empty() {
                        None
                    } else {
                        Some(local.owner_type.clone())
                    },
                    package: document.index.package.clone(),
                    owner_range: None,
                    search_range: Some((local.scope_start, local.scope_end)),
                    local_decl: Some((local.name_start, local.name_end)),
                    is_builtin: false,
                })
            });
            if semantic_target.is_none() && !in_import {
                // Member access `receiver.name`: use the receiver type when known.
                if token_index >= 2 && document.index.tokens[token_index - 1].kind == TokKind::Dot {
                    let dot_start = document.index.tokens[token_index - 1].start;
                    let previous = document.index.tokens[token_index - 2];
                    let receiver = (previous.kind == TokKind::Ident)
                        .then(|| java::token_text(&document.text, &previous));
                    let receiver_display = if let Some(receiver) = receiver {
                        if receiver == "this" {
                            innermost_type(&document.index, token.start)
                                .map(|index| document.index.symbols[index].name.clone())
                        } else {
                            document
                                .model
                                .as_ref()
                                .and_then(|model| {
                                    model.variable_type_display(receiver, token.start)
                                })
                                .or_else(|| {
                                    document
                                        .index
                                        .symbols
                                        .iter()
                                        .find(|symbol| {
                                            symbol.kind.is_type() && symbol.name == receiver
                                        })
                                        .map(|symbol| symbol.name.clone())
                                })
                                .or_else(|| {
                                    local_variable_type(
                                        &document.index.tokens,
                                        &document.text,
                                        receiver,
                                        token.start,
                                    )
                                })
                                .or_else(|| {
                                    if token_index >= 4
                                        && document.index.tokens[token_index - 3].kind
                                            == TokKind::Dot
                                        && document.index.tokens[token_index - 4].kind
                                            == TokKind::Ident
                                    {
                                        let qualifier = java::token_text(
                                            &document.text,
                                            &document.index.tokens[token_index - 4],
                                        );
                                        builtins().field_type(qualifier, receiver)
                                    } else {
                                        None
                                    }
                                })
                                .or_else(|| Some(receiver.to_owned()))
                        }
                    } else {
                        document.model.as_ref().and_then(|model| {
                            receiver_display_before_dot(document, model, dot_start)
                        })
                    };
                    let receiver_is_this = receiver == Some("this");
                    if let Some(receiver_display) = receiver_display {
                        let (receiver_base, _) =
                            crate::model::split_type_display(&receiver_display);
                        let receiver_base = receiver_base.to_owned();
                        if let Some(type_index) = document.index.symbols.iter().position(|symbol| {
                            symbol.kind.is_type() && symbol.name == receiver_base
                        }) {
                            if let Some(member_index) =
                                document.index.symbols.iter().position(|symbol| {
                                    symbol.parent == Some(type_index)
                                        && symbol.name == name
                                        && !symbol.kind.is_type()
                                })
                            {
                                local_symbol = Some(member_index);
                            } else if let Some(member_index) =
                                document.index.symbols.iter().position(|symbol| {
                                    symbol.parent == Some(type_index)
                                        && symbol.name == name
                                        && symbol.kind.is_type()
                                })
                            {
                                local_symbol = Some(member_index);
                            }
                        }
                        if local_symbol.is_none() {
                            if let Some(model) = &document.model {
                                if let Some(member) = model
                                    .members_with_inherited_for(&receiver_display)
                                    .into_iter()
                                    .find(|member| member.name == name && !member.kind.is_type())
                                {
                                    if let Some(index) =
                                        document.index.symbols.iter().position(|symbol| {
                                            symbol.name_start == member.name_start
                                                && symbol.name_end == member.name_end
                                        })
                                    {
                                        local_symbol = Some(index);
                                        member_detail = Some(merge_member_detail(
                                            &document.index.symbols[index].detail,
                                            &member.detail,
                                        ));
                                    }
                                }
                            }
                        }
                        if local_symbol.is_none() && !receiver_is_this {
                            qualified_type = Some(receiver_base.clone());
                            qualified_display = Some(receiver_display.clone());
                        }
                    }
                }
                if local_symbol.is_none() && qualified_type.is_none() {
                    local_symbol = resolve_local_symbol(
                        &document.index,
                        offset,
                        &name,
                        token.start,
                        token.end,
                    );
                }
            }
            let target = semantic_target.or_else(|| {
                local_symbol.map(|symbol_index| {
                    let symbol = &document.index.symbols[symbol_index];
                    Target {
                        name: symbol.name.clone(),
                        kind: symbol.kind,
                        detail: member_detail
                            .clone()
                            .unwrap_or_else(|| symbol.detail.clone()),
                        uri: uri.to_owned(),
                        path: document.path.clone(),
                        name_range: document.lines.range(
                            &document.text,
                            symbol.name_start,
                            symbol.name_end,
                        ),
                        container: symbol
                            .parent
                            .map(|parent| document.index.symbols[parent].name.clone()),
                        package: document.index.package.clone(),
                        owner_range: owner_type_range(&document.index, symbol_index),
                        search_range: None,
                        local_decl: None,
                        is_builtin: false,
                    }
                })
            });
            (
                name,
                token_range,
                document.path.clone(),
                document.index.package.clone(),
                document.index.imports.clone(),
                target,
                qualified_type,
                qualified_display,
            )
        };
        if let Some(target) = target {
            return Some((target, token_range));
        }
        if let Some((mut target, range)) = self.resolve_workspace_target(
            &name,
            current_path,
            &cur_pkg,
            &cur_imports,
            qualified_type.as_deref(),
            token_range,
        ) {
            if let Some(display) = qualified_display.as_deref()
                && let Some(detail) = self.substituted_member_detail(&target, display)
            {
                target.detail = merge_member_detail(&target.detail, &detail);
            }
            return Some((target, range));
        }
        if let Some(target) =
            self.resolve_foreign_target(uri, offset, qualified_type.as_deref(), token_range.clone())
        {
            return Some((target, token_range));
        }
        if let Some(model) = self
            .open
            .get(uri)
            .and_then(|document| document.model.as_ref())
            && let Some(target) = resolve_builtin_imported(
                model,
                &name,
                qualified_type.as_deref(),
                qualified_display.as_deref(),
                token_range,
            )
        {
            return Some((target, token_range));
        }
        if let Some(display) = qualified_display.as_deref()
            && let Some(target) = self.project_member_target(uri, &name, display, token_range)
        {
            return Some((target, token_range));
        }
        resolve_builtin_target(
            &name,
            qualified_type.as_deref(),
            qualified_display.as_deref(),
            token_range,
        )
    }

    fn engine_target_for_token(
        &self,
        uri: &str,
        start: usize,
        end: usize,
        token_range: Range,
    ) -> Option<Target> {
        let document = self.open.get(uri)?;
        let model = document.model.as_ref()?;
        let analysis = model.analysis.as_ref()?;
        if let Some(call) = analysis
            .calls
            .iter()
            .find(|call| call.name_start == start && call.name_end == end)
            && call.chosen.is_some()
        {
            let kind = if call.is_constructor {
                SymbolKind::Constructor
            } else {
                SymbolKind::Method
            };
            let (package, container) =
                engine_meta_target(&call.owner_key, &call.owner_package, &call.owner_name);
            let name_range = match call.origin {
                crate::typeenv::MemberOrigin::Doc => {
                    if let Some(span) = call.decl_name_span {
                        document.lines.range(&document.text, span.0, span.1)
                    } else {
                        token_range.clone()
                    }
                }
                crate::typeenv::MemberOrigin::Workspace => {
                    self.engine_workspace_range(&call.source_uri, call.decl_name_span, &token_range)
                }
                crate::typeenv::MemberOrigin::Builtin => token_range.clone(),
            };
            let owner_range = self.engine_owner_range(
                uri,
                call.origin,
                &call.source_uri,
                call.decl_name_span,
                &call.owner_key,
            );
            let preferred_doc_uri = if call.origin == crate::typeenv::MemberOrigin::Doc {
                crate::semantic::preferred_file_key_for_fqn(&call.owner_key)
                    .filter(|preferred| preferred != uri)
            } else {
                None
            };
            let target_uri = match call.origin {
                crate::typeenv::MemberOrigin::Doc => {
                    preferred_doc_uri.clone().unwrap_or_else(|| uri.to_owned())
                }
                crate::typeenv::MemberOrigin::Workspace => call.source_uri.clone(),
                crate::typeenv::MemberOrigin::Builtin => String::new(),
            };
            let target_path = match call.origin {
                crate::typeenv::MemberOrigin::Doc => preferred_doc_uri
                    .as_deref()
                    .and_then(uri_to_path)
                    .or_else(|| document.path.clone()),
                crate::typeenv::MemberOrigin::Workspace => uri_to_path(&call.source_uri),
                crate::typeenv::MemberOrigin::Builtin => None,
            };
            return Some(Target {
                name: call.name.clone(),
                kind,
                detail: call.display_signature(),
                uri: target_uri,
                path: target_path,
                name_range,
                container: Some(container),
                package,
                owner_range,
                search_range: None,
                local_decl: None,
                is_builtin: call.origin == crate::typeenv::MemberOrigin::Builtin,
            });
        }
        if let Some(field) = analysis
            .fields
            .iter()
            .find(|field| field.name_start == start && field.name_end == end)
        {
            let (package, container) =
                engine_meta_target(&field.owner_key, &field.owner_package, &field.owner_name);
            let name_range = match field.origin {
                crate::typeenv::MemberOrigin::Doc => {
                    if let Some(span) = field.decl_name_span {
                        document.lines.range(&document.text, span.0, span.1)
                    } else {
                        token_range.clone()
                    }
                }
                crate::typeenv::MemberOrigin::Workspace => self.engine_workspace_range(
                    &field.source_uri,
                    field.decl_name_span,
                    &token_range,
                ),
                crate::typeenv::MemberOrigin::Builtin => token_range.clone(),
            };
            let owner_range = self.engine_owner_range(
                uri,
                field.origin,
                &field.source_uri,
                field.decl_name_span,
                &field.owner_key,
            );
            let type_text = crate::types::render_type(field.ty);
            let member_detail = format!("{type_text} {}", field.name);
            let detail = if field.origin == crate::typeenv::MemberOrigin::Doc
                && let Some(span) = field.decl_name_span
                && let Some(symbol) = document.index.symbols.iter().find(|symbol| {
                    symbol.kind == SymbolKind::Field
                        && symbol.name_start == span.0
                        && symbol.name_end == span.1
                }) {
                merge_member_detail(&symbol.detail, &member_detail)
            } else {
                member_detail
            };
            let preferred_field_uri = if field.origin == crate::typeenv::MemberOrigin::Doc {
                crate::semantic::preferred_file_key_for_fqn(&field.owner_key)
                    .filter(|preferred| preferred != uri)
            } else {
                None
            };
            let target_uri = match field.origin {
                crate::typeenv::MemberOrigin::Doc => preferred_field_uri
                    .clone()
                    .unwrap_or_else(|| uri.to_owned()),
                crate::typeenv::MemberOrigin::Workspace => field.source_uri.clone(),
                crate::typeenv::MemberOrigin::Builtin => String::new(),
            };
            let target_path = match field.origin {
                crate::typeenv::MemberOrigin::Doc => preferred_field_uri
                    .as_deref()
                    .and_then(uri_to_path)
                    .or_else(|| document.path.clone()),
                crate::typeenv::MemberOrigin::Workspace => uri_to_path(&field.source_uri),
                crate::typeenv::MemberOrigin::Builtin => None,
            };
            return Some(Target {
                name: field.name.clone(),
                kind: SymbolKind::Field,
                detail,
                uri: target_uri,
                path: target_path,
                name_range,
                container: Some(container),
                package,
                owner_range,
                search_range: None,
                local_decl: None,
                is_builtin: field.origin == crate::typeenv::MemberOrigin::Builtin,
            });
        }
        None
    }

    fn engine_workspace_range(
        &self,
        source_uri: &str,
        decl_span: Option<(usize, usize)>,
        fallback: &Range,
    ) -> Range {
        if let Some(document) = self.open.get(source_uri) {
            if let Some((s, e)) = decl_span {
                return document.lines.range(&document.text, s, e);
            }
            return fallback.clone();
        }
        if let Some(file) = self
            .files
            .as_deref()
            .and_then(|files| files.iter().find(|file| file.uri == source_uri))
        {
            if let Some((s, e)) = decl_span {
                if let Some(symbol) = file
                    .symbols
                    .iter()
                    .find(|symbol| symbol.name_start == s && symbol.name_end == e)
                {
                    return symbol.selection_range.clone();
                }
                if let Ok(text) = fs::read_to_string(&file.path) {
                    let lines = LineIndex::new(&text);
                    return lines.range(&text, s, e);
                }
            }
        }
        if let Some(path) = uri_to_path(source_uri)
            && let Ok(text) = fs::read_to_string(&path)
            && let Some((s, e)) = decl_span
        {
            let lines = LineIndex::new(&text);
            return lines.range(&text, s, e);
        }
        fallback.clone()
    }

    fn engine_owner_range(
        &self,
        current_uri: &str,
        origin: crate::typeenv::MemberOrigin,
        source_uri: &str,
        decl_span: Option<(usize, usize)>,
        owner_key: &str,
    ) -> Option<(usize, usize)> {
        let (start, end) = decl_span?;
        match origin {
            crate::typeenv::MemberOrigin::Doc => {
                let document = self.open.get(current_uri)?;
                let model = document.model.as_ref()?;
                let owner_simple = owner_key.rsplit('.').next()?;
                model
                    .types
                    .iter()
                    .filter(|ty| {
                        ty.span_start <= start
                            && end <= ty.span_end
                            && (ty.name == owner_simple
                                || ty.name.rsplit('.').next() == Some(owner_simple))
                    })
                    .min_by_key(|ty| ty.span_end.saturating_sub(ty.span_start))
                    .map(|ty| (ty.span_start, ty.span_end))
            }
            crate::typeenv::MemberOrigin::Workspace => {
                let owner_simple = owner_key.rsplit('.').next()?;
                let files = self.files.as_deref()?;
                let file = files.iter().find(|file| file.uri == source_uri)?;
                file.symbols
                    .iter()
                    .filter(|symbol| {
                        symbol.kind.is_type()
                            && symbol.name == owner_simple
                            && symbol.start <= start
                            && end <= symbol.end
                    })
                    .min_by_key(|symbol| symbol.end.saturating_sub(symbol.start))
                    .map(|symbol| (symbol.start, symbol.end))
            }
            crate::typeenv::MemberOrigin::Builtin => None,
        }
    }

    fn engine_meta_target_for(
        owner_key: &str,
        package: &str,
        owner_name: &str,
    ) -> (String, String) {
        if !package.is_empty()
            && let Some(rest) = owner_key.strip_prefix(&format!("{package}."))
            && rest.contains('.')
        {
            return (String::new(), owner_key.to_owned());
        }
        (package.to_owned(), owner_name.to_owned())
    }

    fn project_member_target(
        &mut self,
        uri: &str,
        member_name: &str,
        type_display: &str,
        token_range: Range,
    ) -> Option<Target> {
        let members = {
            let document = self.open.get(uri)?;
            let model = document.model.as_ref()?;
            crate::semantic::members_for_model(model, type_display, true)?
        };
        let member = members
            .into_iter()
            .find(|member| member.name == member_name)?;
        if member.detail.is_empty() {
            return None;
        }
        let (base, _) = split_type_display(type_display);
        Some(Target {
            name: member_name.to_owned(),
            kind: member.kind,
            detail: member.detail,
            uri: String::new(),
            path: None,
            name_range: token_range,
            container: Some(base.to_owned()),
            package: String::new(),
            owner_range: None,
            search_range: None,
            local_decl: None,
            is_builtin: true,
        })
    }

    fn substituted_member_detail(&mut self, target: &Target, type_display: &str) -> Option<String> {
        if target.kind.is_type() {
            return None;
        }
        let mut visited = HashSet::new();
        self.resolve_member_detail_in_hierarchy(
            type_display,
            &target.name,
            target.kind,
            &mut visited,
            0,
        )
    }

    fn resolve_member_detail_in_hierarchy(
        &mut self,
        type_display: &str,
        member_name: &str,
        member_kind: SymbolKind,
        visited: &mut HashSet<String>,
        depth: usize,
    ) -> Option<String> {
        if depth > 12 {
            return None;
        }
        let (base, args) = split_type_display(type_display);
        let base = base.to_owned();
        if base.is_empty() || !visited.insert(base.clone()) {
            return None;
        }
        if let Some(model) = self.model_containing_type(&base) {
            if let Some(members) = crate::semantic::members_for_scope(
                &model.package,
                &model.import_decls,
                type_display,
                true,
            ) {
                if let Some(member) = members
                    .into_iter()
                    .find(|member| member.name == member_name && member.kind == member_kind)
                    && !member.detail.is_empty()
                {
                    return Some(member.detail);
                }
            }
            if let Some(ty) = model.find_type(&base) {
                let mut substitutions = HashMap::new();
                for (param, arg) in ty.type_params.iter().zip(args.iter()) {
                    substitutions.insert(param.clone(), arg.clone());
                }
                for member in &ty.members {
                    if member.name == member_name && member.kind == member_kind {
                        let substituted = member.substituted(&substitutions);
                        if !substituted.detail.is_empty() {
                            return Some(substituted.detail);
                        }
                    }
                }
                let supertypes_full = ty.supertypes_full.clone();
                for supertype in supertypes_full {
                    let resolved = crate::model::substitute_type(&supertype, &substitutions);
                    if let Some(detail) = self.resolve_member_detail_in_hierarchy(
                        &resolved,
                        member_name,
                        member_kind,
                        visited,
                        depth + 1,
                    ) {
                        return Some(detail);
                    }
                }
            }
        }
        if let Some(member) = builtins()
            .all_members_with_inherited_for(type_display)
            .into_iter()
            .find(|member| member.name == member_name && member.kind == member_kind)
            && !member.detail.is_empty()
        {
            return Some(member.detail);
        }
        None
    }

    fn model_containing_type(&mut self, type_name: &str) -> Option<Arc<SemanticModel>> {
        let open_uris: Vec<String> = self.open.keys().cloned().collect();
        for uri in open_uris {
            if let Some(document) = self.open.get(&uri)
                && let Some(model) = &document.model
                && model.find_type(type_name).is_some()
            {
                return Some(Arc::new(model.clone()));
            }
        }
        let files = self.workspace_files();
        files.iter().find_map(|file| {
            let model = file.semantics.as_ref()?;
            model.find_type(type_name).is_some().then(|| model.clone())
        })
    }

    fn resolve_workspace_target(
        &mut self,
        name: &str,
        current_path: Option<PathBuf>,
        cur_pkg: &str,
        cur_imports: &[String],
        qualified_type: Option<&str>,
        token_range: Range,
    ) -> Option<(Target, Range)> {
        let files = self.workspace_files();
        let mut best: Option<(i32, usize, usize)> = None;
        let mut count = 0usize;
        for (file_index, file) in files.iter().enumerate() {
            if current_path.as_ref() == Some(&file.path) {
                continue;
            }
            for (symbol_index, symbol) in file.symbols.iter().enumerate() {
                if symbol.name != name {
                    continue;
                }
                if let Some(qualified) = qualified_type {
                    let matches = if symbol.kind.is_type() {
                        symbol.name == qualified || symbol.container.as_deref() == Some(qualified)
                    } else {
                        symbol.container.as_deref().is_some_and(|owner| {
                            owner == qualified || is_workspace_subtype(files, qualified, owner)
                        })
                    };
                    if !matches {
                        continue;
                    }
                }
                count += 1;
                let mut score = 0i32;
                if symbol.kind.is_type() {
                    score += 1;
                }
                if file.package == cur_pkg {
                    score += 2;
                }
                if !file.package.is_empty() {
                    let qualified = format!("{}.{}", file.package, name);
                    if cur_imports.iter().any(|import| import == &qualified) {
                        score += 10;
                    }
                    if cur_imports
                        .iter()
                        .any(|import| import == &format!("{}.*", file.package))
                    {
                        score += 5;
                    }
                    if let Some(container) = &symbol.container {
                        let static_single = format!("{}.{}.{}", file.package, container, name);
                        let static_wildcard = format!("{}.{}.*", file.package, container);
                        if cur_imports
                            .iter()
                            .any(|import| import == &static_single || import == &static_wildcard)
                        {
                            score += 12;
                        }
                    }
                }
                if let Some(qualified) = qualified_type {
                    if symbol.container.as_deref() == Some(qualified)
                        || (name == qualified && symbol.kind.is_type())
                        || symbol
                            .container
                            .as_deref()
                            .is_some_and(|owner| is_workspace_subtype(files, qualified, owner))
                    {
                        score += 20;
                    }
                }
                if best.is_none_or(|(best_score, _, _)| score > best_score) {
                    best = Some((score, file_index, symbol_index));
                }
            }
        }
        let (score, file_index, symbol_index) = best?;
        if score <= 0 && (count > 1 || qualified_type.is_some()) {
            return None;
        }
        let file = &files[file_index];
        let symbol = &file.symbols[symbol_index];
        let owner_range = if symbol.kind.is_type() {
            None
        } else {
            symbol.container.as_ref().and_then(|container| {
                file.symbols
                    .iter()
                    .filter(|candidate| {
                        candidate.kind.is_type()
                            && &candidate.name == container
                            && candidate.start <= symbol.start
                            && symbol.end <= candidate.end
                    })
                    .min_by_key(|candidate| candidate.end - candidate.start)
                    .map(|candidate| (candidate.start, candidate.end))
            })
        };
        let target = Target {
            name: symbol.name.clone(),
            kind: symbol.kind,
            detail: symbol.detail.clone(),
            uri: file.uri.clone(),
            path: Some(file.path.clone()),
            name_range: symbol.selection_range,
            container: symbol.container.clone(),
            package: file.package.clone(),
            owner_range,
            search_range: None,
            local_decl: None,
            is_builtin: false,
        };
        Some((target, token_range))
    }

    fn resolve_foreign_target(
        &self,
        uri: &str,
        offset: usize,
        qualified_type: Option<&str>,
        _token_range: Range,
    ) -> Option<Target> {
        let document = self.open.get(uri)?;
        let token_index = java::token_at(&document.index.tokens, &document.text, offset)?;
        let token = document.index.tokens[token_index];
        let name = java::token_text(&document.text, &token).to_owned();
        let model = document.model.as_ref();
        let package = model
            .map(|model| model.package.as_str())
            .unwrap_or(&document.index.package);
        let imports: &[ImportInfo] = model
            .map(|model| model.import_decls.as_slice())
            .unwrap_or(&[]);
        if let Some(import) = model.and_then(|model| {
            model
                .import_decls
                .iter()
                .find(|import| token.start >= import.span_start && token.end <= import.span_end)
        }) {
            if import.is_wildcard || import.is_module {
                return None;
            }
            if !import.is_static {
                let info = crate::foreign::lookup_type(&import.path)?;
                return Some(foreign_type_target(info));
            }
            let (owner_path, member_name) = import.path.rsplit_once('.')?;
            let statement = document.text.get(import.span_start..import.span_end)?;
            let path_start = import.span_start + statement.find(&import.path)?;
            let member_offset = import.path.rfind('.').map_or(0, |index| index + 1);
            let member_token = token.start >= path_start + member_offset;
            if member_token && name == member_name {
                if compiled_type_exists(owner_path) {
                    return None;
                }
                let info = crate::foreign::lookup_member(owner_path, member_name)?;
                return Some(foreign_member_target(info));
            }
            if let Some(info) = crate::foreign::lookup_type(owner_path) {
                return Some(foreign_type_target(info));
            }
            return None;
        }
        if let Some(base) = qualified_type {
            let direct = format!("{base}.{name}");
            if let Some(info) = crate::foreign::lookup_type(&direct) {
                return Some(foreign_type_target(info));
            }
            if let Some(owner) = crate::foreign::resolve_type_in_scope(package, imports, base) {
                let fqn = format!("{owner}.{name}");
                if let Some(info) = crate::foreign::lookup_type(&fqn) {
                    return Some(foreign_type_target(info));
                }
                if !compiled_type_exists(&owner)
                    && let Some(info) = crate::foreign::lookup_member(&owner, &name)
                {
                    return Some(foreign_member_target(info));
                }
            }
            if !compiled_type_exists(base)
                && let Some(info) = crate::foreign::lookup_member(base, &name)
            {
                return Some(foreign_member_target(info));
            }
            return None;
        }
        for import in imports {
            if !import.is_static {
                continue;
            }
            let owner = if import.is_wildcard {
                import.path.strip_suffix(".*")
            } else if import.simple_name == name {
                import.path.rsplit_once('.').map(|(owner, _)| owner)
            } else {
                None
            };
            let Some(owner) = owner else {
                continue;
            };
            if !compiled_type_exists(owner)
                && let Some(info) = crate::foreign::lookup_member(owner, &name)
            {
                return Some(foreign_member_target(info));
            }
        }
        if let Some(fqn) = crate::foreign::resolve_type_in_scope(package, imports, &name)
            && let Some(info) = crate::foreign::lookup_type(&fqn)
        {
            return Some(foreign_type_target(info));
        }
        None
    }

    fn hover(&mut self, params: &Value) -> Value {
        let Some((uri, offset)) = self.positioned(params) else {
            return Value::Null;
        };
        self.hover_inner(uri, offset)
    }

    fn hover_inner(&mut self, uri: String, offset: usize) -> Value {
        if let Some((target, range)) = self.resolve_target(&uri, offset) {
            let detail = if target.detail.is_empty() {
                target.name.clone()
            } else {
                target.detail.clone()
            };
            let mut value = format!("```java\n{detail}\n```");
            let mut meta = target.kind.label().to_owned();
            if let Some(container) = &target.container {
                meta.push_str(&format!(" in `{container}`"));
            }
            if !target.package.is_empty() {
                meta.push_str(&format!(" — package `{}`", target.package));
            }
            value.push_str("\n\n");
            value.push_str(&meta);
            if let Some(documentation) = self.javadoc_for_target(&target) {
                value.push_str("\n\n");
                value.push_str(&documentation);
            }
            return json!({
                "contents": {"kind": "markdown", "value": value},
                "range": range
            });
        }
        // Local variables and parameters are not in the declaration index; show
        // their inferred type when the declaration pattern is clear.
        let fallback = {
            let Some(document) = self.open.get(&uri) else {
                return Value::Null;
            };
            let Some(token_index) = java::token_at(&document.index.tokens, &document.text, offset)
            else {
                return Value::Null;
            };
            let token = document.index.tokens[token_index];
            let name = java::token_text(&document.text, &token).to_owned();
            let range = document.lines.range(&document.text, token.start, token.end);
            local_variable_type(&document.index.tokens, &document.text, &name, offset)
                .map(|type_name| (type_name, name, range))
        };
        let Some((type_name, name, range)) = fallback else {
            return Value::Null;
        };
        json!({
            "contents": {
                "kind": "markdown",
                "value": format!("```java\n{type_name} {name}\n```\n\nlocal variable")
            },
            "range": range
        })
    }

    fn definition(&mut self, params: &Value) -> Value {
        let Some((uri, offset)) = self.positioned(params) else {
            return Value::Null;
        };
        let module_context = self.open.get(&uri).is_some_and(|document| {
            let text = &document.text;
            let line_start = text[..offset.min(text.len())]
                .rfind('\n')
                .map_or(0, |i| i + 1);
            let prefix = text[line_start..offset.min(text.len())].trim_start();
            prefix.starts_with("import module")
                || prefix.starts_with("requires")
                || prefix.starts_with("exports")
                || prefix.starts_with("opens")
        });
        if module_context {
            let _ = self.workspace_files();
            if let Some(document) = self.open.get(&uri)
                && let Some(result) =
                    module_definition_for(document, offset, self.files.as_deref().unwrap_or(&[]))
            {
                return result;
            }
        }
        let Some((target, _)) = self.resolve_target(&uri, offset) else {
            return Value::Null;
        };
        if target.is_builtin {
            let fqn = target_fqn(&target);
            let jdt = refactor::relative_uri(&fqn);
            let content = refactor::class_contents_text(self, &jdt);
            if content.is_empty() {
                return Value::Null;
            }
            let (start, end) = find_source_declaration(&content, &target.name, target.kind);
            let lines = LineIndex::new(&content);
            let range = lines.range(&content, start, end);
            return json!([{
                "uri": jdt,
                "range": range
            }]);
        }
        json!([{
            "uri": target.uri,
            "range": target.name_range
        }])
    }

    fn find_occurrences(
        &mut self,
        uri: &str,
        offset: usize,
        include_declaration: bool,
    ) -> Option<(String, Vec<Location>)> {
        let mut cache = HashMap::new();
        self.find_occurrences_cached(uri, offset, include_declaration, &mut cache)
    }

    fn find_occurrences_cached(
        &mut self,
        uri: &str,
        offset: usize,
        include_declaration: bool,
        source_cache: &mut HashMap<PathBuf, CachedSourceFile>,
    ) -> Option<(String, Vec<Location>)> {
        let name = {
            let document = self.open.get(uri)?;
            let token_index = java::token_at(&document.index.tokens, &document.text, offset)?;
            let token = document.index.tokens[token_index];
            java::token_text(&document.text, &token).to_owned()
        };
        let mut locations = Vec::new();
        let Some((target, _)) = self.resolve_target(uri, offset) else {
            // Unresolved identifiers: lexical occurrences in the current document.
            let document = self.open.get(uri)?;
            let decls: HashSet<(usize, usize)> = document
                .index
                .symbols
                .iter()
                .filter(|symbol| symbol.name == name)
                .map(|symbol| (symbol.name_start, symbol.name_end))
                .collect();
            collect_occurrences(
                &document.text,
                &document.index.tokens,
                &document.lines,
                None,
                &name,
                uri,
                include_declaration,
                &decls,
                document.model.as_ref(),
                &mut locations,
            );
            return Some((name, locations));
        };
        if target.is_builtin {
            return None;
        }

        if let Some((start, end)) = target.search_range
            && target.kind == SymbolKind::Local
        {
            if let Some(document) = self.open.get(&target.uri) {
                let model = document.model.as_ref();
                for token in &document.index.tokens {
                    if token.kind != TokKind::Ident
                        || token.start < start
                        || token.end > end
                        || java::token_text(&document.text, token) != target.name
                    {
                        continue;
                    }
                    let is_declaration = target.local_decl.is_some_and(|(decl_start, decl_end)| {
                        token.start == decl_start && token.end == decl_end
                    });
                    if is_declaration {
                        if !include_declaration {
                            continue;
                        }
                    } else if let Some(model) = model {
                        let same =
                            model
                                .resolve_local(&target.name, token.start)
                                .is_some_and(|local| {
                                    Some((local.name_start, local.name_end)) == target.local_decl
                                });
                        if !same {
                            continue;
                        }
                    }
                    locations.push(Location {
                        uri: target.uri.clone(),
                        range: document.lines.range(&document.text, token.start, token.end),
                    });
                    if locations.len() >= MAX_REFERENCES {
                        break;
                    }
                }
            }
            return Some((target.name, locations));
        }

        if let Some((start, end)) = target.owner_range
            && matches!(target.kind, SymbolKind::Method | SymbolKind::Field)
        {
            let owner = target.container.clone().unwrap_or_default();
            let _ = self.workspace_files();
            let hierarchy = TypeHierarchy::new(&self.open, self.files.as_deref().unwrap_or(&[]));

            // Members are resolved within their declaring type first.
            if let Some(document) = self.open.get(&target.uri) {
                let decls: HashSet<(usize, usize)> = document
                    .index
                    .symbols
                    .iter()
                    .filter(|symbol| symbol.name == target.name)
                    .map(|symbol| (symbol.name_start, symbol.name_end))
                    .collect();
                collect_occurrences(
                    &document.text,
                    &document.index.tokens,
                    &document.lines,
                    Some((start, end)),
                    &target.name,
                    &target.uri,
                    include_declaration,
                    &decls,
                    document.model.as_ref(),
                    &mut locations,
                );
                // Other types in the same file can access the member too.
                if !owner.is_empty()
                    && locations.len() < MAX_REFERENCES
                    && let Some(model) = &document.model
                {
                    collect_member_occurrences(
                        &document.text,
                        &document.index.tokens,
                        &document.lines,
                        model,
                        &owner,
                        &target.name,
                        target.kind,
                        &hierarchy,
                        &target.uri,
                        Some((start, end)),
                        &decls,
                        &mut locations,
                    );
                }
            } else if let Some(path) = &target.path {
                if let Some(cached) = cached_source_file(source_cache, path) {
                    let text = cached.text.as_str();
                    let lines = &cached.lines;
                    let tokens = &cached.tokens;
                    let decls = workspace_declarations(self.files.as_deref(), path, &target.name);
                    collect_occurrences(
                        text,
                        tokens,
                        lines,
                        Some((start, end)),
                        &target.name,
                        &target.uri,
                        include_declaration,
                        &decls,
                        None,
                        &mut locations,
                    );
                }
            }

            if !owner.is_empty() && locations.len() < MAX_REFERENCES {
                // Other open documents.
                let open_uris: Vec<String> = self.open.keys().cloned().collect();
                for open_uri in open_uris {
                    if locations.len() >= MAX_REFERENCES {
                        break;
                    }
                    let Some(document) = self.open.get(&open_uri) else {
                        continue;
                    };
                    if open_uri == target.uri
                        || (document.path.is_some() && document.path == target.path)
                    {
                        continue;
                    }
                    let Some(model) = &document.model else {
                        continue;
                    };
                    if !documents_may_reference_member(&document.index, &target.package, &owner) {
                        continue;
                    }
                    let decls: HashSet<(usize, usize)> = document
                        .index
                        .symbols
                        .iter()
                        .filter(|symbol| symbol.name == target.name)
                        .map(|symbol| (symbol.name_start, symbol.name_end))
                        .collect();
                    collect_member_occurrences(
                        &document.text,
                        &document.index.tokens,
                        &document.lines,
                        model,
                        &owner,
                        &target.name,
                        target.kind,
                        &hierarchy,
                        &open_uri,
                        None,
                        &decls,
                        &mut locations,
                    );
                }
                // Workspace files that are not open in the editor.
                let open_paths: HashSet<PathBuf> = self
                    .open
                    .values()
                    .filter_map(|document| document.path.clone())
                    .collect();
                for file in self.files.as_deref().unwrap_or(&[]) {
                    if locations.len() >= MAX_REFERENCES {
                        break;
                    }
                    if open_paths.contains(&file.path) || target.path.as_ref() == Some(&file.path) {
                        continue;
                    }
                    if !workspace_may_reference_member(file, &target.package, &owner) {
                        continue;
                    }
                    let Some(cached) = cached_source_file(source_cache, &file.path) else {
                        continue;
                    };
                    let text = cached.text.as_str();
                    let lines = &cached.lines;
                    let tokens = &cached.tokens;
                    let Some(model) = file.semantics.clone() else {
                        continue;
                    };
                    let decls: HashSet<(usize, usize)> = file
                        .symbols
                        .iter()
                        .filter(|symbol| symbol.name == target.name)
                        .map(|symbol| (symbol.name_start, symbol.name_end))
                        .collect();
                    collect_member_occurrences(
                        text,
                        tokens,
                        lines,
                        &model,
                        &owner,
                        &target.name,
                        target.kind,
                        &hierarchy,
                        &file.uri,
                        None,
                        &decls,
                        &mut locations,
                    );
                }
            }
            return Some((target.name, locations));
        }

        // Types search open documents and files that can reference them based on
        // package/import information.
        let open_uris: Vec<String> = self.open.keys().cloned().collect();
        for open_uri in &open_uris {
            let Some(document) = self.open.get(open_uri) else {
                continue;
            };
            let relevant = open_uri == &uri
                || open_uri == &target.uri
                || document_may_reference(&document.index, &target.package, &target.name);
            if !relevant {
                continue;
            }
            let decls: HashSet<(usize, usize)> = document
                .index
                .symbols
                .iter()
                .filter(|symbol| symbol.name == target.name)
                .map(|symbol| (symbol.name_start, symbol.name_end))
                .collect();
            if collect_occurrences(
                &document.text,
                &document.index.tokens,
                &document.lines,
                None,
                &target.name,
                open_uri,
                include_declaration,
                &decls,
                document.model.as_ref(),
                &mut locations,
            ) {
                return Some((target.name, locations));
            }
        }
        let open_paths: HashSet<PathBuf> = self
            .open
            .values()
            .filter_map(|doc| doc.path.clone())
            .collect();
        let files = self.workspace_files();
        for file in files {
            if open_paths.contains(&file.path) {
                continue;
            }
            if !workspace_may_reference(file, &target.package, &target.name) {
                continue;
            }
            let Some(cached) = cached_source_file(source_cache, &file.path) else {
                continue;
            };
            let text = cached.text.as_str();
            let lines = &cached.lines;
            let tokens = &cached.tokens;
            let decls: HashSet<(usize, usize)> = file
                .symbols
                .iter()
                .filter(|symbol| symbol.name == target.name)
                .map(|symbol| (symbol.name_start, symbol.name_end))
                .collect();
            if collect_occurrences(
                text,
                tokens,
                lines,
                None,
                &target.name,
                &file.uri,
                include_declaration,
                &decls,
                None,
                &mut locations,
            ) {
                break;
            }
        }
        Some((target.name, locations))
    }

    fn references(&mut self, params: &Value) -> Value {
        let Some((uri, offset)) = self.positioned(params) else {
            return Value::Null;
        };
        let include_declaration = params
            .get("context")
            .and_then(|context| context.get("includeDeclaration"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let Some((_, locations)) = self.find_occurrences(&uri, offset, include_declaration) else {
            return Value::Null;
        };
        if locations.is_empty() {
            return Value::Null;
        }
        Value::Array(
            locations
                .into_iter()
                .map(|location| json!({"uri": location.uri, "range": location.range}))
                .collect(),
        )
    }

    fn prepare_rename(&mut self, params: &Value) -> Value {
        let Some((uri, offset)) = self.positioned(params) else {
            return Value::Null;
        };
        let Some((target, token_range)) = self.resolve_target(&uri, offset) else {
            return Value::Null;
        };
        if target.is_builtin {
            return Value::Null;
        }
        json!({"range": token_range, "placeholder": target.name})
    }

    fn rename(&mut self, params: &Value) -> Value {
        let Some((uri, offset)) = self.positioned(params) else {
            return Value::Null;
        };
        let Some(new_name) = params.get("newName").and_then(Value::as_str) else {
            return Value::Null;
        };
        if !is_valid_java_identifier(new_name) {
            return Value::Null;
        }
        let target = self.resolve_target(&uri, offset).map(|(target, _)| target);
        let target_for_file = target.clone();
        let Some((_, mut locations)) = self.find_occurrences(&uri, offset, true) else {
            return Value::Null;
        };
        if let Some(target) = target
            && target.kind == SymbolKind::Method
            && !target.is_builtin
            && let Some((family, roots)) = self.method_family_owners(&target)
        {
            let owner = target.container.clone().unwrap_or_default();
            let mut extra = Vec::new();
            if !roots.iter().any(|root| root == &owner) {
                extra.extend(self.method_family_occurrences(&target, &family));
            }
            extra.extend(self.method_declaration_locations(&target, &family));
            for location in extra {
                if !locations.iter().any(|existing| {
                    existing.uri == location.uri && existing.range == location.range
                }) {
                    locations.push(location);
                }
            }
        }
        if locations.is_empty() {
            return Value::Null;
        }
        let mut changes: HashMap<String, Vec<Value>> = HashMap::new();
        for location in locations {
            changes.entry(location.uri).or_default().push(json!({
                "range": location.range,
                "newText": new_name
            }));
        }
        if let Some(target) = target_for_file
            && target.kind.is_type()
            && !target.is_builtin
            && target.name != new_name
            && let Some(path) = &target.path
            && path.file_stem().and_then(|stem| stem.to_str()) == Some(target.name.as_str())
        {
            let new_path = path.with_file_name(format!("{new_name}.java"));
            let new_uri = path_to_uri(&new_path);
            let mut operations = Vec::new();
            for (document_uri, edits) in changes {
                operations.push(json!({
                    "textDocument": {"uri": document_uri, "version": Value::Null},
                    "edits": edits
                }));
            }
            operations.push(json!({
                "kind": "rename",
                "oldUri": path_to_uri(path),
                "newUri": new_uri
            }));
            return json!({"documentChanges": operations});
        }
        json!({"changes": changes})
    }

    /// Finds the method family (workspace types that declare the same method
    /// signature in one inheritance hierarchy) and its root owners that have
    /// no declaring ancestor. Returns `(family_owners, root_owners)`.
    fn method_family_owners(&mut self, target: &Target) -> Option<(Vec<String>, Vec<String>)> {
        let owner = target.container.clone()?;
        let params = erased_method_params(&target.detail);
        let _ = self.workspace_files();
        let files = self.files.as_deref().unwrap_or(&[]);
        let hierarchy = TypeHierarchy::new(&self.open, files);
        let workspace_types: Vec<String> = files
            .iter()
            .flat_map(|file| {
                file.symbols
                    .iter()
                    .filter(|symbol| symbol.kind.is_type())
                    .map(|symbol| symbol.name.clone())
            })
            .collect();

        let mut declaring_ancestors = Vec::new();
        let mut visited = HashSet::new();
        let mut stack = vec![owner.clone()];
        while let Some(current) = stack.pop() {
            if !visited.insert(current.clone()) {
                continue;
            }
            if current != owner
                && !declaring_ancestors.contains(&current)
                && workspace_declares_method(files, &current, &target.name, &params)
            {
                declaring_ancestors.push(current.clone());
            }
            if let Some(parents) = hierarchy.supertypes.get(&current) {
                for parent in parents {
                    stack.push(parent.clone());
                }
            } else if let Some(ty) = builtins().find_type(&current) {
                for parent in &ty.supertypes {
                    stack.push(parent.clone());
                }
            }
        }

        let mut seed = vec![owner.clone()];
        seed.extend(declaring_ancestors);
        let mut family: Vec<String> = Vec::new();
        for type_name in &workspace_types {
            if seed
                .iter()
                .any(|base| hierarchy.is_subtype(type_name, base))
                && workspace_declares_method(files, type_name, &target.name, &params)
                && !family.contains(type_name)
            {
                family.push(type_name.clone());
            }
        }
        if family.is_empty() {
            family.push(owner);
        }
        let mut roots = Vec::new();
        for candidate in &family {
            let mut has_declaring_parent = false;
            let mut visited = HashSet::new();
            let mut stack = vec![candidate.clone()];
            while let Some(current) = stack.pop() {
                if !visited.insert(current.clone()) {
                    continue;
                }
                let parents = if let Some(parents) = hierarchy.supertypes.get(&current) {
                    parents.clone()
                } else if let Some(ty) = builtins().find_type(&current) {
                    ty.supertypes.clone()
                } else {
                    Vec::new()
                };
                for parent in parents {
                    if parent != *candidate && family.contains(&parent) {
                        has_declaring_parent = true;
                    }
                    stack.push(parent);
                }
            }
            if !has_declaring_parent {
                roots.push(candidate.clone());
            }
        }
        if roots.is_empty() {
            roots.push(family[0].clone());
        }
        Some((family, roots))
    }

    fn method_declaration_locations(
        &mut self,
        target: &Target,
        family: &[String],
    ) -> Vec<Location> {
        let params = erased_method_params(&target.detail);
        let _ = self.workspace_files();
        let mut locations = Vec::new();
        for file in self.files.as_deref().unwrap_or(&[]) {
            for symbol in &file.symbols {
                if symbol.kind == SymbolKind::Method
                    && symbol.name == target.name
                    && symbol
                        .container
                        .as_deref()
                        .is_some_and(|owner| family.iter().any(|member| member == owner))
                    && erased_method_params(&symbol.detail) == params
                {
                    locations.push(Location {
                        uri: file.uri.clone(),
                        range: symbol.selection_range.clone(),
                    });
                }
            }
        }
        locations
    }

    fn method_family_occurrences(&mut self, target: &Target, owners: &[String]) -> Vec<Location> {
        let _ = self.workspace_files();
        let files = self.files.as_deref().unwrap_or(&[]);
        let hierarchy = TypeHierarchy::new(&self.open, files);
        let mut locations: Vec<Location> = Vec::new();
        let mut push_unique = |location: Location| {
            if !locations
                .iter()
                .any(|existing| existing.uri == location.uri && existing.range == location.range)
            {
                locations.push(location);
            }
        };
        let open_uris: Vec<String> = self.open.keys().cloned().collect();
        for open_uri in &open_uris {
            let Some(document) = self.open.get(open_uri) else {
                continue;
            };
            let Some(model) = document.model.as_ref() else {
                continue;
            };
            let decls: HashSet<(usize, usize)> = document
                .index
                .symbols
                .iter()
                .filter(|symbol| symbol.name == target.name)
                .map(|symbol| (symbol.name_start, symbol.name_end))
                .collect();
            for owner in owners {
                let mut found = Vec::new();
                collect_member_occurrences(
                    &document.text,
                    &document.index.tokens,
                    &document.lines,
                    model,
                    owner,
                    &target.name,
                    target.kind,
                    &hierarchy,
                    open_uri,
                    None,
                    &decls,
                    &mut found,
                );
                for location in found {
                    push_unique(location);
                }
            }
        }
        let open_paths: HashSet<PathBuf> = self
            .open
            .values()
            .filter_map(|document| document.path.clone())
            .collect();
        for file in files {
            if open_paths.contains(&file.path) {
                continue;
            }
            let Ok(text) = fs::read_to_string(&file.path) else {
                continue;
            };
            let Some(model) = file.semantics.clone() else {
                continue;
            };
            let lines = LineIndex::new(&text);
            let tokens = java::tokenize(&text);
            let decls: HashSet<(usize, usize)> = file
                .symbols
                .iter()
                .filter(|symbol| symbol.name == target.name)
                .map(|symbol| (symbol.name_start, symbol.name_end))
                .collect();
            for owner in owners {
                let mut found = Vec::new();
                collect_member_occurrences(
                    &text,
                    &tokens,
                    &lines,
                    &model,
                    owner,
                    &target.name,
                    target.kind,
                    &hierarchy,
                    &file.uri,
                    None,
                    &decls,
                    &mut found,
                );
                for location in found {
                    push_unique(location);
                }
            }
        }
        locations
    }

    fn document_symbol(&mut self, params: &Value) -> Value {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return Value::Null;
        };
        let Some(document) = self.open.get(uri) else {
            return Value::Null;
        };
        if self.hierarchical_symbols {
            fn build(document: &Document, parent: Option<usize>, symbols: &[Symbol]) -> Vec<Value> {
                let mut result = Vec::new();
                for (index, symbol) in symbols.iter().enumerate() {
                    if symbol.parent != parent {
                        continue;
                    }
                    let mut value = json!({
                        "name": symbol.name,
                        "detail": symbol.detail,
                        "kind": symbol.kind.lsp(),
                        "range": document.lines.range(&document.text, symbol.start, symbol.end),
                        "selectionRange": document.lines.range(&document.text, symbol.name_start, symbol.name_end)
                    });
                    let children = build(document, Some(index), symbols);
                    if !children.is_empty() {
                        value["children"] = Value::Array(children);
                    }
                    result.push(value);
                }
                result
            }
            Value::Array(build(document, None, &document.index.symbols))
        } else {
            let mut result = Vec::new();
            for symbol in &document.index.symbols {
                result.push(json!({
                    "name": symbol.name,
                    "kind": symbol.kind.lsp(),
                    "location": {
                        "uri": uri,
                        "range": document.lines.range(&document.text, symbol.name_start, symbol.name_end)
                    },
                    "containerName": symbol.parent.map(|p| document.index.symbols[p].name.clone())
                }));
            }
            Value::Array(result)
        }
    }

    fn workspace_symbol(&mut self, params: &Value) -> Value {
        let raw_query = params.get("query").and_then(Value::as_str).unwrap_or("");
        let query = raw_query.to_lowercase();
        let mut result = Vec::new();
        let files = self.workspace_files();
        for file in files {
            for symbol in &file.symbols {
                if query.is_empty() || symbol.name.to_lowercase().contains(&query) {
                    result.push(json!({
                        "name": symbol.name,
                        "kind": symbol.kind.lsp(),
                        "location": {"uri": file.uri, "range": symbol.selection_range},
                        "containerName": symbol.container
                    }));
                    if result.len() >= MAX_COMPLETION_ITEMS {
                        return Value::Array(result);
                    }
                }
            }
        }
        let foreign = crate::foreign::snapshot();
        for (ty, file) in foreign.types() {
            if query.is_empty() || ty.name.to_lowercase().contains(&query) {
                result.push(json!({
                    "name": ty.name,
                    "kind": ty.kind.lsp(),
                    "location": {"uri": path_to_uri(&file.path), "range": ty.range},
                    "containerName": ty.container
                }));
                if result.len() >= MAX_COMPLETION_ITEMS {
                    return Value::Array(result);
                }
            }
            for member in &ty.members {
                if query.is_empty() || member.name.to_lowercase().contains(&query) {
                    result.push(json!({
                        "name": member.name,
                        "kind": member.kind.lsp(),
                        "location": {"uri": path_to_uri(&file.path), "range": member.range},
                        "containerName": ty.name
                    }));
                    if result.len() >= MAX_COMPLETION_ITEMS {
                        return Value::Array(result);
                    }
                }
            }
        }
        if raw_query
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_uppercase())
        {
            let limit = MAX_COMPLETION_ITEMS.saturating_sub(result.len());
            for (fqn, kind) in crate::builtins::search_external_symbols(raw_query, limit) {
                let (package, name) = fqn.rsplit_once('.').unwrap_or(("", fqn.as_str()));
                let uri = self::refactor::jdt_uri_for_fqn(&fqn);
                result.push(json!({
                    "name": name,
                    "kind": kind.lsp(),
                    "location": {
                        "uri": uri,
                        "range": {
                            "start": {"line": 0, "character": 0},
                            "end": {"line": 0, "character": 0}
                        }
                    },
                    "containerName": package
                }));
                if result.len() >= MAX_COMPLETION_ITEMS {
                    break;
                }
            }
        }
        Value::Array(result)
    }

    fn completion(&mut self, params: &Value) -> Value {
        let Some((uri, offset)) = self.positioned(params) else {
            return json!({"isIncomplete": false, "items": []});
        };
        let _ = self.workspace_files();
        if let Some(document) = self.open.get(&uri)
            && let Some(result) =
                module_completion_for(&document.text, offset, self.files.as_deref().unwrap_or(&[]))
        {
            return result;
        }
        if let Some((is_static, typed)) = self
            .open
            .get(&uri)
            .and_then(|document| import_context(document, offset))
        {
            let _ = self.workspace_files();
            return import_completion_for(is_static, &typed, self.files.as_deref().unwrap_or(&[]));
        }
        let (prefix, receiver, receiver_qualifier) = {
            let Some(document) = self.open.get(&uri) else {
                return json!({"isIncomplete": false, "items": []});
            };
            let head = &document.text[..offset.min(document.text.len())];
            let mut prefix_len = 0usize;
            for ch in head.chars().rev() {
                if java::is_ident_continue(ch) {
                    prefix_len += ch.len_utf8();
                } else {
                    break;
                }
            }
            let prefix = head[head.len() - prefix_len..].to_owned();
            let before_prefix = head[..head.len() - prefix_len].trim_end();
            let mut receiver_qualifier: Option<String> = None;
            let receiver = if let Some(stripped) = before_prefix.strip_suffix('.') {
                let stripped = stripped.trim_end();
                let mut len = 0usize;
                for ch in stripped.chars().rev() {
                    if java::is_ident_continue(ch) {
                        len += ch.len_utf8();
                    } else {
                        break;
                    }
                }
                if len > 0 {
                    let before_receiver = stripped[..stripped.len() - len].trim_end();
                    if let Some(previous) = before_receiver.strip_suffix('.') {
                        let previous = previous.trim_end();
                        let mut qlen = 0usize;
                        for ch in previous.chars().rev() {
                            if java::is_ident_continue(ch) {
                                qlen += ch.len_utf8();
                            } else {
                                break;
                            }
                        }
                        if qlen > 0 {
                            receiver_qualifier = Some(previous[previous.len() - qlen..].to_owned());
                        }
                    }
                    Some(stripped[stripped.len() - len..].to_owned())
                } else {
                    Some(String::new())
                }
            } else {
                None
            };
            (prefix, receiver, receiver_qualifier)
        };
        if let Some(receiver) = receiver {
            let mut result = self.member_completion(
                &uri,
                offset,
                &receiver,
                &prefix,
                receiver_qualifier.as_deref(),
            );
            if self.settings.completion_postfix
                && let Some(document) = self.open.get(&uri)
            {
                let postfix = crate::postfix::completion_items(
                    &document.text,
                    document.model.as_ref(),
                    &document.index,
                    offset,
                    &prefix,
                );
                if !postfix.is_empty()
                    && let Some(array) = result.get_mut("items").and_then(Value::as_array_mut)
                {
                    array.extend(postfix);
                    if let Some(object) = result.as_object_mut() {
                        object.insert("isIncomplete".to_owned(), Value::Bool(false));
                    }
                }
            }
            return result;
        }
        let (local_symbols, local_vars, static_members, override_items) = {
            let Some(document) = self.open.get(&uri) else {
                return json!({"isIncomplete": false, "items": []});
            };
            let local_symbols: Vec<(String, SymbolKind, String)> = document
                .index
                .symbols
                .iter()
                .map(|symbol| (symbol.name.clone(), symbol.kind, symbol.detail.clone()))
                .collect();
            let local_vars: Vec<(String, SymbolKind, String)> = document
                .model
                .as_ref()
                .map(|model| {
                    model
                        .locals
                        .iter()
                        .filter(|local| local.scope_start <= offset && offset <= local.scope_end)
                        .map(|local| (local.name.clone(), SymbolKind::Local, local.detail.clone()))
                        .collect()
                })
                .unwrap_or_default();
            let static_members = document
                .model
                .as_ref()
                .map(static_import_completion_items)
                .unwrap_or_default();
            let override_items = document
                .model
                .as_ref()
                .map(|model| override_completion_items(document, model, offset, &prefix))
                .unwrap_or_default();
            (local_symbols, local_vars, static_members, override_items)
        };
        let prefix_lower = prefix.to_lowercase();
        let mut seen = HashSet::new();
        let mut items = Vec::new();
        for (name, kind, detail) in &local_vars {
            if !push_completion_item(
                &mut items,
                &mut seen,
                &prefix_lower,
                name,
                completion_kind(*kind),
                detail,
                "0",
            ) {
                break;
            }
        }
        for item in override_items {
            if items.len() >= MAX_COMPLETION_ITEMS {
                break;
            }
            items.push(item);
        }
        for keyword in JAVA_KEYWORDS {
            if !push_completion_item(
                &mut items,
                &mut seen,
                &prefix_lower,
                keyword,
                14,
                "keyword",
                "9",
            ) {
                break;
            }
        }
        for (name, kind, detail) in &local_symbols {
            if !push_completion_item(
                &mut items,
                &mut seen,
                &prefix_lower,
                name,
                completion_kind(*kind),
                detail,
                "1",
            ) {
                break;
            }
        }
        for (name, kind, detail) in &static_members {
            if !push_completion_item(
                &mut items,
                &mut seen,
                &prefix_lower,
                name,
                completion_kind(*kind),
                detail,
                "1",
            ) {
                break;
            }
        }
        let workspace_types: Vec<(String, SymbolKind, String, String, String)> = {
            let files = self.workspace_files();
            let mut types = Vec::new();
            for file in files {
                for symbol in &file.symbols {
                    if symbol.kind.is_type() {
                        types.push((
                            symbol.name.clone(),
                            symbol.kind,
                            symbol.detail.clone(),
                            file.package.clone(),
                            workspace_type_fqn(file, symbol),
                        ));
                    }
                }
            }
            types
        };
        for (name, kind, detail, package, fqn) in &workspace_types {
            if self.settings.type_is_filtered(package, name) {
                continue;
            }
            if !push_completion_item(
                &mut items,
                &mut seen,
                &prefix_lower,
                name,
                completion_kind(*kind),
                detail,
                &format!("2{:02}", self.settings.import_group_rank(package)),
            ) {
                break;
            }
            if let Some(document) = self.open.get(&uri)
                && let Some(edit) = import_additional_edit(document, fqn, name)
                && let Some(item) = items.last_mut()
            {
                item["additionalTextEdits"] = json!([edit]);
            }
        }
        for ty in builtins().types() {
            if self.settings.type_is_filtered(&ty.package, &ty.name) {
                continue;
            }
            let rank = self.settings.import_group_rank(&ty.package);
            if !push_completion_item(
                &mut items,
                &mut seen,
                &prefix_lower,
                &ty.name,
                completion_kind(ty.kind),
                &ty.detail,
                &format!("3{:02}", rank),
            ) {
                break;
            }
            if ty.package != "java.lang"
                && !ty.package.is_empty()
                && let Some(document) = self.open.get(&uri)
            {
                let fqn = format!("{}.{}", ty.package, ty.name);
                if let Some(edit) = import_additional_edit(document, &fqn, &ty.name)
                    && let Some(item) = items.last_mut()
                {
                    item["additionalTextEdits"] = json!([edit]);
                }
            }
        }
        let foreign = crate::foreign::snapshot();
        for (ty, _file) in foreign.types() {
            if self.settings.type_is_filtered(&ty.package, &ty.name) {
                continue;
            }
            let rank = self.settings.import_group_rank(&ty.package);
            if !push_completion_item(
                &mut items,
                &mut seen,
                &prefix_lower,
                &ty.name,
                completion_kind(ty.kind),
                &ty.detail,
                &format!("2{:02}", rank),
            ) {
                break;
            }
            if let Some(document) = self.open.get(&uri)
                && let Some(edit) = import_additional_edit(document, &ty.fqn, &ty.name)
                && let Some(item) = items.last_mut()
            {
                item["additionalTextEdits"] = json!([edit]);
            }
        }
        json!({"isIncomplete": false, "items": items})
    }

    fn signature_help(&mut self, params: &Value) -> Value {
        let Some((uri, offset)) = self.positioned(params) else {
            return Value::Null;
        };
        let _ = self.workspace_files();
        let (call, static_imports, local_signatures, target_types) = {
            let Some(document) = self.open.get(&uri) else {
                return Value::Null;
            };
            let Some(model) = document.model.as_ref() else {
                return Value::Null;
            };
            let Some(call) = model
                .calls
                .iter()
                .filter(|call| call.paren_start <= offset && offset <= call.paren_end)
                .max_by_key(|call| call.paren_start)
                .cloned()
            else {
                return Value::Null;
            };
            let static_imports: Vec<(String, bool)> = model
                .import_decls
                .iter()
                .filter(|import| import.is_static)
                .map(|import| (import.path.clone(), import.is_wildcard))
                .collect();
            let mut target_types: Vec<String> = Vec::new();
            if let Some(target) = call.target_display.as_ref().or(call.target_type.as_ref()) {
                target_types.push(target.clone());
            }
            if let Some(chain) = &call.receiver_chain {
                if chain.len() == 1 {
                    let name = &chain[0];
                    if !target_types
                        .iter()
                        .any(|target| split_type_display(target).0 == name)
                    {
                        if let Some(variable_type) =
                            model.variable_type_display(name, call.paren_start)
                        {
                            target_types.push(variable_type);
                        } else {
                            target_types.push(name.clone());
                        }
                    }
                } else if chain.len() >= 2 {
                    let mut current = model
                        .variable_type_display(&chain[0], call.paren_start)
                        .unwrap_or_else(|| chain[0].clone());
                    let mut known = {
                        let (base, _) = split_type_display(&current);
                        builtins().find_type(base).is_some()
                    };
                    if known {
                        for field in &chain[1..] {
                            let (base, _) = split_type_display(&current);
                            if let Some(next) = builtins().field_type(base, field) {
                                current = next;
                            } else {
                                known = false;
                                break;
                            }
                        }
                    }
                    if known
                        && !target_types.iter().any(|target| {
                            split_type_display(target).0 == split_type_display(&current).0
                        })
                    {
                        target_types.push(current);
                    }
                }
            }
            let mut local_signatures = Vec::new();
            for target_type in &target_types {
                let wanted_kind = if call.is_constructor {
                    SymbolKind::Constructor
                } else {
                    SymbolKind::Method
                };
                for member in model.all_members_with_inherited_for(target_type) {
                    if member.name == call.name && member.kind == wanted_kind {
                        local_signatures.push(member.detail);
                    }
                }
                if let Some(project_members) =
                    crate::semantic::members_for_model(model, target_type, true)
                {
                    for member in project_members {
                        if member.name == call.name && member.kind == wanted_kind {
                            local_signatures.push(member.detail);
                        }
                    }
                }
            }
            (call, static_imports, local_signatures, target_types)
        };
        let mut signatures = local_signatures;
        let wanted_kind = if call.is_constructor {
            SymbolKind::Constructor
        } else {
            SymbolKind::Method
        };
        for target_type in &target_types {
            let (target_base, _) = split_type_display(target_type);
            let owner_fqn = builtins().find_type(target_base).map(|ty| {
                if ty.package.is_empty() {
                    ty.name.clone()
                } else {
                    format!("{}.{}", ty.package, ty.name)
                }
            });
            for member in builtins().all_members_with_inherited_for(target_type) {
                if member.name == call.name && member.kind == wanted_kind {
                    let detail = owner_fqn
                        .as_deref()
                        .and_then(|fqn| {
                            crate::sourceparams::rewrite_detail(
                                fqn,
                                &member.name,
                                member.kind == SymbolKind::Constructor,
                                &member.detail,
                            )
                        })
                        .unwrap_or_else(|| member.detail.clone());
                    signatures.push(detail);
                }
            }
        }
        if signatures.is_empty() {
            for (path, wildcard) in &static_imports {
                let owner = if *wildcard {
                    path.strip_suffix(".*")
                } else if path
                    .rsplit_once('.')
                    .is_some_and(|(_, member)| member == call.name)
                {
                    path.rsplit_once('.').map(|(owner, _)| owner)
                } else {
                    None
                };
                let Some(owner) = owner else {
                    continue;
                };
                let Some(ty) = builtins().find_fqn(owner) else {
                    continue;
                };
                for member in builtins().all_members_with_inherited(&ty.name) {
                    if member.name == call.name && member.kind == SymbolKind::Method {
                        let detail = crate::sourceparams::rewrite_detail(
                            owner,
                            &member.name,
                            false,
                            &member.detail,
                        )
                        .unwrap_or_else(|| member.detail.clone());
                        signatures.push(detail);
                    }
                }
            }
        }
        if signatures.is_empty() {
            let discovered: Vec<String> = {
                let files = self.workspace_files();
                let mut found = Vec::new();
                for target_type in &target_types {
                    let (base, _) = split_type_display(target_type);
                    for file in files {
                        for symbol in &file.symbols {
                            if symbol.name == call.name
                                && symbol.kind == wanted_kind
                                && symbol.container.as_deref() == Some(base)
                            {
                                found.push(symbol.detail.clone());
                            }
                        }
                    }
                }
                found
            };
            for raw in discovered {
                let substituted = target_types.iter().find_map(|target_type| {
                    self.resolve_member_detail_in_hierarchy(
                        target_type,
                        &call.name,
                        wanted_kind,
                        &mut HashSet::new(),
                        0,
                    )
                });
                signatures.push(substituted.unwrap_or(raw));
            }
        }
        if signatures.is_empty() {
            return Value::Null;
        }
        // Deduplicate identical details while preserving overload order.
        let mut unique = Vec::new();
        for detail in signatures {
            if !unique.contains(&detail) {
                unique.push(detail);
            }
        }
        let active_parameter = {
            if let Some((index, _)) = call
                .args
                .iter()
                .enumerate()
                .find(|(_, (start, end))| *start <= offset && offset <= *end)
            {
                index
            } else {
                call.args
                    .iter()
                    .filter(|(start, _)| *start < offset)
                    .count()
            }
        };
        let mut entries: Vec<(String, Vec<String>)> = unique
            .into_iter()
            .map(|detail| {
                let params = signature_parameters(&detail);
                (detail, params)
            })
            .collect();
        let _ = self.workspace_files();
        let hierarchy = TypeHierarchy::new(&self.open, self.files.as_deref().unwrap_or(&[]));
        let provided = call.args.len();
        let mut arg_types: Vec<Option<String>> = call.arg_types.clone();
        while arg_types.len() < provided {
            arg_types.push(None);
        }
        let mut active_signature = 0usize;
        let mut best_score = i32::MIN;
        for (index, (_, params)) in entries.iter().enumerate() {
            let param_info: Vec<(String, bool)> = params
                .iter()
                .map(|param| signature_param_base(param))
                .collect();
            let has_varargs = param_info.last().is_some_and(|(_, varargs)| *varargs);
            let compatible = if has_varargs {
                !param_info.is_empty()
            } else {
                params.len() > active_parameter || (params.is_empty() && provided == 0)
            };
            let mut score = if compatible { 0 } else { -100 };
            if provided == params.len() {
                score += 3;
            }
            if !has_varargs && provided > params.len() {
                score -= 30;
            }
            for (arg_index, argument) in arg_types.iter().enumerate().take(provided) {
                if let Some((base, varargs)) = param_info.get(arg_index) {
                    score += score_argument(argument.as_deref(), base, *varargs, &hierarchy);
                } else if has_varargs && !param_info.is_empty() {
                    let (base, varargs) = param_info.last().unwrap();
                    score += score_argument(argument.as_deref(), base, *varargs, &hierarchy);
                } else {
                    score -= 10;
                }
            }
            if score > best_score {
                best_score = score;
                active_signature = index;
            }
        }
        if let Some(engine_sig) = {
            let document = self.open.get(&uri);
            document
                .and_then(|doc| doc.model.as_ref())
                .and_then(|model| model.analysis.as_ref())
                .and_then(|analysis| {
                    analysis
                        .calls
                        .iter()
                        .filter(|call| {
                            call.chosen.is_some()
                                && call.paren_start <= offset
                                && offset <= call.paren_end
                        })
                        .max_by_key(|call| call.paren_start)
                        .map(|call| call.display_signature())
                })
        } {
            if let Some(index) = entries.iter().position(|(detail, _)| detail == &engine_sig) {
                active_signature = index;
            } else {
                let params = signature_parameters(&engine_sig);
                entries.push((engine_sig, params));
                active_signature = entries.len() - 1;
            }
        }
        let signatures: Vec<Value> = entries
            .iter()
            .map(|(detail, params)| {
                let parameters: Vec<Value> = params
                    .iter()
                    .map(|parameter| json!({"label": parameter}))
                    .collect();
                json!({"label": detail, "parameters": parameters})
            })
            .collect();
        let active = entries
            .get(active_signature)
            .map(|(_, params)| {
                if params.is_empty() {
                    0
                } else {
                    active_parameter.min(params.len() - 1)
                }
            })
            .unwrap_or(0);
        json!({
            "signatures": signatures,
            "activeSignature": active_signature,
            "activeParameter": active
        })
    }

    fn code_action(&mut self, params: &Value) -> Value {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return Value::Array(Vec::new());
        };
        let only: Option<Vec<String>> = params
            .pointer("/context/only")
            .and_then(Value::as_array)
            .map(|kinds| {
                kinds
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            });
        let allowed = |kind: &str| {
            only.as_ref().is_none_or(|kinds| {
                kinds.is_empty()
                    || kinds.iter().any(|requested| {
                        kind == requested || kind.starts_with(&format!("{requested}."))
                    })
            })
        };
        // Collect workspace type candidates before borrowing the document so
        // add-import quick fixes can resolve project types too.
        let workspace_types: Vec<(String, String)> =
            if allowed("quickfix") && self.open.contains_key(uri) {
                let _ = self.workspace_files();
                let mut types: Vec<(String, String)> = Vec::new();
                for file in self.files.as_deref().unwrap_or(&[]) {
                    if file.package.is_empty() {
                        continue;
                    }
                    for symbol in &file.symbols {
                        if !symbol.kind.is_type() {
                            continue;
                        }
                        let fqn = format!("{}.{}", file.package, symbol.name);
                        if !types.iter().any(|(existing, _)| existing == &fqn) {
                            types.push((fqn, symbol.name.clone()));
                        }
                    }
                }
                let foreign = crate::foreign::snapshot();
                for (ty, _file) in foreign.types() {
                    if ty.package.is_empty() {
                        continue;
                    }
                    if !types.iter().any(|(existing, _)| existing == &ty.fqn) {
                        types.push((ty.fqn.clone(), ty.name.clone()));
                    }
                }
                types
            } else {
                Vec::new()
            };
        let workspace_known = self.files.is_some();
        let extra_actions = if allowed("refactor") {
            refactor::code_action_extras(self, uri, params)
        } else {
            Vec::new()
        };
        let Some(document) = self.open.get(uri) else {
            return Value::Array(Vec::new());
        };
        let mut actions = Vec::new();
        let Some(model) = document.model.as_ref() else {
            return Value::Array(actions);
        };

        if allowed("source.organizeImports")
            && let Some((range, new_text)) = organize_imports_edit(document, &self.settings.imports)
        {
            actions.push(json!({
                "title": "Organize imports",
                "kind": "source.organizeImports",
                "edit": edit_for_uri(uri, vec![json!({"range": range, "newText": new_text})])
            }));
        }

        if allowed("source.generate")
            && let Some(start) = params
                .pointer("/range/start")
                .and_then(|position| serde_json::from_value::<Position>(position.clone()).ok())
        {
            let offset = document.lines.offset(&document.text, start);
            if let Some((type_name, insert_offset, new_text)) =
                generate::getters_and_setters(&document.text, model, offset)
            {
                let range = document
                    .lines
                    .range(&document.text, insert_offset, insert_offset);
                actions.push(json!({
                    "title": format!("Generate getters and setters for '{type_name}'"),
                    "kind": "source.generate",
                    "edit": edit_for_uri(uri, vec![json!({"range": range, "newText": new_text})])
                }));
            }
            if let Some((type_name, insert_offset, new_text)) =
                generate::constructor_with_fields(&document.text, model, offset)
            {
                let range = document
                    .lines
                    .range(&document.text, insert_offset, insert_offset);
                actions.push(json!({
                    "title": format!("Generate constructor using fields for '{type_name}'"),
                    "kind": "source.generate",
                    "edit": edit_for_uri(uri, vec![json!({"range": range, "newText": new_text})])
                }));
            }
            if let Some((type_name, insert_offset, new_text)) =
                generate::object_methods(&document.text, model, offset)
            {
                let range = document
                    .lines
                    .range(&document.text, insert_offset, insert_offset);
                actions.push(json!({
                    "title": format!("Generate toString, equals and hashCode for '{type_name}'"),
                    "kind": "source.generate",
                    "edit": edit_for_uri(uri, vec![json!({"range": range, "newText": new_text})])
                }));
            }
        }

        if allowed("refactor.extract")
            && let Some(range) = params
                .get("range")
                .and_then(|value| serde_json::from_value::<Range>(value.clone()).ok())
        {
            let start = document.lines.offset(&document.text, range.start);
            let end = document.lines.offset(&document.text, range.end);
            push_extract_actions(document, model, uri, start, end, &mut actions);
        }

        if allowed("refactor.inline")
            && let Some(start_pos) = params
                .pointer("/range/start")
                .and_then(|value| serde_json::from_value::<Position>(value.clone()).ok())
        {
            let start = document.lines.offset(&document.text, start_pos);
            let end_pos = params
                .pointer("/range/end")
                .and_then(|value| serde_json::from_value::<Position>(value.clone()).ok())
                .unwrap_or(start_pos);
            let end = document.lines.offset(&document.text, end_pos).max(start);
            let (inline_start, inline_end) = if start < end {
                trimmed_selection(&document.text, start, end)
                    .map(|(start, end, _)| (start, end))
                    .unwrap_or((start, end))
            } else {
                (start, start)
            };
            push_inline_variable_action(
                document,
                model,
                uri,
                inline_start,
                inline_end,
                &mut actions,
            );
            push_inline_constant_action(
                document,
                model,
                uri,
                inline_start,
                inline_end,
                &mut actions,
            );
            push_inline_method_action(document, model, uri, inline_start, inline_end, &mut actions);
        }

        if allowed("quickfix") {
            let mut seen_imports: HashSet<(String, bool)> = HashSet::new();
            let mut single_types: HashMap<String, String> = HashMap::new();
            for import in &model.import_decls {
                if !seen_imports.insert((import.path.clone(), import.is_static)) {
                    if let Some(range) =
                        line_removal_range(document, import.span_start, import.span_end)
                    {
                        actions.push(json!({
                            "title": format!("Remove duplicate import '{}'", import.path),
                            "kind": "quickfix",
                            "edit": edit_for_uri(uri, vec![json!({"range": range, "newText": ""})])
                        }));
                    }
                } else if !import.is_static && !import.is_wildcard && !import.simple_name.is_empty()
                {
                    if let Some(previous) = single_types.get(&import.simple_name) {
                        if previous != &import.path
                            && let Some(range) =
                                line_removal_range(document, import.span_start, import.span_end)
                        {
                            actions.push(json!({
                                "title": format!("Remove conflicting import '{}'", import.path),
                                "kind": "quickfix",
                                "edit": edit_for_uri(uri, vec![json!({"range": range, "newText": ""})])
                            }));
                        }
                    } else {
                        single_types.insert(import.simple_name.clone(), import.path.clone());
                    }
                }
            }
            for import in unused_imports(document) {
                if let Some(range) =
                    line_removal_range(document, import.span_start, import.span_end)
                {
                    actions.push(json!({
                        "title": format!("Remove unused import '{}'", import.path),
                        "kind": "quickfix",
                        "edit": edit_for_uri(uri, vec![json!({"range": range, "newText": ""})])
                    }));
                }
            }

            // Quick fix: remove duplicate method/constructor or add a missing return.
            if let Some(start) = params
                .pointer("/range/start")
                .and_then(|position| serde_json::from_value::<Position>(position.clone()).ok())
            {
                let offset = document.lines.offset(&document.text, start);
                let len = document.text.len();
                for issue in &model.issues {
                    if offset < issue.start || offset > issue.end {
                        continue;
                    }
                    if issue.message.starts_with("duplicate method")
                        || issue.message.starts_with("duplicate constructor")
                    {
                        if let Some(symbol) = document.index.symbols.iter().find(|symbol| {
                            symbol.name_start == issue.start
                                && symbol.name_end == issue.end
                                && matches!(
                                    symbol.kind,
                                    SymbolKind::Method | SymbolKind::Constructor
                                )
                        }) && let Some(range) =
                            line_removal_range(document, symbol.start, symbol.end)
                        {
                            actions.push(json!({
                                "title": format!("Remove {}", issue.message),
                                "kind": "quickfix",
                                "edit": edit_for_uri(uri, vec![json!({"range": range, "newText": ""})])
                            }));
                        }
                    } else if issue.message == "missing return statement" {
                        let Some(symbol) = document.index.symbols.iter().find(|symbol| {
                            symbol.name_start == issue.start
                                && symbol.name_end == issue.end
                                && symbol.kind == SymbolKind::Method
                        }) else {
                            continue;
                        };
                        let Some(close_brace) = document.text[..symbol.end.min(len)].rfind('}')
                        else {
                            continue;
                        };
                        let return_display = model
                            .types
                            .iter()
                            .flat_map(|ty| ty.members.iter())
                            .find(|member| {
                                member.name_start == issue.start && member.name_end == issue.end
                            })
                            .map(|member| member.type_display.as_str())
                            .unwrap_or("");
                        let default_value = default_return_value(return_display);
                        let close_line_start = document.text[..close_brace]
                            .rfind('\n')
                            .map_or(0, |index| index + 1);
                        let decl_line_start = document.text[..symbol.start.min(len)]
                            .rfind('\n')
                            .map_or(0, |index| index + 1);
                        let decl_indent: String = document.text
                            [decl_line_start..symbol.start.min(len)]
                            .chars()
                            .take_while(|ch| *ch == ' ' || *ch == '\t')
                            .collect();
                        let indent = format!("{decl_indent}    ");
                        let (range, new_text) = if document.text[close_line_start..close_brace]
                            .trim()
                            .is_empty()
                        {
                            (
                                document.lines.range(
                                    &document.text,
                                    close_line_start,
                                    close_line_start,
                                ),
                                format!("{indent}return {default_value};\n"),
                            )
                        } else {
                            (
                                document
                                    .lines
                                    .range(&document.text, close_brace, close_brace),
                                format!(" return {default_value}; "),
                            )
                        };
                        actions.push(json!({
                            "title": format!("Add 'return {default_value};'"),
                            "kind": "quickfix",
                            "edit": edit_for_uri(uri, vec![json!({"range": range, "newText": new_text})])
                        }));
                    } else if issue.message == "missing return value" {
                        let return_display = document
                            .index
                            .symbols
                            .iter()
                            .find(|symbol| {
                                symbol.kind == SymbolKind::Method
                                    && symbol.start <= issue.start
                                    && issue.start <= symbol.end
                            })
                            .and_then(|symbol| {
                                model
                                    .types
                                    .iter()
                                    .flat_map(|ty| ty.members.iter())
                                    .find(|member| {
                                        member.kind == SymbolKind::Method
                                            && member.name_start == symbol.name_start
                                            && member.name_end == symbol.name_end
                                    })
                                    .map(|member| member.type_display.clone())
                            });
                        let Some(return_display) = return_display else {
                            continue;
                        };
                        let default_value = default_return_value(&return_display);
                        let range = document.lines.range(
                            &document.text,
                            issue.end.min(len),
                            issue.end.min(len),
                        );
                        actions.push(json!({
                            "title": format!("Add return value '{default_value}'"),
                            "kind": "quickfix",
                            "edit": edit_for_uri(uri, vec![json!({"range": range, "newText": format!(" {default_value}")})])
                        }));
                    } else if issue.message == "cannot return a value from void method" {
                        let range = document.lines.range(
                            &document.text,
                            issue.start.min(len),
                            issue.end.min(len),
                        );
                        actions.push(json!({
                            "title": "Remove return value",
                            "kind": "quickfix",
                            "edit": edit_for_uri(uri, vec![json!({"range": range, "newText": "return;"})])
                        }));
                    } else if issue.message.starts_with("incompatible types: ") {
                        let handled_by_analysis = model.analysis.as_ref().is_some_and(|analysis| {
                            analysis.diagnostics.iter().any(|diagnostic| {
                                diagnostic.code == "incompatible-types"
                                    && diagnostic.start == issue.start
                                    && diagnostic.end == issue.end
                            })
                        });
                        if !handled_by_analysis {
                            push_incompatible_type_quickfix(
                                document,
                                model,
                                uri,
                                issue,
                                &mut actions,
                            );
                        }
                    } else if issue.message.starts_with("no suitable method ")
                        || issue.message.starts_with("no suitable constructor ")
                    {
                        push_call_signature_quickfix(document, model, uri, issue, &mut actions);
                    } else if let Some((name, owner)) =
                        parse_cannot_find_message(&issue.message, "cannot find method '")
                    {
                        let synthetic = unresolved::UnresolvedIssue {
                            start: issue.start,
                            end: issue.end,
                            message: issue.message.clone(),
                            code: "unresolved-method",
                            name: name.to_owned(),
                        };
                        let _ = owner;
                        push_create_method_quickfix(document, model, uri, &synthetic, &mut actions);
                    } else if let Some((name, owner)) =
                        parse_cannot_find_message(&issue.message, "cannot find field '")
                    {
                        push_create_field_quickfix(
                            document,
                            model,
                            uri,
                            name,
                            owner,
                            issue,
                            &mut actions,
                        );
                    }
                }
            }

            // Quick fixes for unresolved/flow diagnostics (checked exceptions,
            // definite assignment) on the current document.
            if let Some(start) = params
                .pointer("/range/start")
                .and_then(|position| serde_json::from_value::<Position>(position.clone()).ok())
            {
                let offset = document.lines.offset(&document.text, start);
                let mut flow_issues = unresolved::definite_assignment_issues(
                    model,
                    &document.text,
                    &document.index.tokens,
                );
                if model.analysis.is_none() || !workspace_known {
                    flow_issues.extend(unresolved::checked_exception_issues(model));
                }
                for issue in flow_issues {
                    if offset < issue.start || offset > issue.end {
                        continue;
                    }
                    if issue.code == "not-initialized" {
                        push_not_initialized_quickfix(document, model, uri, &issue, &mut actions);
                    } else if issue.code == "checked-exception" {
                        push_checked_exception_quickfix(document, model, uri, &issue, &mut actions);
                    }
                }
            }

            // Quick fixes for diagnostics produced by the structured type engine.
            if let Some(start) = params
                .pointer("/range/start")
                .and_then(|position| serde_json::from_value::<Position>(position.clone()).ok())
                && let Some(analysis) = model.analysis.as_ref()
            {
                let offset = document.lines.offset(&document.text, start);
                for issue in &analysis.diagnostics {
                    if offset < issue.start || offset > issue.end {
                        continue;
                    }
                    if issue.code == "checked-exception" {
                        let rest = issue
                            .message
                            .strip_prefix("unreported exception ")
                            .unwrap_or("");
                        let exception = rest.split(';').next().unwrap_or("").trim();
                        if exception.is_empty() {
                            continue;
                        }
                        let synthetic = unresolved::UnresolvedIssue {
                            start: issue.start,
                            end: issue.end,
                            message: issue.message.clone(),
                            code: "checked-exception",
                            name: exception.rsplit('.').next().unwrap_or(exception).to_owned(),
                        };
                        push_checked_exception_quickfix(
                            document,
                            model,
                            uri,
                            &synthetic,
                            &mut actions,
                        );
                        let text = &document.text;
                        let line_start = text[..issue.start.min(text.len())]
                            .rfind('\n')
                            .map_or(0, |index| index + 1);
                        let line_end = text[issue.end.min(text.len())..]
                            .find('\n')
                            .map_or(text.len(), |index| issue.end.min(text.len()) + index);
                        let line_text = &text[line_start..line_end];
                        let indent: String = line_text
                            .chars()
                            .take_while(|ch| *ch == ' ' || *ch == '\t')
                            .collect();
                        let stmt = line_text.trim();
                        if !stmt.is_empty() && stmt.ends_with(';') {
                            let range = document.lines.range(
                                text,
                                line_start,
                                (line_end + 1).min(text.len()),
                            );
                            let catch_exception = resolved_exception_name(
                                document,
                                model,
                                issue.start,
                                issue.end,
                                exception,
                            );
                            let new_text = format!(
                                "{indent}try {{\n{indent}    {stmt}\n{indent}}} catch ({catch_exception} e) {{\n{indent}    e.printStackTrace();\n{indent}}}\n"
                            );
                            actions.push(json!({
                                "title": format!("Surround with try/catch for '{exception}'"),
                                "kind": "quickfix",
                                "edit": edit_for_uri(uri, vec![json!({
                                    "range": range,
                                    "newText": new_text
                                })])
                            }));
                        }
                    } else if issue.code == "unresolved-method" {
                        let Some(call) = analysis
                            .calls
                            .iter()
                            .find(|call| {
                                !call.is_constructor
                                    && issue.start >= call.name_start
                                    && issue.start <= call.name_end.max(call.name_end)
                            })
                            .or_else(|| {
                                analysis.calls.iter().find(|call| {
                                    !call.is_constructor && call.name_start == issue.start
                                })
                            })
                        else {
                            continue;
                        };
                        let owner = if call.owner_name.is_empty() {
                            call.owner_key.clone()
                        } else {
                            call.owner_name.clone()
                        };
                        let synthetic = unresolved::UnresolvedIssue {
                            start: issue.start,
                            end: issue.end,
                            message: format!("cannot find method '{}' in '{owner}'", call.name),
                            code: "unresolved-method",
                            name: call.name.clone(),
                        };
                        push_create_method_quickfix(document, model, uri, &synthetic, &mut actions);
                    } else if issue.code == "unresolved-field" {
                        let Some(site) = model.field_sites.iter().find(|site| {
                            issue.start >= site.name_start && issue.start <= site.name_end
                        }) else {
                            continue;
                        };
                        let display = site
                            .target_display
                            .as_deref()
                            .or(site.target_type.as_deref())
                            .unwrap_or("");
                        let (base, _) = split_type_display(display);
                        let owner = base.rsplit('.').next().unwrap_or(base);
                        if owner.is_empty() {
                            continue;
                        }
                        push_create_field_quickfix(
                            document,
                            model,
                            uri,
                            &site.name,
                            owner,
                            &crate::java::Issue {
                                start: issue.start,
                                end: issue.end,
                                message: format!("cannot find field '{}' in '{owner}'", site.name),
                            },
                            &mut actions,
                        );
                    } else if matches!(
                        issue.code,
                        "no-suitable-method" | "unresolved-constructor" | "ambiguous-call"
                    ) {
                        let is_constructor = issue.code == "unresolved-constructor";
                        let name = issue
                            .message
                            .rsplit_once(" for ")
                            .map(|(_, name)| name.trim().to_owned())
                            .unwrap_or_default();
                        if name.is_empty() {
                            continue;
                        }
                        let message = if is_constructor {
                            format!("no suitable constructor for '{name}' with 0 argument(s)")
                        } else {
                            format!("no suitable method '{name}' for 0 argument(s)")
                        };
                        push_call_signature_quickfix(
                            document,
                            model,
                            uri,
                            &crate::java::Issue {
                                start: issue.start,
                                end: issue.end,
                                message,
                            },
                            &mut actions,
                        );
                    } else if issue.code == "not-initialized" {
                        let name = issue
                            .message
                            .strip_prefix("variable ")
                            .and_then(|rest| rest.split_whitespace().next())
                            .unwrap_or("");
                        if !name.is_empty() {
                            let synthetic = unresolved::UnresolvedIssue {
                                start: issue.start,
                                end: issue.end,
                                message: issue.message.clone(),
                                code: "not-initialized",
                                name: name.to_owned(),
                            };
                            push_not_initialized_quickfix(
                                document,
                                model,
                                uri,
                                &synthetic,
                                &mut actions,
                            );
                        }
                    } else if issue.code == "incompatible-types" || issue.code == "lambda-return" {
                        push_structured_incompatible_quickfix(
                            document,
                            model,
                            uri,
                            issue,
                            &mut actions,
                        );
                    }
                }
            }

            // Quick fixes for unresolved imports and unresolved type names.
            if let Some(start) = params
                .pointer("/range/start")
                .and_then(|position| serde_json::from_value::<Position>(position.clone()).ok())
            {
                let offset = document.lines.offset(&document.text, start);
                for issue in unresolved::analyze(
                    model,
                    &document.index.tokens,
                    &document.text,
                    workspace_known,
                ) {
                    if offset < issue.start || offset > issue.end {
                        continue;
                    }
                    if issue.code == "unresolved-import" {
                        if let Some(import) = model.import_decls.iter().find(|import| {
                            import.span_start == issue.start && import.span_end == issue.end
                        }) && let Some(range) =
                            line_removal_range(document, import.span_start, import.span_end)
                        {
                            actions.push(json!({
                                "title": format!("Remove unresolved import '{}'", import.path),
                                "kind": "quickfix",
                                "edit": edit_for_uri(uri, vec![json!({"range": range, "newText": ""})])
                            }));
                        }
                    } else if issue.code == "unresolved-type"
                        && is_valid_java_identifier(&issue.name)
                        && let Some(path) = &document.path
                    {
                        let target = path.with_file_name(format!("{}.java", issue.name));
                        let new_uri = path_to_uri(&target);
                        let content = if model.package.is_empty() {
                            format!("public class {} {{\n}}\n", issue.name)
                        } else {
                            format!(
                                "package {};\n\npublic class {} {{\n}}\n",
                                model.package, issue.name
                            )
                        };
                        let title = if model.package.is_empty() {
                            format!("Create class '{}'", issue.name)
                        } else {
                            format!(
                                "Create class '{}' in package '{}'",
                                issue.name, model.package
                            )
                        };
                        actions.push(json!({
                            "title": title,
                            "kind": "quickfix",
                            "edit": {
                                "documentChanges": [
                                    {
                                        "kind": "create",
                                        "uri": new_uri,
                                        "options": {"ignoreIfExists": true}
                                    },
                                    {
                                        "textDocument": {"uri": new_uri, "version": null},
                                        "edits": [{
                                            "range": {
                                                "start": {"line": 0, "character": 0},
                                                "end": {"line": 0, "character": 0}
                                            },
                                            "newText": content
                                        }]
                                    }
                                ]
                            }
                        }));
                    } else if issue.code == "unresolved-method" {
                        push_create_method_quickfix(document, model, uri, &issue, &mut actions);
                    }
                }
            }

            // Quick fix: generate missing @Override / interface method stubs.
            if let Some(start) = params
                .pointer("/range/start")
                .and_then(|position| serde_json::from_value::<Position>(position.clone()).ok())
            {
                let offset = document.lines.offset(&document.text, start);
                if let Some((type_name, stubs, insert_offset, new_text)) =
                    overrides::missing_overrides_for_offset(&document.text, model, offset)
                {
                    let type_is_enum = model.types.iter().any(|ty| {
                        ty.name == type_name
                            && ty.kind == SymbolKind::Enum
                            && ty.span_start <= offset
                            && offset <= ty.span_end
                    });
                    let allows_fix = |message: &str| {
                        !type_is_enum
                            && message.contains("does not override abstract method")
                            && message
                                .split("does not override abstract method")
                                .nth(1)
                                .and_then(|rest| rest.trim().split(['(', ' ', ')']).next())
                                .is_some_and(|name| {
                                    !name.is_empty() && stubs.iter().any(|stub| stub.name == name)
                                })
                    };
                    let mut overlapping_errors = false;
                    let mut all_relevant = true;
                    for issue in &document.index.issues {
                        if offset >= issue.start && offset <= issue.end {
                            overlapping_errors = true;
                            if !allows_fix(&issue.message) {
                                all_relevant = false;
                            }
                        }
                    }
                    if let Some(analysis) = &model.analysis {
                        for diagnostic in &analysis.diagnostics {
                            if diagnostic.severity == 1
                                && offset >= diagnostic.start
                                && offset <= diagnostic.end
                            {
                                overlapping_errors = true;
                                if !allows_fix(&diagnostic.message) {
                                    all_relevant = false;
                                }
                            }
                        }
                    }
                    let extra_issues = unresolved::definite_assignment_issues(
                        model,
                        &document.text,
                        &document.index.tokens,
                    )
                    .into_iter()
                    .chain(unresolved::analyze(
                        model,
                        &document.index.tokens,
                        &document.text,
                        workspace_known,
                    ));
                    for issue in extra_issues {
                        if offset >= issue.start && offset <= issue.end {
                            overlapping_errors = true;
                            if !allows_fix(&issue.message) {
                                all_relevant = false;
                            }
                        }
                    }
                    if !overlapping_errors || all_relevant {
                        let range =
                            document
                                .lines
                                .range(&document.text, insert_offset, insert_offset);
                        actions.push(json!({
                            "title": format!("Override/implement {} method(s) in '{}'", stubs.len(), type_name),
                            "kind": "quickfix",
                            "edit": edit_for_uri(uri, vec![json!({"range": range, "newText": new_text})])
                        }));
                    }
                }
            }

            // Quick fix: add an import for a builtin or workspace type name
            // under the cursor.
            if let Some(start) = params
                .pointer("/range/start")
                .and_then(|position| serde_json::from_value::<Position>(position.clone()).ok())
            {
                let offset = document.lines.offset(&document.text, start);
                if let Some(token_index) =
                    java::token_at(&document.index.tokens, &document.text, offset)
                {
                    let token = document.index.tokens[token_index];
                    let name = java::token_text(&document.text, &token);
                    let preceded_by_dot = token_index > 0
                        && document.index.tokens[token_index - 1].kind == TokKind::Dot;
                    let in_import = model.import_decls.iter().any(|import| {
                        token.start >= import.span_start && token.end <= import.span_end
                    });
                    let declared_here = model
                        .types
                        .iter()
                        .any(|declared| declared.name == name && declared.kind.is_type());
                    if !preceded_by_dot && !in_import && !declared_here {
                        let mut offered: HashSet<String> = HashSet::new();
                        let mut push_add_import = |fqn: String| {
                            if !offered.insert(fqn.clone()) {
                                return;
                            }
                            let (insert_offset, new_text) = if let Some(last) = model
                                .import_decls
                                .iter()
                                .max_by_key(|import| import.span_end)
                            {
                                (last.span_end, format!("\nimport {fqn};"))
                            } else if let Some((_, end)) = model.package_span {
                                (end, format!("\nimport {fqn};"))
                            } else {
                                (0, format!("import {fqn};\n\n"))
                            };
                            let range =
                                document
                                    .lines
                                    .range(&document.text, insert_offset, insert_offset);
                            actions.push(json!({
                                "title": format!("Add import '{fqn}'"),
                                "kind": "quickfix",
                                "isPreferred": true,
                                "edit": edit_for_uri(uri, vec![json!({"range": range, "newText": new_text})])
                            }));
                        };
                        let lang_type = builtins()
                            .find_type(name)
                            .is_some_and(|ty| ty.package == "java.lang");
                        if let Some(ty) = builtins().find_type(name)
                            && ty.package != "java.lang"
                        {
                            let already_imported = model.import_decls.iter().any(|import| {
                                (!import.is_static
                                    && !import.is_wildcard
                                    && import.simple_name == name)
                                    || (!import.is_static
                                        && import.is_wildcard
                                        && import.path == format!("{}.*", ty.package))
                            });
                            if !already_imported {
                                push_add_import(format!("{}.{}", ty.package, ty.name));
                            }
                        }
                        if !lang_type {
                            for (fqn, simple) in &workspace_types {
                                if simple != name {
                                    continue;
                                }
                                let Some((package, _)) = fqn.rsplit_once('.') else {
                                    continue;
                                };
                                if package == model.package {
                                    continue;
                                }
                                let already_imported = model.import_decls.iter().any(|import| {
                                    (!import.is_static
                                        && !import.is_wildcard
                                        && import.simple_name == name)
                                        || (!import.is_static
                                            && import.is_wildcard
                                            && import.path == format!("{package}.*"))
                                });
                                if !already_imported {
                                    push_add_import(fqn.clone());
                                }
                            }
                        }
                    }
                }
            }
        }
        actions.extend(extra_actions);
        let mut seen_actions = HashSet::new();
        let mut actions: Vec<Value> = actions
            .into_iter()
            .filter(|action| {
                let key = serde_json::to_string(action).unwrap_or_default();
                seen_actions.insert(key)
            })
            .collect();
        let mut preferred = Vec::new();
        let mut rest = Vec::new();
        for action in actions.drain(..) {
            if action.get("isPreferred").and_then(Value::as_bool) == Some(true) {
                preferred.push(action);
            } else {
                rest.push(action);
            }
        }
        preferred.extend(rest);
        Value::Array(preferred)
    }

    fn code_lens(&mut self, params: &Value) -> Value {
        if !self.settings.code_lens {
            return Value::Array(Vec::new());
        }
        let Some(uri) = params
            .pointer("/textDocument/uri")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return Value::Array(Vec::new());
        };
        let fingerprint = {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            self.open
                .get(&uri)
                .map(|document| document.text.hash(&mut hasher));
            self.files.is_some().hash(&mut hasher);
            hasher.finish()
        };
        if let Some((cached, value)) = self.code_lens_cache.get(&uri)
            && *cached == fingerprint
        {
            return value.clone();
        }
        let result = self.compute_code_lens(&uri, &fingerprint);
        self.code_lens_cache
            .insert(uri, (fingerprint, result.clone()));
        result
    }

    fn compute_code_lens(&mut self, uri: &str, _fingerprint: &u64) -> Value {
        let uri = uri.to_owned();
        let _ = self.workspace_files();
        let candidates: Vec<(Range, String, SymbolKind, String, Option<String>, usize)> = {
            let Some(document) = self.open.get(&uri) else {
                return Value::Array(Vec::new());
            };
            let symbols = &document.index.symbols;
            symbols
                .iter()
                .filter(|symbol| symbol.kind.is_type() || symbol.kind == SymbolKind::Method)
                .filter_map(|symbol| {
                    let owner = if symbol.kind == SymbolKind::Method {
                        Some(symbols.get(symbol.parent?)?.name.clone())
                    } else {
                        None
                    };
                    Some((
                        document
                            .lines
                            .range(&document.text, symbol.name_start, symbol.name_end),
                        symbol.name.clone(),
                        symbol.kind,
                        symbol.detail.clone(),
                        owner,
                        symbol.name_start,
                    ))
                })
                .collect()
        };
        if candidates.is_empty() {
            return Value::Array(Vec::new());
        }
        let mut lenses = Vec::new();
        {
            let files = self.files.as_deref().unwrap_or(&[]);
            let implementations = self.settings.code_vision_implementations;
            let mut descendants_cache: HashMap<String, HashSet<String>> = HashMap::new();
            for (range, name, kind, detail, owner, _) in &candidates {
                if !implementations {
                    break;
                }
                if kind.is_type() {
                    let descendants = descendants_cache
                        .entry(name.clone())
                        .or_insert_with(|| type_descendants(files, name));
                    let count = files
                        .iter()
                        .flat_map(|file| file.symbols.iter())
                        .filter(|symbol| {
                            symbol.kind.is_type()
                                && symbol.name != *name
                                && descendants.contains(&symbol.name)
                        })
                        .count();
                    if count > 0 {
                        let title = if count == 1 {
                            "1 implementation".to_owned()
                        } else {
                            format!("{count} implementations")
                        };
                        let start = serde_json::to_value(range.start).unwrap_or(Value::Null);
                        lenses.push(json!({
                            "range": range,
                            "command": {
                                "title": title,
                                "command": "arro-jls.showReferences",
                                "arguments": [uri, start, []]
                            }
                        }));
                    }
                } else if let Some(owner) = owner {
                    if detail.split_whitespace().any(|word| word == "static") {
                        continue;
                    }
                    let descendants = descendants_cache
                        .entry(owner.clone())
                        .or_insert_with(|| type_descendants(files, owner));
                    let params = erased_method_params(detail);
                    let count = files
                        .iter()
                        .flat_map(|file| file.symbols.iter())
                        .filter(|symbol| {
                            symbol.kind == SymbolKind::Method
                                && symbol.name == *name
                                && symbol
                                    .container
                                    .as_deref()
                                    .is_some_and(|container| descendants.contains(container))
                                && erased_method_params(&symbol.detail) == params
                        })
                        .count();
                    if count > 0 {
                        let title = if count == 1 {
                            "1 override".to_owned()
                        } else {
                            format!("{count} overrides")
                        };
                        let start = serde_json::to_value(range.start).unwrap_or(Value::Null);
                        lenses.push(json!({
                            "range": range,
                            "command": {
                                "title": title,
                                "command": "arro-jls.showReferences",
                                "arguments": [uri, start, []]
                            }
                        }));
                    }
                }
            }
        }
        let mut reference_source_cache: HashMap<PathBuf, CachedSourceFile> = HashMap::new();
        let usages = self.settings.code_vision_usages;
        for (range, _, _, _, _, name_start) in &candidates {
            if !usages {
                break;
            }
            let Some((_, locations)) =
                self.find_occurrences_cached(&uri, *name_start, false, &mut reference_source_cache)
            else {
                continue;
            };
            let count = locations.len();
            if count == 0 {
                continue;
            }
            let title = if count == 1 {
                "1 reference".to_owned()
            } else {
                format!("{count} references")
            };
            let start = serde_json::to_value(range.start).unwrap_or(Value::Null);
            let location_values: Vec<Value> = locations
                .iter()
                .map(|location| json!({"uri": location.uri, "range": location.range}))
                .collect();
            lenses.push(json!({
                "range": range,
                "command": {
                    "title": title,
                    "command": "arro-jls.showReferences",
                    "arguments": [uri, start, location_values]
                }
            }));
        }
        lenses.sort_by_key(|lens| {
            (
                lens["range"]["start"]["line"].as_u64().unwrap_or(0),
                lens["range"]["start"]["character"].as_u64().unwrap_or(0),
                lens["command"]["title"].as_str().unwrap_or("").to_owned(),
            )
        });
        Value::Array(lenses)
    }

    fn document_links(&mut self, params: &Value) -> Value {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return Value::Array(Vec::new());
        };
        let _ = self.workspace_files();
        let Some(document) = self.open.get(uri) else {
            return Value::Array(Vec::new());
        };
        let Some(model) = &document.model else {
            return Value::Array(Vec::new());
        };
        let files = self.files.as_deref().unwrap_or(&[]);
        let mut links = Vec::new();
        for import in &model.import_decls {
            if import.is_wildcard {
                continue;
            }
            let (owner_fqn, member_name) = if import.is_static {
                match import.path.rsplit_once('.') {
                    Some((owner, member)) => (owner, Some(member)),
                    None => continue,
                }
            } else {
                (import.path.as_str(), None)
            };
            let Some(statement) = document.text.get(import.span_start..import.span_end) else {
                continue;
            };
            let Some(found) = statement.find(&import.path) else {
                continue;
            };
            let start = import.span_start + found;
            let end = start + import.path.len();
            let range = document.lines.range(&document.text, start, end);
            let workspace_match = files.iter().find_map(|file| {
                let symbol = file.symbols.iter().find(|symbol| {
                    symbol.kind.is_type()
                        && !symbol.name.starts_with('<')
                        && workspace_type_fqn(file, symbol) == owner_fqn
                        && member_name.is_none_or(|member| {
                            file.symbols.iter().any(|candidate| {
                                candidate.name == member
                                    && candidate.container.as_deref() == Some(symbol.name.as_str())
                            })
                        })
                })?;
                Some((file, symbol))
            });
            if let Some((file, _)) = workspace_match {
                links.push(json!({
                    "range": range,
                    "target": file.uri,
                    "tooltip": format!("Open {owner_fqn}")
                }));
            } else if let Some(info) = crate::foreign::lookup_type(owner_fqn) {
                links.push(json!({
                    "range": range,
                    "target": path_to_uri(&info.path),
                    "tooltip": format!("Open {owner_fqn}")
                }));
            } else if let Some(path) = crate::builtins::type_archive_path(owner_fqn) {
                let tooltip = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(|name| format!("External API in {name}"))
                    .unwrap_or_else(|| "External API".to_owned());
                links.push(json!({
                    "range": range,
                    "target": path_to_uri(&path),
                    "tooltip": tooltip
                }));
            }
        }
        Value::Array(links)
    }

    fn inlay_hints(&mut self, params: &Value) -> Value {
        if !self.settings.inlay_hints {
            return Value::Array(Vec::new());
        }
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return Value::Array(Vec::new());
        };
        let range = params
            .get("range")
            .and_then(|value| serde_json::from_value::<Range>(value.clone()).ok());
        let range_bytes = {
            let Some(document) = self.open.get(uri) else {
                return Value::Array(Vec::new());
            };
            range.map(|range| {
                (
                    document.lines.offset(&document.text, range.start),
                    document.lines.offset(&document.text, range.end),
                )
            })
        };
        let in_range =
            |offset: usize| range_bytes.is_none_or(|(start, end)| start <= offset && offset <= end);
        let _ = self.workspace_files();
        let files: &[WorkspaceFile] = self.files.as_deref().unwrap_or(&[]);
        let Some(document) = self.open.get(uri) else {
            return Value::Array(Vec::new());
        };
        let Some(model) = document.model.as_ref() else {
            return Value::Array(Vec::new());
        };
        let mut hints: Vec<(usize, Value)> = Vec::new();
        let parameter_mode = self.settings.inlay_parameter_names.clone();
        for call in &model.calls {
            if parameter_mode == "none" {
                break;
            }
            if call.args.is_empty()
                || !in_range(call.paren_start)
                || (range_bytes.is_some()
                    && !(call.paren_start <= range_bytes.unwrap().1
                        && call.paren_end >= range_bytes.unwrap().0))
            {
                continue;
            }
            let Some((names, varargs)) = call_parameter_names(model, call, files) else {
                continue;
            };
            for (index, (arg_start, arg_end)) in call.args.iter().enumerate() {
                if !in_range(*arg_start) {
                    continue;
                }
                let name = if index < names.len() {
                    Some(&names[index])
                } else if varargs {
                    names.last()
                } else {
                    None
                };
                let Some(name) = name else {
                    continue;
                };
                let argument = document.text.get(*arg_start..*arg_end).unwrap_or("").trim();
                if argument == name.as_str() {
                    continue;
                }
                if parameter_mode == "literals" && !is_literal_argument(argument) {
                    continue;
                }
                hints.push((
                    *arg_start,
                    json!({
                        "position": document.lines.position(&document.text, *arg_start),
                        "label": format!("{name}: "),
                        "kind": 2
                    }),
                ));
            }
        }
        for local in &model.locals {
            if !self.settings.inlay_types {
                break;
            }
            if local.type_display.is_empty() || local.type_display == "var" {
                continue;
            }
            if !in_range(local.name_start) {
                continue;
            }
            let Ok(token_index) = document
                .index
                .tokens
                .binary_search_by_key(&local.name_start, |token| token.start)
            else {
                continue;
            };
            let token = document.index.tokens[token_index];
            if token.kind != TokKind::Ident || token.end != local.name_end {
                continue;
            }
            if token_index == 0 {
                continue;
            }
            let previous = document.index.tokens[token_index - 1];
            if java::token_text(&document.text, &previous) != "var" {
                continue;
            }
            hints.push((
                local.name_end,
                json!({
                    "position": document.lines.position(&document.text, local.name_end),
                    "label": format!(": {}", local.type_display),
                    "kind": 1
                }),
            ));
        }
        hints.sort_by_key(|(offset, _)| *offset);
        Value::Array(hints.into_iter().map(|(_, hint)| hint).collect())
    }

    fn document_highlight(&mut self, params: &Value) -> Value {
        let Some((uri, offset)) = self.positioned(params) else {
            return Value::Array(Vec::new());
        };
        let Some((_, locations)) = self.find_occurrences(&uri, offset, true) else {
            return Value::Array(Vec::new());
        };
        Value::Array(
            locations
                .into_iter()
                .filter(|location| location.uri == uri)
                .map(|location| json!({"range": location.range, "kind": 1}))
                .collect(),
        )
    }

    fn formatting(&mut self, params: &Value) -> Value {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return Value::Array(Vec::new());
        };
        let Some(document) = self.open.get(uri) else {
            return Value::Array(Vec::new());
        };
        let formatted = format_document_with(&document.text, &self.format_options, params);
        if formatted == document.text {
            return Value::Array(Vec::new());
        }
        let end = document.lines.position(&document.text, document.text.len());
        Value::Array(vec![json!({
            "range": {
                "start": {"line": 0, "character": 0},
                "end": {"line": end.line, "character": end.character}
            },
            "newText": formatted
        })])
    }

    pub(crate) fn format_options_for(&self, params: &Value) -> formatter::FormatOptions {
        let mut options = self.format_options.clone();
        apply_format_settings(&mut options, params.get("options").unwrap_or(&Value::Null));
        apply_editorconfig_text(&mut options, params);
        options
    }

    pub(crate) fn format_document_text(&self, text: &str, params: &Value) -> String {
        let mut options = self.format_options_for(params);
        apply_format_settings(&mut options, params.get("options").unwrap_or(&Value::Null));
        formatter::format_with_options(text, &options)
    }

    fn folding_range(&mut self, params: &Value) -> Value {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return Value::Array(Vec::new());
        };
        let Some(document) = self.open.get(uri) else {
            return Value::Array(Vec::new());
        };
        let mut ranges: Vec<(u32, u32, &'static str)> = Vec::new();
        if let Some(model) = &document.model
            && model.import_decls.len() >= 2
        {
            let first = model
                .import_decls
                .iter()
                .map(|import| import.span_start)
                .min()
                .unwrap_or(0);
            let last = model
                .import_decls
                .iter()
                .map(|import| import.span_end)
                .max()
                .unwrap_or(0);
            let start_line = document.lines.position(&document.text, first).line;
            let end_line = document.lines.position(&document.text, last).line;
            if end_line > start_line {
                ranges.push((start_line, end_line, "imports"));
            }
        }
        let mut stack: Vec<usize> = Vec::new();
        for (index, token) in document.index.tokens.iter().enumerate() {
            match token.kind {
                TokKind::LBrace => stack.push(index),
                TokKind::RBrace => {
                    if let Some(open) = stack.pop() {
                        let start_line = document
                            .lines
                            .position(&document.text, document.index.tokens[open].start)
                            .line;
                        let end_line = document.lines.position(&document.text, token.end).line;
                        if end_line > start_line {
                            ranges.push((start_line, end_line, "region"));
                        }
                    }
                }
                _ => {}
            }
        }
        for range in comments::comment_folding_ranges(&document.text) {
            ranges.push(range);
        }
        let mut seen = HashSet::new();
        ranges.retain(|range| seen.insert(*range));
        ranges.sort_by_key(|(start, end, _)| (*start, *end));
        Value::Array(
            ranges
                .into_iter()
                .map(|(start_line, end_line, kind)| {
                    json!({"startLine": start_line, "endLine": end_line, "kind": kind})
                })
                .collect(),
        )
    }

    fn selection_range(&mut self, params: &Value) -> Value {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return Value::Array(Vec::new());
        };
        let Some(positions) = params.get("positions").and_then(Value::as_array) else {
            return Value::Array(Vec::new());
        };
        let Some(document) = self.open.get(uri) else {
            return Value::Array(Vec::new());
        };
        let mut results = Vec::new();
        for value in positions {
            let Ok(position) = serde_json::from_value::<Position>(value.clone()) else {
                results.push(Value::Null);
                continue;
            };
            let offset = document.lines.offset(&document.text, position);
            results.push(build_selection_range(document, offset));
        }
        Value::Array(results)
    }

    fn prepare_type_hierarchy(&mut self, params: &Value) -> Value {
        let Some((uri, offset)) = self.positioned(params) else {
            return Value::Null;
        };
        let Some((target, _)) = self.resolve_target(&uri, offset) else {
            return Value::Null;
        };
        if !target.kind.is_type() || target.is_builtin {
            return Value::Null;
        }
        let item = {
            let document = self.open.get(&target.uri);
            if let Some(symbol) = document.and_then(|document| {
                document
                    .index
                    .symbols
                    .iter()
                    .find(|symbol| symbol.kind.is_type() && symbol.name == target.name)
            }) {
                let document = document.unwrap();
                hierarchy_item(
                    &target.uri,
                    &target.name,
                    target.kind,
                    document
                        .lines
                        .range(&document.text, symbol.start, symbol.end),
                    document
                        .lines
                        .range(&document.text, symbol.name_start, symbol.name_end),
                )
            } else {
                hierarchy_item(
                    &target.uri,
                    &target.name,
                    target.kind,
                    target.name_range,
                    target.name_range,
                )
            }
        };
        Value::Array(vec![item])
    }

    fn type_hierarchy_supertypes(&mut self, params: &Value) -> Value {
        let Some(item) = params.get("item") else {
            return Value::Array(Vec::new());
        };
        let Some(uri) = item.get("uri").and_then(Value::as_str) else {
            return Value::Array(Vec::new());
        };
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            return Value::Array(Vec::new());
        };
        let supertypes = {
            if let Some(document) = self.open.get(uri) {
                document
                    .index
                    .symbols
                    .iter()
                    .find(|symbol| symbol.kind.is_type() && symbol.name == name)
                    .map(|symbol| symbol.supertypes.clone())
                    .unwrap_or_default()
            } else {
                self.workspace_files()
                    .iter()
                    .find(|file| file.uri == uri)
                    .and_then(|file| {
                        file.symbols
                            .iter()
                            .find(|symbol| symbol.kind.is_type() && symbol.name == name)
                    })
                    .map(|symbol| symbol.supertypes.clone())
                    .unwrap_or_default()
            }
        };
        let mut items = Vec::new();
        for supertype in supertypes {
            if let Some(item) = self.find_type_hierarchy_item(&supertype) {
                items.push(item);
            }
        }
        Value::Array(items)
    }

    fn type_hierarchy_subtypes(&mut self, params: &Value) -> Value {
        let Some(item) = params.get("item") else {
            return Value::Array(Vec::new());
        };
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            return Value::Array(Vec::new());
        };
        let name = name.to_owned();
        let files = self.workspace_files();
        let mut items = Vec::new();
        for file in files {
            for symbol in &file.symbols {
                if symbol.kind.is_type() && symbol.supertypes.iter().any(|parent| parent == &name) {
                    items.push(hierarchy_item(
                        &file.uri,
                        &symbol.name,
                        symbol.kind,
                        symbol.selection_range,
                        symbol.selection_range,
                    ));
                }
            }
        }
        Value::Array(items)
    }

    fn implementation(&mut self, params: &Value) -> Value {
        let Some((uri, offset)) = self.positioned(params) else {
            return Value::Array(Vec::new());
        };
        let Some((target, _)) = self.resolve_target(&uri, offset) else {
            return Value::Array(Vec::new());
        };
        if !target.kind.is_type() || target.is_builtin {
            return Value::Array(Vec::new());
        }
        let target_name = target.name.clone();
        let files = self.workspace_files();
        let mut descendants: HashSet<String> = HashSet::new();
        descendants.insert(target_name.clone());
        let mut changed = true;
        while changed {
            changed = false;
            for file in files {
                for symbol in &file.symbols {
                    if symbol.kind.is_type() && !descendants.contains(&symbol.name) {
                        if symbol
                            .supertypes
                            .iter()
                            .any(|parent| descendants.contains(parent))
                        {
                            descendants.insert(symbol.name.clone());
                            changed = true;
                        }
                    }
                }
            }
        }
        let mut locations = Vec::new();
        for file in files {
            for symbol in &file.symbols {
                if symbol.kind.is_type()
                    && symbol.name != target_name
                    && descendants.contains(&symbol.name)
                {
                    locations.push(json!({
                        "uri": file.uri,
                        "range": symbol.selection_range
                    }));
                }
            }
        }
        Value::Array(locations)
    }

    fn type_definition(&mut self, params: &Value) -> Value {
        let Some((uri, offset)) = self.positioned(params) else {
            return Value::Null;
        };
        let type_name = {
            let Some(document) = self.open.get(&uri) else {
                return Value::Null;
            };
            let Some(token_index) = java::token_at(&document.index.tokens, &document.text, offset)
            else {
                return Value::Null;
            };
            let token = document.index.tokens[token_index];
            let name = java::token_text(&document.text, &token);
            let from_model = document.model.as_ref().and_then(|model| {
                model
                    .local_decl_at(token.start, token.end)
                    .or_else(|| model.resolve_local(name, offset))
                    .map(|local| local.type_name.clone())
                    .filter(|type_name| !type_name.is_empty())
            });
            if let Some(type_name) = from_model {
                type_name
            } else if let Some(type_name) =
                local_variable_type(&document.index.tokens, &document.text, name, offset)
            {
                type_name
            } else {
                return Value::Null;
            }
        };
        let mut locations = Vec::new();
        if let Some(document) = self.open.get(&uri)
            && let Some(symbol) = document
                .index
                .symbols
                .iter()
                .find(|symbol| symbol.kind.is_type() && symbol.name == type_name)
        {
            locations.push(json!({
                "uri": uri,
                "range": document.lines.range(&document.text, symbol.name_start, symbol.name_end)
            }));
        }
        if locations.is_empty() {
            let files = self.workspace_files();
            for file in files {
                if let Some(symbol) = file
                    .symbols
                    .iter()
                    .find(|symbol| symbol.kind.is_type() && symbol.name == type_name)
                {
                    locations.push(json!({
                        "uri": file.uri,
                        "range": symbol.selection_range
                    }));
                    break;
                }
            }
        }
        if locations.is_empty() {
            Value::Null
        } else {
            Value::Array(locations)
        }
    }

    fn compute_semantic_tokens(&mut self, params: &Value) -> (String, Vec<u32>) {
        let Some(uri) = params
            .pointer("/textDocument/uri")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return (String::new(), Vec::new());
        };
        let _ = self.workspace_files();
        let Some(document) = self.open.get(&uri) else {
            return (String::new(), Vec::new());
        };
        let workspace_files = self.files.as_deref().unwrap_or(&[]);
        let mut declaration_types: HashMap<usize, u32> = HashMap::new();
        let mut local_type_kinds: HashMap<&str, SymbolKind> = HashMap::new();
        let mut type_param_names: HashSet<&str> = HashSet::new();
        let mut enum_constants: HashSet<(&str, &str)> = HashSet::new();
        let mut call_methods: HashSet<usize> = HashSet::new();
        let mut constructor_calls: HashSet<usize> = HashSet::new();
        let mut namespace_ranges: Vec<(usize, usize)> = Vec::new();
        if let Some(model) = &document.model {
            for ty in &model.types {
                let token_type = semantic_type_token(ty.kind);
                declaration_types.insert(ty.name_start, token_type);
                local_type_kinds.insert(ty.name.as_str(), ty.kind);
                for param in &ty.type_params {
                    type_param_names.insert(param.as_str());
                }
                for member in &ty.members {
                    for param in &member.type_params {
                        type_param_names.insert(param.as_str());
                    }
                    let token_type = match member.kind {
                        SymbolKind::Field => {
                            if ty.kind == SymbolKind::Enum && member.detail == member.name {
                                enum_constants.insert((ty.name.as_str(), member.name.as_str()));
                                10
                            } else {
                                9
                            }
                        }
                        SymbolKind::Method | SymbolKind::Constructor => 13,
                        _ => continue,
                    };
                    declaration_types.insert(member.name_start, token_type);
                }
            }
            for local in &model.locals {
                declaration_types.insert(local.name_start, 8);
            }
            for call in &model.calls {
                if call.is_constructor {
                    constructor_calls.insert(call.name_start);
                } else {
                    call_methods.insert(call.name_start);
                }
            }
            for import in &model.import_decls {
                namespace_ranges.push((import.span_start, import.span_end));
            }
            if let Some(span) = model.package_span {
                namespace_ranges.push(span);
            }
        }
        let mut workspace_type_kinds: HashMap<&str, SymbolKind> = HashMap::new();
        for file in workspace_files {
            for symbol in &file.symbols {
                if symbol.kind.is_type() {
                    workspace_type_kinds
                        .entry(symbol.name.as_str())
                        .or_insert(symbol.kind);
                }
            }
        }
        let mut tokens: Vec<(usize, usize, u32)> = Vec::new();
        for (index, token) in document.index.tokens.iter().enumerate() {
            if token.kind != TokKind::Ident {
                continue;
            }
            let name = java::token_text(&document.text, token);
            let next_paren = document
                .index
                .tokens
                .get(index + 1)
                .is_some_and(|next| next.kind == TokKind::LParen);
            let after_dot = index > 0 && document.index.tokens[index - 1].kind == TokKind::Dot;
            let after_at = index > 0 && document.index.tokens[index - 1].kind == TokKind::At;
            let after_new = index > 0
                && java::token_text(&document.text, &document.index.tokens[index - 1]) == "new";
            let enum_constant_after_dot = after_dot
                && index >= 2
                && document.index.tokens[index - 2].kind == TokKind::Ident
                && enum_constants.contains(&(
                    java::token_text(&document.text, &document.index.tokens[index - 2]),
                    name,
                ));
            let in_namespace = namespace_ranges
                .iter()
                .any(|(start, end)| token.start >= *start && token.end <= *end);
            let token_type = if let Some(kind) = declaration_types.get(&token.start) {
                Some(*kind)
            } else if JAVA_KEYWORDS.contains(&name) || matches!(name, "true" | "false" | "null") {
                Some(15)
            } else if document
                .model
                .as_ref()
                .is_some_and(|model| model.resolve_local(name, token.start).is_some())
            {
                Some(8)
            } else if type_param_names.contains(name) {
                Some(6)
            } else if let Some(kind) = local_type_kinds.get(name) {
                Some(semantic_type_token(*kind))
            } else if let Some(kind) = workspace_type_kinds.get(name) {
                Some(semantic_type_token(*kind))
            } else if let Some(ty) = builtins().find_type(name) {
                Some(semantic_type_token(ty.kind))
            } else if call_methods.contains(&token.start) {
                Some(13)
            } else if enum_constant_after_dot {
                Some(10)
            } else if after_dot {
                Some(if next_paren { 13 } else { 9 })
            } else if after_new || constructor_calls.contains(&token.start) {
                Some(2)
            } else if after_at {
                Some(4)
            } else if document
                .model
                .as_ref()
                .is_some_and(|model| model.variable_type_display(name, token.start).is_some())
            {
                Some(9)
            } else if in_namespace {
                Some(0)
            } else {
                None
            };
            if let Some(token_type) = token_type {
                tokens.push((token.start, token.end, token_type));
            }
        }
        for comment in comments::scan_comments(&document.text) {
            let mut segment_start = comment.start;
            let bytes = document.text.as_bytes();
            let mut index = comment.start;
            while index < comment.end {
                if bytes[index] == b'\n' {
                    if index > segment_start {
                        tokens.push((segment_start, index, 17));
                    }
                    segment_start = index + 1;
                }
                index += 1;
            }
            if segment_start < comment.end {
                tokens.push((segment_start, comment.end, 17));
            }
        }
        tokens.sort_by_key(|(start, _, _)| *start);
        let mut data: Vec<u32> = Vec::new();
        let mut previous_line = 0u32;
        let mut previous_start = 0u32;
        for (start, end, token_type) in tokens {
            let start_pos = document.lines.position(&document.text, start);
            let end_pos = document.lines.position(&document.text, end);
            if end_pos.line != start_pos.line || end_pos.character <= start_pos.character {
                continue;
            }
            let delta_line = start_pos.line - previous_line;
            let delta_start = if delta_line == 0 {
                start_pos.character.saturating_sub(previous_start)
            } else {
                start_pos.character
            };
            data.push(delta_line);
            data.push(delta_start);
            data.push(end_pos.character - start_pos.character);
            data.push(token_type);
            data.push(0);
            previous_line = start_pos.line;
            previous_start = start_pos.character;
        }
        (uri, data)
    }

    fn store_semantic_tokens(&mut self, uri: &str, data: Vec<u32>) -> String {
        self.next_semantic_token_id += 1;
        let result_id = format!("tokens-{}", self.next_semantic_token_id);
        self.semantic_token_cache
            .insert(uri.to_owned(), (result_id.clone(), data));
        result_id
    }

    fn semantic_tokens(&mut self, params: &Value) -> Value {
        let (uri, data) = self.compute_semantic_tokens(params);
        if uri.is_empty() {
            return json!({"data": data});
        }
        let result_id = self.store_semantic_tokens(&uri, data.clone());
        json!({"resultId": result_id, "data": data})
    }

    fn semantic_tokens_delta(&mut self, params: &Value) -> Value {
        let previous_result_id = params
            .get("previousResultId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let (uri, data) = self.compute_semantic_tokens(params);
        if uri.is_empty() {
            return json!({"edits": []});
        }
        let previous = self
            .semantic_token_cache
            .get(&uri)
            .filter(|(result_id, _)| result_id == &previous_result_id)
            .map(|(_, data)| data.clone());
        let result_id = self.store_semantic_tokens(&uri, data.clone());
        match previous {
            Some(previous_data) if previous_data == data => {
                json!({"resultId": result_id, "edits": []})
            }
            Some(previous_data) => {
                json!({
                    "resultId": result_id,
                    "edits": [{
                        "start": 0,
                        "deleteCount": previous_data.len(),
                        "data": data
                    }]
                })
            }
            None => json!({"resultId": result_id, "data": data}),
        }
    }

    fn semantic_tokens_range(&mut self, params: &Value) -> Value {
        let Some(range) = params
            .get("range")
            .and_then(|value| serde_json::from_value::<Range>(value.clone()).ok())
        else {
            return self.semantic_tokens(params);
        };
        let (_, data) = self.compute_semantic_tokens(params);
        let mut line = 0u32;
        let mut character = 0u32;
        let mut entries: Vec<(u32, u32, u32, u32)> = Vec::new();
        for chunk in data.chunks(5) {
            if chunk.len() < 5 {
                break;
            }
            line += chunk[0];
            character = if chunk[0] == 0 {
                character + chunk[1]
            } else {
                chunk[1]
            };
            entries.push((line, character, chunk[2], chunk[3]));
        }
        let range_start = (range.start.line, range.start.character);
        let range_end = (range.end.line, range.end.character);
        let filtered: Vec<(u32, u32, u32, u32)> = entries
            .into_iter()
            .filter(|(line, character, length, _)| {
                let token_start = (*line, *character);
                let token_end = (*line, character.saturating_add(*length));
                token_start <= range_end && token_end >= range_start
            })
            .collect();
        let mut out: Vec<u32> = Vec::new();
        let mut previous_line = 0u32;
        let mut previous_start = 0u32;
        for (line, character, length, token_type) in filtered {
            let delta_line = line - previous_line;
            let delta_start = if delta_line == 0 {
                character.saturating_sub(previous_start)
            } else {
                character
            };
            out.extend([delta_line, delta_start, length, token_type, 0]);
            previous_line = line;
            previous_start = character;
        }
        json!({"data": out})
    }

    fn find_type_hierarchy_item(&mut self, name: &str) -> Option<Value> {
        let local = self.open.iter().find_map(|(uri, document)| {
            document
                .index
                .symbols
                .iter()
                .find(|symbol| symbol.kind.is_type() && symbol.name == name)
                .map(|symbol| {
                    (
                        uri.clone(),
                        symbol.name.clone(),
                        symbol.kind,
                        document
                            .lines
                            .range(&document.text, symbol.start, symbol.end),
                        document
                            .lines
                            .range(&document.text, symbol.name_start, symbol.name_end),
                    )
                })
        });
        if let Some((uri, name, kind, range, selection)) = local {
            return Some(hierarchy_item(&uri, &name, kind, range, selection));
        }
        let files = self.workspace_files();
        for file in files {
            if let Some(symbol) = file
                .symbols
                .iter()
                .find(|symbol| symbol.kind.is_type() && symbol.name == name)
            {
                return Some(hierarchy_item(
                    &file.uri,
                    &symbol.name,
                    symbol.kind,
                    symbol.selection_range,
                    symbol.selection_range,
                ));
            }
        }
        None
    }

    fn prepare_call_hierarchy(&mut self, params: &Value) -> Value {
        let Some((uri, offset)) = self.positioned(params) else {
            return Value::Null;
        };
        let Some((target, _)) = self.resolve_target(&uri, offset) else {
            return Value::Null;
        };
        if target.is_builtin || !matches!(target.kind, SymbolKind::Method | SymbolKind::Constructor)
        {
            return Value::Null;
        }
        if let Some(document) = self.open.get(&target.uri) {
            let owner = target.container.as_deref();
            if let Some((_, symbol)) =
                document
                    .index
                    .symbols
                    .iter()
                    .enumerate()
                    .find(|(_, symbol)| {
                        matches!(symbol.kind, SymbolKind::Method | SymbolKind::Constructor)
                            && symbol.name == target.name
                            && owner.is_none_or(|owner| {
                                symbol
                                    .parent
                                    .map(|parent| document.index.symbols[parent].name.as_str())
                                    == Some(owner)
                            })
                    })
            {
                let owner = symbol
                    .parent
                    .map(|parent| document.index.symbols[parent].name.clone());
                return Value::Array(vec![call_hierarchy_item(
                    &target.uri,
                    &symbol.name,
                    symbol.kind,
                    document
                        .lines
                        .range(&document.text, symbol.start, symbol.end),
                    document
                        .lines
                        .range(&document.text, symbol.name_start, symbol.name_end),
                    owner,
                    document.index.package.clone(),
                )]);
            }
        }
        Value::Array(vec![call_hierarchy_item(
            &target.uri,
            &target.name,
            target.kind,
            target.name_range,
            target.name_range,
            target.container.clone(),
            target.package.clone(),
        )])
    }

    fn call_hierarchy_incoming(&mut self, params: &Value) -> Value {
        let Some(item) = params.get("item") else {
            return Value::Array(Vec::new());
        };
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            return Value::Array(Vec::new());
        };
        let Some(target_uri) = item.get("uri").and_then(Value::as_str) else {
            return Value::Array(Vec::new());
        };
        let name = name.to_owned();
        let target_uri = target_uri.to_owned();
        let owner = item
            .pointer("/data/owner")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let package = item
            .pointer("/data/package")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let mut groups: HashMap<(String, usize), (Value, Vec<Value>)> = HashMap::new();

        let open_uris: Vec<String> = self.open.keys().cloned().collect();
        for open_uri in open_uris {
            let Some(document) = self.open.get(&open_uri) else {
                continue;
            };
            let relevant = open_uri == target_uri
                || package.is_empty()
                || document.index.package == package
                || owner.as_deref().is_some_and(|owner| {
                    document.index.imports.iter().any(|import| {
                        import == &format!("{package}.{owner}") || import == &format!("{package}.*")
                    })
                });
            if !relevant {
                continue;
            }
            for (token_index, token) in document.index.tokens.iter().enumerate() {
                if token.kind != TokKind::Ident || java::token_text(&document.text, token) != name {
                    continue;
                }
                if !document
                    .index
                    .tokens
                    .get(token_index + 1)
                    .is_some_and(|next| next.kind == TokKind::LParen)
                {
                    continue;
                }
                if document.index.symbols.iter().any(|symbol| {
                    matches!(symbol.kind, SymbolKind::Method | SymbolKind::Constructor)
                        && symbol.name_start == token.start
                        && symbol.name_end == token.end
                }) {
                    continue;
                }
                let caller = document
                    .index
                    .symbols
                    .iter()
                    .enumerate()
                    .filter(|(_, symbol)| {
                        matches!(symbol.kind, SymbolKind::Method | SymbolKind::Constructor)
                            && symbol.start <= token.start
                            && token.end <= symbol.end
                    })
                    .min_by_key(|(_, symbol)| symbol.end - symbol.start);
                let Some((_, caller)) = caller else {
                    continue;
                };
                let key = (open_uri.clone(), caller.name_start);
                let owner = caller
                    .parent
                    .map(|parent| document.index.symbols[parent].name.clone());
                let item = call_hierarchy_item(
                    &open_uri,
                    &caller.name,
                    caller.kind,
                    document
                        .lines
                        .range(&document.text, caller.start, caller.end),
                    document
                        .lines
                        .range(&document.text, caller.name_start, caller.name_end),
                    owner,
                    document.index.package.clone(),
                );
                let entry = groups.entry(key).or_insert_with(|| (item, Vec::new()));
                entry.1.push(json!(document.lines.range(
                    &document.text,
                    token.start,
                    token.end
                )));
            }
        }

        let open_paths: HashSet<PathBuf> = self
            .open
            .values()
            .filter_map(|document| document.path.clone())
            .collect();
        let open_uris: HashSet<String> = self.open.keys().cloned().collect();
        let files = self.workspace_files();
        for file in files {
            if open_paths.contains(&file.path) || open_uris.contains(&file.uri) {
                continue;
            }
            let relevant = package.is_empty()
                || file.package == package
                || owner.as_deref().is_some_and(|owner| {
                    file.semantics.as_ref().is_some_and(|model| {
                        model.import_decls.iter().any(|import| {
                            import.path == format!("{package}.{owner}")
                                || import.path == format!("{package}.*")
                        })
                    })
                });
            if !relevant {
                continue;
            }
            let Ok(text) = fs::read_to_string(&file.path) else {
                continue;
            };
            let lines = LineIndex::new(&text);
            let tokens = java::tokenize(&text);
            for (token_index, token) in tokens.iter().enumerate() {
                if token.kind != TokKind::Ident || java::token_text(&text, token) != name {
                    continue;
                }
                if !tokens
                    .get(token_index + 1)
                    .is_some_and(|next| next.kind == TokKind::LParen)
                {
                    continue;
                }
                if file.symbols.iter().any(|symbol| {
                    matches!(symbol.kind, SymbolKind::Method | SymbolKind::Constructor)
                        && symbol.name_start == token.start
                        && symbol.name_end == token.end
                }) {
                    continue;
                }
                let caller = file
                    .symbols
                    .iter()
                    .filter(|symbol| {
                        matches!(symbol.kind, SymbolKind::Method | SymbolKind::Constructor)
                            && symbol.start <= token.start
                            && token.end <= symbol.end
                    })
                    .min_by_key(|symbol| symbol.end - symbol.start);
                let Some(caller) = caller else {
                    continue;
                };
                let key = (file.uri.clone(), caller.name_start);
                let item = call_hierarchy_item(
                    &file.uri,
                    &caller.name,
                    caller.kind,
                    lines.range(&text, caller.start, caller.end),
                    lines.range(&text, caller.name_start, caller.name_end),
                    caller.container.clone(),
                    file.package.clone(),
                );
                let entry = groups.entry(key).or_insert_with(|| (item, Vec::new()));
                entry
                    .1
                    .push(json!(lines.range(&text, token.start, token.end)));
                if entry.1.len() > MAX_REFERENCES {
                    break;
                }
            }
        }
        Value::Array(
            groups
                .into_values()
                .map(|(from, from_ranges)| json!({"from": from, "fromRanges": from_ranges}))
                .collect(),
        )
    }

    fn call_hierarchy_outgoing(&mut self, params: &Value) -> Value {
        let Some(item) = params.get("item") else {
            return Value::Array(Vec::new());
        };
        let Some(uri) = item.get("uri").and_then(Value::as_str) else {
            return Value::Array(Vec::new());
        };
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            return Value::Array(Vec::new());
        };
        let owner = item
            .pointer("/data/owner")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut groups: HashMap<(String, usize), (Value, Vec<Value>)> = HashMap::new();
        let mut pending: Vec<(String, Vec<String>, Value)> = Vec::new();
        {
            let Some(document) = self.open.get(uri) else {
                return Value::Array(Vec::new());
            };
            let Some(model) = document.model.as_ref() else {
                return Value::Array(Vec::new());
            };
            let caller = document.index.symbols.iter().find(|symbol| {
                matches!(symbol.kind, SymbolKind::Method | SymbolKind::Constructor)
                    && symbol.name == name
                    && owner.as_deref().is_none_or(|owner| {
                        symbol
                            .parent
                            .map(|parent| document.index.symbols[parent].name.as_str())
                            == Some(owner)
                    })
            });
            let Some(caller_symbol) = caller else {
                return Value::Array(Vec::new());
            };
            let (caller_start, caller_end) = (caller_symbol.start, caller_symbol.end);
            for call in &model.calls {
                if call.paren_start < caller_start || call.paren_end > caller_end {
                    continue;
                }
                let types = call_target_types(model, call);
                let mut target = None;
                for type_name in &types {
                    if let Some(symbol) = document.index.symbols.iter().find(|symbol| {
                        matches!(symbol.kind, SymbolKind::Method | SymbolKind::Constructor)
                            && symbol.name == call.name
                            && symbol
                                .parent
                                .map(|parent| document.index.symbols[parent].name == *type_name)
                                .unwrap_or(false)
                    }) {
                        let owner = symbol
                            .parent
                            .map(|parent| document.index.symbols[parent].name.clone());
                        target = Some((
                            call_hierarchy_item(
                                uri,
                                &symbol.name,
                                symbol.kind,
                                document
                                    .lines
                                    .range(&document.text, symbol.start, symbol.end),
                                document.lines.range(
                                    &document.text,
                                    symbol.name_start,
                                    symbol.name_end,
                                ),
                                owner,
                                document.index.package.clone(),
                            ),
                            symbol.name_start,
                        ));
                        break;
                    }
                }
                let call_range = json!(document.lines.range(
                    &document.text,
                    call.name_start,
                    call.name_end
                ));
                if let Some((target_item, target_start)) = target {
                    let key = (uri.to_owned(), target_start);
                    let entry = groups
                        .entry(key)
                        .or_insert_with(|| (target_item, Vec::new()));
                    entry.1.push(call_range);
                } else {
                    pending.push((call.name.clone(), types, call_range));
                }
            }
        }
        if !pending.is_empty() {
            let files = self.workspace_files();
            let mut file_cache: HashMap<PathBuf, (String, LineIndex)> = HashMap::new();
            for (method_name, types, call_range) in pending {
                'search: for type_name in &types {
                    for file in files {
                        let Some(type_symbol) = file
                            .symbols
                            .iter()
                            .find(|symbol| symbol.kind.is_type() && &symbol.name == type_name)
                        else {
                            continue;
                        };
                        let Some(member) = file.symbols.iter().find(|symbol| {
                            matches!(symbol.kind, SymbolKind::Method | SymbolKind::Constructor)
                                && symbol.name == method_name
                                && symbol.container.as_deref() == Some(type_name.as_str())
                                && symbol.start >= type_symbol.start
                                && symbol.end <= type_symbol.end
                        }) else {
                            continue;
                        };
                        let (range, selection) = if let Some((text, lines)) =
                            file_cache.get(&file.path)
                        {
                            (
                                lines.range(text, member.start, member.end),
                                lines.range(text, member.name_start, member.name_end),
                            )
                        } else if let Ok(text) = fs::read_to_string(&file.path) {
                            let lines = LineIndex::new(&text);
                            let range = lines.range(&text, member.start, member.end);
                            let selection = lines.range(&text, member.name_start, member.name_end);
                            file_cache.insert(file.path.clone(), (text, lines));
                            (range, selection)
                        } else {
                            (member.selection_range, member.selection_range)
                        };
                        let item = call_hierarchy_item(
                            &file.uri,
                            &member.name,
                            member.kind,
                            range,
                            selection,
                            member.container.clone(),
                            file.package.clone(),
                        );
                        let key = (file.uri.clone(), member.name_start);
                        let entry = groups.entry(key).or_insert_with(|| (item, Vec::new()));
                        entry.1.push(call_range.clone());
                        break 'search;
                    }
                }
            }
        }
        Value::Array(
            groups
                .into_values()
                .map(|(to, from_ranges)| json!({"to": to, "fromRanges": from_ranges}))
                .collect(),
        )
    }

    fn member_completion(
        &mut self,
        uri: &str,
        offset: usize,
        receiver: &str,
        prefix: &str,
        receiver_qualifier: Option<&str>,
    ) -> Value {
        let engine = self.engine_member_completion(uri, offset, prefix);
        if let Some(items) = engine {
            return json!({"isIncomplete": false, "items": items});
        }
        let mut members: Vec<(String, SymbolKind, String)> = Vec::new();
        {
            let Some(document) = self.open.get(uri) else {
                return json!({"isIncomplete": false, "items": []});
            };
            let resolved_display = if receiver.is_empty() {
                document.text[..offset.saturating_sub(prefix.len()).min(document.text.len())]
                    .rfind('.')
                    .and_then(|dot_start| {
                        document.model.as_ref().and_then(|model| {
                            receiver_display_before_dot(document, model, dot_start)
                        })
                    })
            } else if receiver == "this" {
                innermost_type(&document.index, offset)
                    .map(|type_index| document.index.symbols[type_index].name.clone())
            } else if let Some(type_display) = document
                .model
                .as_ref()
                .and_then(|model| model.variable_type_display(receiver, offset))
            {
                Some(type_display)
            } else if let Some(type_index) = document
                .index
                .symbols
                .iter()
                .position(|symbol| symbol.kind.is_type() && symbol.name == receiver)
            {
                Some(document.index.symbols[type_index].name.clone())
            } else if let Some(type_name) =
                local_variable_type(&document.index.tokens, &document.text, receiver, offset)
            {
                Some(type_name)
            } else if let Some(type_name) =
                receiver_qualifier.and_then(|qualifier| builtins().field_type(qualifier, receiver))
            {
                Some(type_name)
            } else {
                Some(receiver.to_owned())
            };
            if let Some(type_display) = resolved_display {
                let (base, _) = split_type_display(&type_display);
                let type_name = base.to_owned();
                if !type_name.is_empty() {
                    let type_index = document
                        .index
                        .symbols
                        .iter()
                        .position(|symbol| symbol.kind.is_type() && symbol.name == type_name);
                    let current_key = document
                        .model
                        .as_ref()
                        .map(|model| {
                            model
                                .types
                                .iter()
                                .enumerate()
                                .filter(|(_, ty)| {
                                    !ty.name.starts_with('<')
                                        && ty.span_start <= offset
                                        && offset <= ty.span_end
                                })
                                .min_by_key(|(_, ty)| ty.span_end.saturating_sub(ty.span_start))
                                .map(|(index, _)| crate::semantic::canonical_type_key(model, index))
                                .unwrap_or_default()
                        })
                        .unwrap_or_default();
                    let current_package = document
                        .model
                        .as_ref()
                        .map(|model| model.package.clone())
                        .unwrap_or_default();
                    let (receiver_key, receiver_package) = if let Some(model) = &document.model
                        && let Some((_, resolved_model, _, canonical)) =
                            crate::semantic::resolve_type_in_scope(
                                &model.package,
                                &model.import_decls,
                                base,
                            ) {
                        (canonical, resolved_model.package.clone())
                    } else if let Some(model) = &document.model
                        && let Some((index, _)) = model
                            .types
                            .iter()
                            .enumerate()
                            .find(|(_, ty)| !ty.name.starts_with('<') && ty.name == type_name)
                    {
                        (
                            crate::semantic::canonical_type_key(model, index),
                            model.package.clone(),
                        )
                    } else if let Some(ty) = builtins().find_type(base) {
                        let package = ty.package.clone();
                        let key = if package.is_empty() {
                            ty.name.clone()
                        } else {
                            format!("{}.{}", package, ty.name)
                        };
                        (key, package)
                    } else {
                        (type_name.clone(), String::new())
                    };
                    let mut project_resolved = false;
                    if let Some(model) = &document.model
                        && let Some(project_members) =
                            crate::semantic::members_for_model(model, &type_display, false)
                    {
                        project_resolved = true;
                        for member in project_members {
                            if member.kind != SymbolKind::Constructor
                                && fallback_member_allowed(
                                    &member,
                                    &current_key,
                                    &current_package,
                                    &receiver_key,
                                    &receiver_package,
                                )
                            {
                                members.push((member.name, member.kind, member.detail));
                            }
                        }
                    }
                    if !project_resolved
                        && let Some(model) = &document.model
                        && model.find_type(&type_name).is_some()
                    {
                        for member in model.members_with_inherited_for(&type_display) {
                            if member.kind != SymbolKind::Constructor
                                && fallback_member_allowed(
                                    &member,
                                    &current_key,
                                    &current_package,
                                    &receiver_key,
                                    &receiver_package,
                                )
                            {
                                members.push((
                                    member.name.clone(),
                                    member.kind,
                                    member.detail.clone(),
                                ));
                            }
                        }
                    }
                    if members.is_empty()
                        && let Some(type_index) = type_index
                    {
                        for (name, kind, detail) in members_of_type(&document.index, type_index) {
                            if !members.iter().any(|(existing, existing_kind, _)| {
                                existing == &name && existing_kind == &kind
                            }) {
                                members.push((name, kind, detail));
                            }
                        }
                    }
                    if members.is_empty() {
                        for member in builtins().members_with_inherited_for(&type_display) {
                            if member.kind != SymbolKind::Constructor
                                && fallback_member_allowed(
                                    &member,
                                    &current_key,
                                    &current_package,
                                    &receiver_key,
                                    &receiver_package,
                                )
                            {
                                members.push((
                                    member.name.clone(),
                                    member.kind,
                                    member.detail.clone(),
                                ));
                            }
                        }
                    }
                    if members.is_empty()
                        && let Some(model) = &document.model
                    {
                        let foreign_fqn = crate::foreign::lookup_type(&type_name)
                            .map(|info| info.fqn)
                            .or_else(|| {
                                crate::foreign::resolve_type_in_scope(
                                    &model.package,
                                    &model.import_decls,
                                    base,
                                )
                            })
                            .or_else(|| {
                                if crate::foreign::has_type_fqn(base) {
                                    Some(base.to_owned())
                                } else {
                                    None
                                }
                            });
                        if let Some(fqn) = foreign_fqn
                            && !compiled_type_exists(&fqn)
                        {
                            for member in crate::foreign::members_for_fqn(&fqn) {
                                if member.kind != SymbolKind::Constructor {
                                    members.push((member.name, member.kind, member.detail));
                                }
                            }
                        }
                    }
                }
            }
        }
        let prefix_lower = prefix.to_lowercase();
        let mut seen = HashSet::new();
        let mut items = Vec::new();
        for (name, kind, detail) in &members {
            if !push_completion_item(
                &mut items,
                &mut seen,
                &prefix_lower,
                name,
                completion_kind(*kind),
                detail,
                "0",
            ) {
                break;
            }
        }
        json!({"isIncomplete": false, "items": items})
    }

    fn engine_member_completion(
        &mut self,
        uri: &str,
        offset: usize,
        prefix: &str,
    ) -> Option<Vec<Value>> {
        let (receiver_ty, receiver_is_type, package, current_key, receiver_is_special) = {
            let document = self.open.get(uri)?;
            let model = document.model.as_ref()?;
            let analysis = model.analysis.as_ref()?;
            let before = &document.text[..offset.min(document.text.len())];
            let mut end = before.len().saturating_sub(prefix.len());
            while end > 0 {
                let prev = before[..end].chars().next_back()?;
                if prev.is_whitespace() {
                    end -= prev.len_utf8();
                } else {
                    break;
                }
            }
            if end == 0 || !before[..end].ends_with('.') {
                return None;
            }
            let dot = end - 1;
            // Only expressions ending inside the trailing whitespace run right
            // before the dot can be the completion receiver.
            let mut whitespace_start = dot;
            for (index, ch) in before[..dot].char_indices().rev() {
                if ch.is_whitespace() {
                    whitespace_start = index;
                } else {
                    break;
                }
            }
            let mut best: Option<(usize, usize, TypeId, bool)> = None;
            for rec in &analysis.exprs {
                if rec.end > dot || rec.end < whitespace_start || rec.start >= rec.end {
                    continue;
                }
                let replace = best.is_none_or(|(best_end, _, _, _)| rec.end > best_end);
                if replace {
                    best = Some((rec.end, rec.start, rec.ty, rec.is_type));
                }
            }
            let (_, recv_start, ty_id, is_type) = best?;
            let receiver_is_special = {
                let prefix_text = document
                    .text
                    .get(recv_start..dot.saturating_sub(1).max(recv_start))
                    .unwrap_or("")
                    .trim();
                let word = prefix_text
                    .rsplit(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_' && ch != '$')
                    .next()
                    .unwrap_or("");
                word == "super" || word == "this"
            };
            let current_key = model
                .types
                .iter()
                .enumerate()
                .filter(|(_, ty)| {
                    !ty.name.starts_with('<') && ty.span_start <= offset && offset <= ty.span_end
                })
                .min_by_key(|(_, ty)| ty.span_end.saturating_sub(ty.span_start))
                .map(|(index, _)| crate::semantic::canonical_type_key(model, index))
                .unwrap_or_default();
            (
                ty_id,
                is_type,
                model.package.clone(),
                current_key,
                receiver_is_special,
            )
        };
        let cache_key = if prefix.is_empty() {
            Some((
                receiver_ty,
                receiver_is_type,
                crate::types::store_generation(),
                format!("{package}|{current_key}"),
            ))
        } else {
            None
        };
        if let Some(cache_key) = &cache_key
            && let Some(cached) = self.member_completion_cache.get(cache_key)
        {
            return cached.clone();
        }
        let mut universe =
            crate::typeenv::Universe::new(&self.open.get(uri)?.model.as_ref()?.package);
        let all_members = universe.all_members(receiver_ty);
        if all_members.is_empty() {
            if let Some(cache_key) = cache_key {
                if self.member_completion_cache.len() > 2048 {
                    self.member_completion_cache.clear();
                }
                self.member_completion_cache.insert(cache_key, None);
            }
            return None;
        }
        let receiver_base_key = crate::types::class_name(receiver_ty);
        let mut members = all_members;
        members.retain(|member| {
            if receiver_is_type && !member.member.is_static && !member.member.is_constructor() {
                return false;
            }
            member.member.visibility == crate::typeenv::Visibility::Public
                || member_accessible(
                    &mut universe,
                    &package,
                    &current_key,
                    member,
                    receiver_ty,
                    receiver_is_special,
                )
        });
        let order_key = |member: &crate::typeenv::ResolvedMember| {
            let owner_object = member.owner_key == "java.lang.Object";
            let inherited = receiver_base_key
                .as_deref()
                .is_none_or(|base| member.owner_key != base);
            let deprecated = member.member.is_deprecated;
            (owner_object, inherited, deprecated)
        };
        if !members
            .windows(2)
            .all(|pair| order_key(&pair[0]) <= order_key(&pair[1]))
        {
            members.sort_by_key(order_key);
        }
        let prefix_lower = prefix.to_lowercase();
        let mut seen = HashSet::new();
        let mut items = Vec::new();
        let mut rank = 0usize;
        for member in members {
            if member.member.is_constructor() {
                continue;
            }
            let sort = format!("{rank:04}");
            rank += 1;
            if !prefix_lower.is_empty()
                && !member.member.name.to_lowercase().starts_with(&prefix_lower)
            {
                continue;
            }
            if items.len() >= MAX_COMPLETION_ITEMS {
                break;
            }
            let detail = if member.member.is_field() || member.member.kind == SymbolKind::Enum {
                format!(
                    "{} {}",
                    crate::types::render_type(member.field_type()),
                    member.member.name
                )
            } else {
                member.signature()
            };
            if !push_completion_item(
                &mut items,
                &mut seen,
                &prefix_lower,
                &member.member.name,
                completion_kind(member.member.kind),
                &detail,
                &sort,
            ) {
                break;
            }
        }
        let result = Some(items);
        if let Some(cache_key) = cache_key {
            if self.member_completion_cache.len() > 256 {
                self.member_completion_cache.clear();
            }
            self.member_completion_cache
                .insert(cache_key, result.clone());
        }
        result
    }

    fn positioned(&self, params: &Value) -> Option<(String, usize)> {
        let uri = params.pointer("/textDocument/uri")?.as_str()?.to_owned();
        let position = params.get("position")?;
        let line = position.get("line")?.as_u64()? as u32;
        let character = position.get("character")?.as_u64()? as u32;
        let document = self.open.get(&uri)?;
        let offset = document
            .lines
            .offset(&document.text, Position { line, character });
        Some((uri, offset))
    }

    fn start_background_scan(&mut self) {
        self.scan_receiver = None;
        let Some(root) = self.root.clone() else {
            return;
        };
        let (sender, receiver) = mpsc::channel();
        let events = self.events.clone();
        let _ = std::thread::Builder::new()
            .name("arro-scan".to_owned())
            .stack_size(32 * 1024 * 1024)
            .spawn(move || {
                let mut files = Vec::new();
                let mut foreign = Vec::new();
                scan_root(&root, &mut files, &mut foreign);
                if sender.send(ScanOutput { files, foreign }).is_ok() {
                    let _ = events.send(Event::ScanReady);
                }
            });
        self.scan_receiver = Some(receiver);
    }

    fn workspace_files(&mut self) -> &[WorkspaceFile] {
        if self.files.is_none() {
            let scanned = if let Some(output) = self.scanned_files.take() {
                Some(output)
            } else if let Some(receiver) = self.scan_receiver.take() {
                match receiver.recv() {
                    Ok(output) => Some(output),
                    Err(_) => {
                        self.start_background_scan();
                        self.scan_receiver
                            .take()
                            .and_then(|receiver| receiver.recv().ok())
                    }
                }
            } else {
                None
            };
            let output = scanned.unwrap_or_else(|| {
                let mut files = Vec::new();
                let mut foreign = Vec::new();
                if let Some(root) = &self.root {
                    scan_root(root, &mut files, &mut foreign);
                }
                ScanOutput { files, foreign }
            });
            self.install_scanned_files(output);
        }
        self.files.as_deref().unwrap_or(&[])
    }

    fn install_scanned_files(&mut self, output: ScanOutput) {
        let ScanOutput {
            mut files,
            mut foreign,
        } = output;
        // Files changed on disk while the scan was running may have been read
        // before or during the write; replace them with the current disk state.
        let dirty: Vec<PathBuf> = self.dirty_disk_paths.drain().collect();
        for path in dirty {
            if crate::foreign::is_foreign_source(&path) {
                foreign.retain(|file| file.path != path);
                if crate::foreign::is_source_path(&path)
                    && let Some(file) = crate::foreign::scan_file(&path)
                {
                    foreign.push(file);
                }
                continue;
            }
            match scan_single_file(&path) {
                Some(file) => upsert_workspace_file(&mut files, file),
                None => files.retain(|file| file.path != path),
            }
        }
        // Register foreign source declarations and closed-file semantics before
        // re-parsing open documents so project-wide type inference sees them.
        crate::foreign::replace_all(foreign);
        let entries: Vec<(String, Arc<SemanticModel>)> = files
            .iter()
            .filter_map(|file| {
                file.semantics
                    .as_ref()
                    .map(|model| (file.uri.clone(), model.clone()))
            })
            .collect();
        crate::semantic::replace_all(entries);
        let open_uris: Vec<String> = self.open.keys().cloned().collect();
        for uri in open_uris {
            if let Some(document) = self.open.get_mut(&uri) {
                Arc::make_mut(document).reparse_model();
            }
            if let Some(document) = self.open.get(&uri)
                && document.path.is_some()
            {
                let entry = workspace_file_from_document(&uri, document);
                if let Some(model) = entry.semantics.clone() {
                    crate::semantic::register_file(&uri, model);
                }
                upsert_workspace_file(&mut files, entry);
            }
        }
        self.files = Some(files);
        self.diagnostics_stale = true;
        self.start_background_full_diagnostics();
    }

    fn start_background_full_diagnostics(&mut self) {
        self.background_revisions.clear();
        if !self.settings.background_diagnostics {
            self.background_generation = self.background_generation.wrapping_add(1);
            self.background.submit_full(
                self.background_generation,
                Vec::new(),
                self.settings.unresolved_diagnostics,
                self.settings.inspections.clone(),
            );
            return;
        }
        let unresolved = self.settings.unresolved_diagnostics;
        let open_paths: HashSet<PathBuf> = self
            .open
            .values()
            .filter_map(|document| document.path.clone())
            .collect();
        let jobs: Vec<(String, PathBuf, u64)> = self
            .files
            .as_ref()
            .map(|files| {
                files
                    .iter()
                    .filter(|file| !open_paths.contains(&file.path))
                    .map(|file| (file.uri.clone(), file.path.clone(), 0))
                    .collect()
            })
            .unwrap_or_default();
        self.background_generation = self.background_generation.wrapping_add(1);
        self.background.submit_full(
            self.background_generation,
            jobs,
            unresolved,
            self.settings.inspections.clone(),
        );
    }

    fn schedule_affected_files(&mut self, names: &HashSet<String>) {
        if !self.settings.background_diagnostics || names.is_empty() || self.files.is_none() {
            return;
        }
        let open_paths: HashSet<PathBuf> = self
            .open
            .values()
            .filter_map(|document| document.path.clone())
            .collect();
        let jobs: Vec<(String, PathBuf)> = self
            .files
            .as_ref()
            .into_iter()
            .flatten()
            .filter(|file| !open_paths.contains(&file.path))
            .filter(|file| {
                let stem = file.path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                if names.contains(stem) {
                    return true;
                }
                let Some(model) = file.semantics.as_ref() else {
                    return false;
                };
                model.types.iter().any(|ty| names.contains(&ty.name))
                    || model.import_decls.iter().any(|import| {
                        names.contains(&import.simple_name)
                            || names
                                .iter()
                                .any(|name| import.path.ends_with(&format!(".{name}")))
                    })
                    || model
                        .type_refs
                        .iter()
                        .any(|site| names.contains(&site.name))
            })
            .map(|file| (file.uri.clone(), file.path.clone()))
            .collect();
        if jobs.is_empty() {
            return;
        }
        self.submit_background_files(jobs);
    }

    /// Called from the main loop on every wake-up. Installs a finished scan and
    /// returns the notifications of the background diagnostics that are ready.
    pub fn poll_background(&mut self) -> Vec<Value> {
        let mut outgoing = Vec::new();
        if self.files.is_none()
            && self.scanned_files.is_none()
            && let Some(receiver) = self.scan_receiver.take()
        {
            match receiver.try_recv() {
                Ok(output) => {
                    // Register the scanned semantics, reparse open documents with
                    // project-wide types and publish their full diagnostics now:
                    // an editor that opened files right after `initialize` must
                    // not wait for its first request to see unresolved errors.
                    self.install_scanned_files(output);
                    self.flush_pending_diagnostics(&mut |message| outgoing.push(message));
                }
                Err(mpsc::TryRecvError::Empty) => self.scan_receiver = Some(receiver),
                Err(mpsc::TryRecvError::Disconnected) => self.start_background_scan(),
            }
        }
        for uri in self.background_pending_empty.drain(..) {
            self.background_published.remove(&uri);
            outgoing.push(notification(
                "textDocument/publishDiagnostics",
                json!({"uri": uri, "diagnostics": []}),
            ));
        }
        if self.files.is_none() && self.scanned_files.is_none() {
            return outgoing;
        }
        outgoing
    }

    /// Handles one background diagnostics result delivered by the worker.
    pub fn on_background_result(&mut self, result: crate::background::Result) -> Vec<Value> {
        if result.open {
            if self.open_job_generations.get(&result.uri) != Some(&result.generation) {
                return Vec::new();
            }
            if !self.open.contains_key(&result.uri) {
                return Vec::new();
            }
            if let Some((version, _, settled)) = self.open_published.get(&result.uri)
                && *settled
                && *version == result.version
            {
                return Vec::new();
            }
            if !self.publication.admit(&result.uri, result.version) {
                return Vec::new();
            }
            self.open_published.insert(
                result.uri.clone(),
                (result.version, result.diagnostics.clone(), false),
            );
            let mut params = json!({"uri": result.uri, "diagnostics": result.diagnostics});
            if let Some(version) = result.version {
                params["version"] = json!(version);
            }
            return vec![notification("textDocument/publishDiagnostics", params)];
        }
        if !self.settings.background_diagnostics
            || (self.files.is_none() && self.scanned_files.is_none())
        {
            return Vec::new();
        }
        if result.generation != self.background_generation {
            return Vec::new();
        }
        if let Some(&latest) = self.background_revisions.get(&result.uri)
            && result.revision < latest
        {
            return Vec::new();
        }
        if self.open.contains_key(&result.uri) {
            return Vec::new();
        }
        let mut outgoing = Vec::new();
        let has_problems = !result.diagnostics.is_empty();
        let previously = self.background_published.contains(&result.uri);
        if !has_problems && !previously {
            return outgoing;
        }
        if has_problems {
            if self.background_published.len() < 20_000 {
                self.background_published.insert(result.uri.clone());
            }
        } else {
            self.background_published.remove(&result.uri);
        }
        outgoing.push(notification(
            "textDocument/publishDiagnostics",
            json!({"uri": result.uri, "diagnostics": result.diagnostics}),
        ));
        outgoing
    }
}

fn external_source_definition(
    fqn: &str,
    member_name: &str,
    kind: SymbolKind,
) -> Option<(PathBuf, Range)> {
    let origin = crate::builtins::external_class_origin(fqn)?;
    let (source_archive, candidates) = origin.source_location()?;
    let archive = crate::archive::Archive::open_all(&source_archive)?;
    let (entry_name, bytes) = candidates.iter().find_map(|candidate| {
        archive
            .read_entry(candidate)
            .map(|bytes| (candidate, bytes))
    })?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    source_archive.as_os_str().hash(&mut hasher);
    let cache_dir = std::env::temp_dir()
        .join("arro-jls-sources")
        .join(format!("{:016x}", hasher.finish()));
    let safe_relative: PathBuf = entry_name
        .split('/')
        .filter(|part| !part.is_empty() && *part != "." && *part != "..")
        .collect();
    if safe_relative.as_os_str().is_empty() {
        return None;
    }
    let target = cache_dir.join(safe_relative);
    if target.is_file() && std::fs::read_to_string(&target).ok().as_deref() == Some(text.as_str()) {
        // Already extracted.
    } else {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).ok()?;
        }
        std::fs::write(&target, &text).ok()?;
    }
    let lines = LineIndex::new(&text);
    let (start, end) = find_source_declaration(&text, member_name, kind);
    let range = lines.range(&text, start, end);
    Some((target, range))
}

fn find_source_declaration(text: &str, name: &str, kind: SymbolKind) -> (usize, usize) {
    if name.is_empty() {
        return (0, 0);
    }
    let mut fallback = None;
    let mut search = 0usize;
    while let Some(found) = text[search..].find(name) {
        let start = search + found;
        let end = start + name.len();
        search = end;
        let before_ok = text[..start]
            .chars()
            .next_back()
            .is_none_or(|ch| !java::is_ident_continue(ch));
        let after_ok = text[end..]
            .chars()
            .next()
            .is_none_or(|ch| !java::is_ident_continue(ch));
        if !before_ok || !after_ok {
            continue;
        }
        if fallback.is_none() {
            fallback = Some((start, end));
        }
        let line_start = text[..start].rfind('\n').map_or(0, |index| index + 1);
        let prefix = &text[line_start..start];
        let after = text[end..].trim_start();
        let matches = match kind {
            SymbolKind::Class | SymbolKind::Interface | SymbolKind::Enum | SymbolKind::Record => {
                ["class ", "interface ", "enum ", "record ", "@interface "]
                    .iter()
                    .any(|keyword| prefix.contains(keyword))
            }
            SymbolKind::Method | SymbolKind::Constructor => after.starts_with('('),
            SymbolKind::Field => !after.starts_with('('),
            SymbolKind::Local => false,
        };
        if matches {
            return (start, end);
        }
    }
    fallback.unwrap_or((0, 0))
}

fn engine_meta_target(owner_key: &str, package: &str, owner_name: &str) -> (String, String) {
    if !package.is_empty()
        && let Some(rest) = owner_key.strip_prefix(&format!("{package}."))
        && rest.contains('.')
    {
        return (String::new(), owner_key.to_owned());
    }
    (package.to_owned(), owner_name.to_owned())
}

fn target_fqn(target: &Target) -> String {
    if let Some(container) = &target.container {
        if target.package.is_empty() {
            container.clone()
        } else {
            format!("{}.{}", target.package, container)
        }
    } else if target.package.is_empty() {
        target.name.clone()
    } else {
        format!("{}.{}", target.package, target.name)
    }
}

fn builtin_member_target(
    index: &BuiltinIndex,
    type_display: &str,
    member_name: &str,
    token_range: Range,
) -> Option<Target> {
    let (base, _) = split_type_display(type_display);
    let member = index
        .members_with_inherited_for(type_display)
        .into_iter()
        .find(|member| member.name == member_name)?;
    Some(Target {
        name: member_name.to_owned(),
        kind: member.kind,
        detail: member.detail,
        uri: String::new(),
        path: None,
        name_range: token_range,
        container: Some(base.to_owned()),
        package: index
            .package_of_type(base)
            .unwrap_or_else(|| "java.lang".to_owned()),
        owner_range: None,
        search_range: None,
        local_decl: None,
        is_builtin: true,
    })
}

fn builtin_type_target(ty: &BuiltinType, token_range: Range) -> Target {
    Target {
        name: ty.name.clone(),
        kind: ty.kind,
        detail: ty.detail.clone(),
        uri: String::new(),
        path: None,
        name_range: token_range,
        container: None,
        package: ty.package.clone(),
        owner_range: None,
        search_range: None,
        local_decl: None,
        is_builtin: true,
    }
}

fn resolve_builtin_imported(
    model: &SemanticModel,
    name: &str,
    qualified_type: Option<&str>,
    qualified_display: Option<&str>,
    token_range: Range,
) -> Option<Target> {
    let index = builtins();
    if let Some(type_name) = qualified_type {
        return builtin_member_target(
            index,
            qualified_display.unwrap_or(type_name),
            name,
            token_range,
        );
    }
    // Single static import: `import static java.lang.Math.max;`
    for import in &model.import_decls {
        if import.is_static
            && !import.is_wildcard
            && import.simple_name == name
            && let Some((owner, member)) = import.path.rsplit_once('.')
            && let Some(ty) = index.find_fqn(owner)
            && let Some(target) = builtin_member_target(index, &ty.name, member, token_range)
        {
            return Some(target);
        }
    }
    // Static wildcard import: `import static java.lang.Math.*;`
    for import in &model.import_decls {
        if import.is_static
            && import.is_wildcard
            && let Some(owner) = import.path.strip_suffix(".*")
            && let Some(ty) = index.find_fqn(owner)
            && let Some(target) = builtin_member_target(index, &ty.name, name, token_range)
        {
            return Some(target);
        }
    }
    // Single type import: `import java.util.List;`
    for import in &model.import_decls {
        if !import.is_static
            && !import.is_wildcard
            && import.simple_name == name
            && let Some(ty) = index.find_fqn(&import.path)
        {
            return Some(builtin_type_target(&ty, token_range));
        }
    }
    // Type wildcard import: `import java.time.*;`
    for import in &model.import_decls {
        if !import.is_static
            && import.is_wildcard
            && let Some(package) = import.path.strip_suffix(".*")
        {
            let fqn = format!("{package}.{name}");
            if let Some(ty) = index.find_fqn(&fqn) {
                return Some(builtin_type_target(&ty, token_range));
            }
        }
    }
    None
}

fn compiled_type_exists(fqn: &str) -> bool {
    let index = builtins();
    index.find_external_fqn(fqn).is_some() || index.find_fqn(fqn).is_some()
}

fn foreign_type_target(info: crate::foreign::ForeignTypeInfo) -> Target {
    Target {
        name: info.name,
        kind: info.kind,
        detail: info.detail,
        uri: path_to_uri(&info.path),
        path: Some(info.path),
        name_range: info.range,
        container: info.container,
        package: info.package,
        owner_range: None,
        search_range: None,
        local_decl: None,
        is_builtin: false,
    }
}

fn foreign_member_target(info: crate::foreign::ForeignMemberInfo) -> Target {
    Target {
        name: info.name,
        kind: info.kind,
        detail: info.detail,
        uri: path_to_uri(&info.path),
        path: Some(info.path),
        name_range: info.range,
        container: Some(info.owner_name),
        package: info.package,
        owner_range: None,
        search_range: None,
        local_decl: None,
        is_builtin: false,
    }
}

fn resolve_builtin_target(
    name: &str,
    qualified_type: Option<&str>,
    qualified_display: Option<&str>,
    token_range: Range,
) -> Option<(Target, Range)> {
    let index = builtins();
    if let Some(type_name) = qualified_type {
        return builtin_member_target(
            index,
            qualified_display.unwrap_or(type_name),
            name,
            token_range,
        )
        .map(|target| (target, token_range));
    }
    let ty = index.find_type(name)?;
    Some((builtin_type_target(&ty, token_range), token_range))
}

fn static_import_completion_items(model: &SemanticModel) -> Vec<(String, SymbolKind, String)> {
    let index = builtins();
    let mut members: Vec<(String, SymbolKind, String)> = Vec::new();
    for import in &model.import_decls {
        if !import.is_static {
            continue;
        }
        if import.is_wildcard {
            if let Some(owner) = import.path.strip_suffix(".*") {
                if let Some(ty) = index.find_fqn(owner) {
                    for member in index.members_with_inherited(&ty.name) {
                        if member.kind != SymbolKind::Constructor {
                            members.push((member.name, member.kind, member.detail));
                        }
                    }
                } else {
                    for member in crate::foreign::members_for_fqn(owner) {
                        if member.kind != SymbolKind::Constructor {
                            members.push((member.name, member.kind, member.detail));
                        }
                    }
                }
            }
        } else if let Some((owner, member)) = import.path.rsplit_once('.') {
            if let Some(ty) = index.find_fqn(owner) {
                if let Some(found) = index
                    .members_with_inherited(&ty.name)
                    .into_iter()
                    .find(|candidate| candidate.name == member)
                {
                    members.push((found.name, found.kind, found.detail));
                }
            } else if let Some(found) = crate::foreign::lookup_member(owner, member) {
                members.push((found.name, found.kind, found.detail));
            }
        }
    }
    members
}

fn call_hierarchy_item(
    uri: &str,
    name: &str,
    kind: SymbolKind,
    range: Range,
    selection_range: Range,
    owner: Option<String>,
    package: String,
) -> Value {
    json!({
        "name": name,
        "kind": kind.lsp(),
        "uri": uri,
        "range": range,
        "selectionRange": selection_range,
        "data": {"owner": owner, "package": package}
    })
}

fn call_target_types(model: &SemanticModel, call: &crate::model::CallSite) -> Vec<String> {
    let mut types = Vec::new();
    if let Some(target) = &call.target_type {
        types.push(target.clone());
    }
    if let Some(chain) = &call.receiver_chain {
        if chain.len() == 1 {
            let name = &chain[0];
            if !types.iter().any(|target| target == name) {
                types.push(
                    model
                        .variable_type(name, call.paren_start)
                        .unwrap_or_else(|| name.clone()),
                );
            }
        } else if chain.len() >= 2 {
            let mut current = model
                .variable_type(&chain[0], call.paren_start)
                .unwrap_or_else(|| chain[0].clone());
            let mut known = builtins().find_type(&current).is_some();
            if known {
                for field in &chain[1..] {
                    if let Some(next) = builtins().field_type(&current, field) {
                        current = next;
                    } else {
                        known = false;
                        break;
                    }
                }
            }
            if known && !types.iter().any(|target| target == &current) {
                types.push(current);
            }
        }
    }
    types
}

fn hierarchy_item(
    uri: &str,
    name: &str,
    kind: SymbolKind,
    range: Range,
    selection_range: Range,
) -> Value {
    json!({
        "name": name,
        "kind": kind.lsp(),
        "uri": uri,
        "range": range,
        "selectionRange": selection_range
    })
}

fn build_selection_range(document: &Document, offset: usize) -> Value {
    let text = &document.text;
    let offset = offset.min(text.len());
    let mut spans: Vec<(usize, usize)> = Vec::new();
    if let Some(token_index) = java::token_at(&document.index.tokens, text, offset) {
        let token = document.index.tokens[token_index];
        spans.push((token.start, token.end));
    }
    if let Some(model) = &document.model {
        for import in &model.import_decls {
            if import.span_start <= offset && offset <= import.span_end {
                spans.push((import.span_start, import.span_end));
            }
        }
        if let Some((start, end)) = model.package_span
            && start <= offset
            && offset <= end
        {
            spans.push((start, end));
        }
        for ty in &model.types {
            if ty.span_start <= offset && offset <= ty.span_end {
                spans.push((ty.span_start, ty.span_end));
            }
        }
    }
    // Delimiter pairs containing the cursor.
    let mut stack: Vec<(TokKind, usize)> = Vec::new();
    for token in &document.index.tokens {
        match token.kind {
            TokKind::LBrace | TokKind::LParen | TokKind::LBracket => {
                stack.push((token.kind, token.start));
            }
            TokKind::RBrace | TokKind::RParen | TokKind::RBracket => {
                let expected = match token.kind {
                    TokKind::RBrace => TokKind::LBrace,
                    TokKind::RParen => TokKind::LParen,
                    _ => TokKind::LBracket,
                };
                if let Some((open_kind, open_start)) = stack.pop() {
                    if open_kind == expected && open_start <= offset && offset <= token.end {
                        spans.push((open_start, token.end));
                    }
                }
            }
            _ => {}
        }
    }
    let line = document.lines.position(text, offset).line as usize;
    let line_start = document.lines.line_start(line);
    let line_end = document.lines.line_end(text, line);
    if line_start < line_end {
        spans.push((line_start, line_end));
    }
    spans.push((0, text.len()));
    spans.retain(|(start, end)| start <= end);
    spans.sort_by_key(|(start, end)| (end.saturating_sub(*start), *start));
    let mut deduped: Vec<(usize, usize)> = Vec::new();
    for span in spans {
        if !deduped.contains(&span) {
            deduped.push(span);
        }
    }
    let mut chain: Option<Value> = None;
    for (start, end) in deduped.into_iter().rev() {
        let range = document.lines.range(text, start, end);
        chain = Some(match chain {
            Some(parent) => json!({"range": range, "parent": parent}),
            None => json!({"range": range}),
        });
    }
    chain.unwrap_or(Value::Null)
}

fn default_return_value(return_display: &str) -> &'static str {
    match return_display {
        "boolean" => "false",
        "char" => "'\\0'",
        "byte" | "short" | "int" => "0",
        "long" => "0L",
        "float" => "0.0f",
        "double" => "0.0",
        _ => "null",
    }
}

/// Keeps modifier prefixes from the lightweight index detail when the
/// semantic model supplies a substituted signature, and keeps the raw detail
/// when substitution did not change the declaration.
fn merge_member_detail(raw: &str, substituted: &str) -> String {
    const MODIFIERS: &[&str] = &[
        "public",
        "protected",
        "private",
        "static",
        "final",
        "abstract",
        "synchronized",
        "native",
        "transient",
        "volatile",
        "strictfp",
        "default",
        "sealed",
        "non-sealed",
    ];
    let mut prefix = Vec::new();
    let mut rest = raw;
    loop {
        let trimmed = rest.trim_start();
        let Some((word, after)) = trimmed.split_once(char::is_whitespace) else {
            break;
        };
        if MODIFIERS.contains(&word) {
            prefix.push(word);
            rest = after;
        } else {
            break;
        }
    }
    let raw_body = rest.trim();
    if raw_body == substituted {
        return raw.to_owned();
    }
    if substituted.is_empty() {
        return raw.to_owned();
    }
    if prefix.is_empty() {
        substituted.to_owned()
    } else {
        format!("{} {substituted}", prefix.join(" "))
    }
}

fn workspace_type_fqn(file: &WorkspaceFile, symbol: &WorkspaceSymbol) -> String {
    if file.package.is_empty() {
        symbol.name.clone()
    } else {
        format!("{}.{}", file.package, symbol.name)
    }
}

fn erased_parameter_type(param: &str) -> String {
    let trimmed = param.trim();
    let mut depth = 0i32;
    let mut split_at = None;
    for (index, ch) in trimmed.char_indices() {
        match ch {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth = (depth - 1).max(0),
            ch if ch.is_whitespace() && depth == 0 => split_at = Some(index),
            _ => {}
        }
    }
    let type_text = match split_at {
        Some(index) => trimmed[..index].trim(),
        None => trimmed,
    };
    let varargs = type_text.ends_with("...");
    let raw = type_text.trim_end_matches("...").trim();
    let mut erased = String::new();
    let mut angle = 0i32;
    for ch in raw.chars() {
        match ch {
            '<' => angle += 1,
            '>' => angle = (angle - 1).max(0),
            _ if angle == 0 && !ch.is_whitespace() => erased.push(ch),
            _ => {}
        }
    }
    if varargs {
        erased.push_str("[]");
    }
    erased
}

fn erased_method_params(detail: &str) -> Vec<String> {
    signature_parameters(detail)
        .iter()
        .map(|param| erased_parameter_type(param))
        .collect()
}

fn type_descendants(files: &[WorkspaceFile], root: &str) -> HashSet<String> {
    let mut descendants: HashSet<String> = HashSet::new();
    descendants.insert(root.to_owned());
    let mut changed = true;
    while changed {
        changed = false;
        for file in files {
            for symbol in &file.symbols {
                if symbol.kind.is_type()
                    && !descendants.contains(&symbol.name)
                    && symbol
                        .supertypes
                        .iter()
                        .any(|parent| descendants.contains(parent))
                {
                    descendants.insert(symbol.name.clone());
                    changed = true;
                }
            }
        }
    }
    descendants.remove(root);
    descendants
}

fn workspace_declares_method(
    files: &[WorkspaceFile],
    owner: &str,
    method_name: &str,
    params: &[String],
) -> bool {
    files.iter().any(|file| {
        file.symbols.iter().any(|symbol| {
            symbol.kind == SymbolKind::Method
                && symbol.name == method_name
                && symbol.container.as_deref() == Some(owner)
                && erased_method_params(&symbol.detail) == params
        })
    })
}

fn semantic_type_token(kind: SymbolKind) -> u32 {
    match kind {
        SymbolKind::Interface => 4,
        SymbolKind::Enum => 3,
        _ => 2,
    }
}

fn edit_for_uri(uri: &str, edits: Vec<Value>) -> Value {
    let mut changes = serde_json::Map::new();
    changes.insert(uri.to_owned(), Value::Array(edits));
    json!({"changes": Value::Object(changes)})
}

fn line_removal_range(document: &Document, start: usize, end: usize) -> Option<Range> {
    let text = &document.text;
    if start > text.len() || end > text.len() {
        return None;
    }
    let line_start = text[..start].rfind('\n').map_or(0, |index| index + 1);
    let line_end = text[end..]
        .find('\n')
        .map_or(text.len(), |index| end + index + 1);
    Some(document.lines.range(text, line_start, line_end))
}

fn organize_imports_edit(
    document: &Document,
    settings: &ImportSettings,
) -> Option<(Range, String)> {
    let model = document.model.as_ref()?;
    if model.import_decls.is_empty()
        || (model.import_decls.len() < 2
            && settings.layout.is_empty()
            && settings.packages_on_demand.is_empty()
            && settings.threshold >= 99
            && settings.static_threshold >= 99)
    {
        return None;
    }
    let first_start = model
        .import_decls
        .iter()
        .map(|import| import.span_start)
        .min()?;
    let last_end = model
        .import_decls
        .iter()
        .map(|import| import.span_end)
        .max()?;
    if first_start > last_end || last_end > document.text.len() {
        return None;
    }
    let current_block = &document.text[first_start..last_end];
    if current_block.contains("//") || current_block.contains("/*") {
        return None;
    }
    let mut seen = HashSet::new();
    let mut regular: Vec<(String, String)> = Vec::new(); // (path, statement)
    let mut statics: Vec<(String, String)> = Vec::new();
    for import in &model.import_decls {
        if !seen.insert((import.path.clone(), import.is_static)) {
            continue;
        }
        if !import.is_wildcard && !is_import_used(document, import) {
            continue;
        }
        let statement = document.text[import.span_start..import.span_end]
            .trim()
            .to_owned();
        if import.is_static {
            statics.push((import.path.clone(), statement));
        } else {
            regular.push((import.path.clone(), statement));
        }
    }
    if regular.is_empty() && statics.is_empty() {
        return None;
    }

    // On-demand thresholds and always-on-demand packages.
    let mut regular_groups: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for (path, statement) in regular {
        let package = path
            .rsplit_once('.')
            .map(|(package, _)| package.to_owned())
            .unwrap_or_default();
        regular_groups
            .entry(package)
            .or_default()
            .push((path, statement));
    }
    let mut regular_entries: Vec<(String, String)> = Vec::new();
    for (package, entries) in regular_groups {
        let on_demand =
            settings.packages_on_demand.contains(&package) || entries.len() >= settings.threshold;
        if on_demand && !package.is_empty() {
            regular_entries.push((format!("{package}.{}", "*"), format!("import {package}.*;")));
        } else {
            regular_entries.extend(entries);
        }
    }
    let mut static_groups: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for (path, statement) in statics {
        let owner = path
            .rsplit_once('.')
            .map(|(owner, _)| owner.to_owned())
            .unwrap_or_default();
        static_groups
            .entry(owner)
            .or_default()
            .push((path, statement));
    }
    let mut static_entries: Vec<(String, String)> = Vec::new();
    for (owner, entries) in static_groups {
        let on_demand = entries.len() >= settings.static_threshold
            || settings.packages_on_demand.contains(&owner);
        if on_demand && !owner.is_empty() {
            static_entries.push((format!("{owner}.*"), format!("import static {owner}.*;")));
        } else {
            static_entries.extend(entries);
        }
    }

    let new_text = if settings.layout.is_empty() {
        let mut entries = static_entries;
        entries.extend(regular_entries);
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        entries
            .into_iter()
            .map(|(_, statement)| statement)
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        let mut groups: Vec<Vec<(String, String)>> = vec![Vec::new(); settings.layout.len() + 1];
        let mut place = |entry: (String, String), is_static: bool| {
            let path = &entry.0;
            let mut chosen = None;
            for (index, layout) in settings.layout.iter().enumerate() {
                if let ImportLayoutEntry::Package {
                    name,
                    static_import,
                } = layout
                {
                    if *static_import != is_static {
                        continue;
                    }
                    if name.is_empty() || path == name || path.starts_with(&format!("{name}.")) {
                        chosen = Some(index);
                        break;
                    }
                }
            }
            let slot = chosen.unwrap_or(settings.layout.len());
            groups[slot].push(entry);
        };
        for entry in static_entries {
            place(entry, true);
        }
        for entry in regular_entries {
            place(entry, false);
        }
        let mut out_lines: Vec<String> = Vec::new();
        let mut pending_empty = false;
        for (index, group) in groups.iter_mut().enumerate() {
            let is_empty_line = matches!(
                settings.layout.get(index),
                Some(ImportLayoutEntry::EmptyLine)
            );
            if is_empty_line {
                pending_empty = !out_lines.is_empty();
                continue;
            }
            if group.is_empty() {
                continue;
            }
            group.sort_by(|a, b| a.0.cmp(&b.0));
            if pending_empty && !out_lines.is_empty() {
                out_lines.push(String::new());
            }
            pending_empty = false;
            for (_, statement) in group.iter() {
                out_lines.push(statement.clone());
            }
        }
        if let Some(last) = groups.last() {
            let mut last = last.clone();
            last.sort_by(|a, b| a.0.cmp(&b.0));
            if !last.is_empty() {
                if pending_empty && !out_lines.is_empty() {
                    out_lines.push(String::new());
                }
                for (_, statement) in last {
                    out_lines.push(statement);
                }
            }
        }
        out_lines.join("\n")
    };
    if new_text.is_empty() && current_block.trim().is_empty() {
        return None;
    }
    if new_text == current_block {
        return None;
    }
    Some((
        document.lines.range(&document.text, first_start, last_end),
        new_text,
    ))
}

fn push_unique_text(items: &mut Vec<String>, text: &str) {
    if !text.is_empty() && !items.iter().any(|existing| existing == text) {
        items.push(text.to_owned());
    }
}

fn signature_param_name(parameter: &str) -> Option<String> {
    let trimmed = parameter.trim();
    let mut depth = 0i32;
    let mut split_at = None;
    for (index, ch) in trimmed.char_indices() {
        match ch {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth = (depth - 1).max(0),
            ch if ch.is_whitespace() && depth == 0 => split_at = Some(index),
            _ => {}
        }
    }
    let index = split_at?;
    let name = trimmed[index..].trim();
    let mut chars = name.chars();
    if !chars.next().is_some_and(java::is_ident_start) || !chars.all(java::is_ident_continue) {
        return None;
    }
    Some(name.to_owned())
}

fn call_parameter_names(
    model: &SemanticModel,
    call: &crate::model::CallSite,
    files: &[WorkspaceFile],
) -> Option<(Vec<String>, bool)> {
    let provided = call.args.len();
    if provided == 0 {
        return None;
    }
    let wanted_kind = if call.is_constructor {
        SymbolKind::Constructor
    } else {
        SymbolKind::Method
    };
    let mut targets: Vec<String> = Vec::new();
    if let Some(target) = call.target_display.as_ref().or(call.target_type.as_ref()) {
        targets.push(target.clone());
    }
    if let Some(chain) = &call.receiver_chain {
        if chain.len() == 1 {
            let name = &chain[0];
            if !targets
                .iter()
                .any(|target| split_type_display(target).0 == name)
            {
                targets.push(
                    model
                        .variable_type_display(name, call.paren_start)
                        .unwrap_or_else(|| name.clone()),
                );
            }
        } else if chain.len() >= 2 {
            let mut current = model
                .variable_type_display(&chain[0], call.paren_start)
                .unwrap_or_else(|| chain[0].clone());
            let mut known = {
                let (base, _) = split_type_display(&current);
                builtins().find_type(base).is_some()
            };
            if known {
                for field in &chain[1..] {
                    let (base, _) = split_type_display(&current);
                    if let Some(next) = builtins().field_type(base, field) {
                        current = next;
                    } else {
                        known = false;
                        break;
                    }
                }
            }
            if known
                && !targets
                    .iter()
                    .any(|target| split_type_display(target).0 == split_type_display(&current).0)
            {
                targets.push(current);
            }
        }
    }
    let mut details: Vec<String> = Vec::new();
    for target in &targets {
        for member in model.all_members_with_inherited_for(target) {
            if member.name == call.name && member.kind == wanted_kind {
                push_unique_text(&mut details, &member.detail);
            }
        }
        for member in builtins().all_members_with_inherited_for(target) {
            if member.name == call.name && member.kind == wanted_kind {
                push_unique_text(&mut details, &member.detail);
            }
        }
    }
    if details.is_empty() {
        for target in &targets {
            let (base, _) = split_type_display(target);
            for file in files {
                for symbol in &file.symbols {
                    if symbol.name == call.name
                        && symbol.kind == wanted_kind
                        && symbol.container.as_deref() == Some(base)
                    {
                        push_unique_text(&mut details, &symbol.detail);
                    }
                }
            }
        }
    }
    let mut matched: Vec<(Vec<String>, bool)> = Vec::new();
    for detail in &details {
        let params = signature_parameters(detail);
        let infos: Vec<(String, bool)> = params
            .iter()
            .map(|param| signature_param_base(param))
            .collect();
        let has_varargs = infos.last().is_some_and(|(_, varargs)| *varargs);
        let arity_ok = if has_varargs {
            provided >= params.len().saturating_sub(1)
        } else {
            provided == params.len()
        };
        if !arity_ok {
            continue;
        }
        let mut names = Vec::new();
        let mut complete = true;
        for param in &params {
            match signature_param_name(param) {
                Some(name) => names.push(name),
                None => {
                    complete = false;
                    break;
                }
            }
        }
        if complete {
            matched.push((names, has_varargs));
        }
    }
    let (first_names, _) = matched.first()?.clone();
    if !matched.iter().all(|(names, _)| names == &first_names) {
        return None;
    }
    let all_varargs = matched.iter().all(|(_, varargs)| *varargs);
    Some((first_names, all_varargs))
}

fn signature_param_base(parameter: &str) -> (String, bool) {
    let trimmed = parameter.trim();
    let mut depth = 0i32;
    let mut split_at = None;
    for (index, ch) in trimmed.char_indices() {
        match ch {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth = (depth - 1).max(0),
            ch if ch.is_whitespace() && depth == 0 => split_at = Some(index),
            _ => {}
        }
    }
    let type_text = match split_at {
        Some(index) => trimmed[..index].trim(),
        None => trimmed,
    };
    let varargs = type_text.ends_with("...");
    let raw_type = type_text.trim_end_matches("...").trim();
    let (base, _) = split_type_display(raw_type);
    (base.to_owned(), varargs)
}

fn primitive_conversion(argument: &str, parameter: &str) -> bool {
    const CONVERSIONS: &[(&str, &str)] = &[
        ("byte", "short"),
        ("byte", "int"),
        ("byte", "long"),
        ("byte", "float"),
        ("byte", "double"),
        ("short", "int"),
        ("short", "long"),
        ("short", "float"),
        ("short", "double"),
        ("char", "int"),
        ("char", "long"),
        ("char", "float"),
        ("char", "double"),
        ("int", "long"),
        ("int", "float"),
        ("int", "double"),
        ("long", "float"),
        ("long", "double"),
        ("float", "double"),
        ("int", "Integer"),
        ("long", "Long"),
        ("double", "Double"),
        ("float", "Float"),
        ("boolean", "Boolean"),
        ("char", "Character"),
        ("byte", "Byte"),
        ("short", "Short"),
        ("Integer", "int"),
        ("Long", "long"),
        ("Double", "double"),
        ("Float", "float"),
        ("Boolean", "boolean"),
        ("Character", "char"),
        ("Byte", "byte"),
        ("Short", "short"),
    ];
    CONVERSIONS
        .iter()
        .any(|(from, to)| *from == argument && *to == parameter)
}

fn score_argument(
    argument: Option<&str>,
    parameter_base: &str,
    varargs: bool,
    hierarchy: &TypeHierarchy,
) -> i32 {
    let Some(argument) = argument else {
        return 0;
    };
    let (arg_base, _) = split_type_display(argument);
    if arg_base.is_empty() {
        return 0;
    }
    if arg_base == parameter_base {
        return if varargs { 3 } else { 4 };
    }
    if parameter_base == "Object" {
        return 1;
    }
    if primitive_conversion(arg_base, parameter_base) {
        return 2;
    }
    if hierarchy.is_subtype(arg_base, parameter_base) {
        return 2;
    }
    -3
}

fn signature_parameters(detail: &str) -> Vec<String> {
    let Some(start) = detail.find('(') else {
        return Vec::new();
    };
    let Some(end) = detail.rfind(')') else {
        return Vec::new();
    };
    if end <= start + 1 {
        return Vec::new();
    }
    let inner = &detail[start + 1..end];
    if inner.trim().is_empty() {
        return Vec::new();
    }
    let mut params = Vec::new();
    let mut depth = 0i32;
    let mut start_index = 0usize;
    for (index, ch) in inner.char_indices() {
        match ch {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth = (depth - 1).max(0),
            ',' if depth == 0 => {
                params.push(inner[start_index..index].trim().to_owned());
                start_index = index + 1;
            }
            _ => {}
        }
    }
    params.push(inner[start_index..].trim().to_owned());
    params.retain(|param| !param.is_empty());
    params
}

/// Completion items that generate missing `@Override`/implement method stubs
/// when the cursor is directly inside a class-like body.
fn override_completion_items(
    document: &Document,
    model: &SemanticModel,
    offset: usize,
    prefix: &str,
) -> Vec<Value> {
    let Some(ty) = model
        .types
        .iter()
        .filter(|ty| {
            matches!(
                ty.kind,
                SymbolKind::Class | SymbolKind::Enum | SymbolKind::Record
            ) && !ty.name.starts_with('<')
                && ty.span_start <= offset
                && offset <= ty.span_end
        })
        .min_by_key(|ty| ty.span_end.saturating_sub(ty.span_start))
    else {
        return Vec::new();
    };
    let tokens = &document.index.tokens;
    let Some(body_open) = tokens
        .iter()
        .find(|token| token.start >= ty.name_start && token.kind == TokKind::LBrace)
        .map(|token| token.start)
    else {
        return Vec::new();
    };
    if offset <= body_open {
        return Vec::new();
    }
    let mut depth = 1i32;
    for token in tokens {
        if token.start <= body_open {
            continue;
        }
        if token.start >= offset {
            break;
        }
        match token.kind {
            TokKind::LBrace => depth += 1,
            TokKind::RBrace => depth -= 1,
            _ => {}
        }
    }
    if depth != 1 {
        return Vec::new();
    }
    let line_start = document.text[..ty.name_start]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let type_indent: String = document.text[line_start..ty.name_start]
        .chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .collect();
    let member_indent = format!("{type_indent}    ");
    let stubs = overrides::missing_overrides(model, &ty.name, &member_indent);
    let prefix_lower = prefix.to_lowercase();
    let mut items = Vec::new();
    for stub in stubs {
        if !prefix_lower.is_empty() && !stub.name.to_lowercase().starts_with(&prefix_lower) {
            continue;
        }
        let insert_text = stub
            .text
            .strip_prefix(&member_indent)
            .unwrap_or(&stub.text)
            .to_owned();
        items.push(json!({
            "label": stub.name,
            "kind": 2,
            "detail": stub.signature,
            "insertText": insert_text,
            "filterText": stub.name,
            "sortText": format!("0{}", stub.name)
        }));
    }
    items
}

fn import_context(document: &Document, offset: usize) -> Option<(bool, String)> {
    let offset = offset.min(document.text.len());
    let line_start = document.text[..offset]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let line = &document.text[line_start..offset];
    let trimmed = line.trim_start();
    let rest = trimmed.strip_prefix("import ")?;
    let (is_static, typed) = if let Some(rest) = rest.strip_prefix("static ") {
        (true, rest)
    } else {
        (false, rest)
    };
    let typed = typed.trim_start();
    if !typed
        .chars()
        .all(|ch| java::is_ident_continue(ch) || ch == '.' || ch == '*')
    {
        return None;
    }
    Some((is_static, typed.to_owned()))
}

fn module_directive(text: &str, offset: usize) -> Option<(String, String)> {
    let line_start = text[..offset.min(text.len())]
        .rfind('\n')
        .map_or(0, |i| i + 1);
    let prefix = text[line_start..offset.min(text.len())].trim_start();
    if let Some(rest) = prefix.strip_prefix("import module") {
        let after = &prefix["import module".len()..];
        if after.is_empty() || after.starts_with(char::is_whitespace) {
            return Some(("module".to_owned(), rest.trim_start().trim().to_owned()));
        }
    }
    for keyword in ["requires", "exports", "opens"] {
        let Some(rest) = prefix.strip_prefix(keyword) else {
            continue;
        };
        if !rest.starts_with(char::is_whitespace) {
            continue;
        }
        let mut rest = rest.trim_start();
        if keyword == "requires" {
            loop {
                if let Some(after) = rest.strip_prefix("static")
                    && after.starts_with(char::is_whitespace)
                {
                    rest = after.trim_start();
                    continue;
                }
                if let Some(after) = rest.strip_prefix("transitive")
                    && after.starts_with(char::is_whitespace)
                {
                    rest = after.trim_start();
                    continue;
                }
                break;
            }
            let typed = rest.split_whitespace().last().unwrap_or("");
            return Some(("module".to_owned(), typed.to_owned()));
        }
        if let Some((_, modules)) = rest.split_once(" to ") {
            let typed = modules
                .split(',')
                .next_back()
                .unwrap_or("")
                .split_whitespace()
                .next_back()
                .unwrap_or("");
            return Some(("module".to_owned(), typed.to_owned()));
        }
        if rest.trim_end().ends_with(" to") {
            return Some(("module".to_owned(), String::new()));
        }
        let typed = rest.split_whitespace().next().unwrap_or("");
        return Some(("package".to_owned(), typed.to_owned()));
    }
    None
}

fn module_completion_for(text: &str, offset: usize, files: &[WorkspaceFile]) -> Option<Value> {
    let (kind, typed) = module_directive(text, offset)?;
    let typed = typed.trim_end_matches([';', ',']).trim();
    let mut items = Vec::new();
    if kind == "module" {
        for name in crate::builtins::module_names(typed) {
            items.push(json!({
                "label": name,
                "kind": 9,
                "detail": "module",
                "sortText": format!("0{name}")
            }));
        }
    } else {
        let mut packages: Vec<String> = files
            .iter()
            .filter(|file| !file.package.is_empty() && file.package.starts_with(typed))
            .map(|file| file.package.clone())
            .collect();
        packages.sort();
        packages.dedup();
        for package in packages {
            items.push(json!({
                "label": package,
                "kind": 9,
                "detail": "package",
                "sortText": format!("0{package}")
            }));
            if items.len() >= MAX_COMPLETION_ITEMS {
                break;
            }
        }
    }
    items.truncate(MAX_COMPLETION_ITEMS);
    Some(json!({"isIncomplete": false, "items": items}))
}

fn module_definition_for(
    document: &Document,
    offset: usize,
    files: &[WorkspaceFile],
) -> Option<Value> {
    let text = &document.text;
    let line_start = text[..offset.min(text.len())]
        .rfind('\n')
        .map_or(0, |i| i + 1);
    let line_end = text[offset.min(text.len())..]
        .find('\n')
        .map_or(text.len(), |i| offset + i);
    let offset = offset.clamp(line_start, line_end);
    let is_word = |ch: char| ch.is_alphanumeric() || matches!(ch, '_' | '$' | '.');
    let mut start = offset;
    while start > line_start && text[..start].chars().next_back().is_some_and(is_word) {
        start -= text[..start].chars().next_back().unwrap().len_utf8();
    }
    let mut end = offset;
    while end < line_end && text[end..].chars().next().is_some_and(is_word) {
        end += text[end..].chars().next().unwrap().len_utf8();
    }
    if start >= end {
        return None;
    }
    let word = &text[start..end];
    let prefix = text[line_start..start].trim();
    let module_name = prefix.starts_with("import module")
        || prefix.contains("requires")
        || prefix.contains(" to ");
    if module_name {
        if let Some(path) = crate::builtins::module_origin(word) {
            return Some(json!([{
                "uri": path_to_uri(&path),
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}}
            }]));
        }
        return None;
    }
    if prefix.starts_with("exports") || prefix.starts_with("opens") {
        if let Some(file) = files.iter().find(|file| file.package == word) {
            return Some(json!([{
                "uri": file.uri,
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}}
            }]));
        }
    }
    None
}

fn import_completion_for(is_static: bool, typed: &str, files: &[WorkspaceFile]) -> Value {
    let index = builtins();
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    if is_static {
        if let Some((owner_part, member_prefix)) = typed.rsplit_once('.') {
            let prefix_lower = member_prefix.to_lowercase();
            if let Some(ty) = index.find_fqn(owner_part) {
                for member in index.members_with_inherited(&ty.name) {
                    if member.kind == SymbolKind::Constructor {
                        continue;
                    }
                    let label = format!("{owner_part}.{}", member.name);
                    if !member.name.to_lowercase().starts_with(&prefix_lower)
                        || !seen.insert(label.clone())
                    {
                        continue;
                    }
                    items.push(json!({
                        "label": label,
                        "kind": completion_kind(member.kind),
                        "detail": member.detail,
                        "sortText": format!("0{}", member.name)
                    }));
                    if items.len() >= MAX_COMPLETION_ITEMS {
                        break;
                    }
                }
            }
            // Static members of workspace types, e.g. `import static app.Util.`.
            for file in files {
                if file.package.is_empty() {
                    continue;
                }
                for symbol in &file.symbols {
                    if !symbol.kind.is_type() {
                        continue;
                    }
                    let type_fqn = format!("{}.{}", file.package, symbol.name);
                    if type_fqn != owner_part {
                        continue;
                    }
                    for member in &file.symbols {
                        if member.kind == SymbolKind::Constructor
                            || member.kind == SymbolKind::Class
                            || member.kind == SymbolKind::Interface
                            || member.kind == SymbolKind::Enum
                            || member.kind == SymbolKind::Record
                            || member.container.as_deref() != Some(symbol.name.as_str())
                            || member.start < symbol.start
                            || member.end > symbol.end
                        {
                            continue;
                        }
                        let label = format!("{owner_part}.{}", member.name);
                        if !member.name.to_lowercase().starts_with(&prefix_lower)
                            || !seen.insert(label.clone())
                        {
                            continue;
                        }
                        items.push(json!({
                            "label": label,
                            "kind": completion_kind(member.kind),
                            "detail": member.detail,
                            "sortText": format!("0{}", member.name)
                        }));
                        if items.len() >= MAX_COMPLETION_ITEMS {
                            break;
                        }
                    }
                }
            }
            if index.find_fqn(owner_part).is_none() {
                for member in crate::foreign::members_for_fqn(owner_part) {
                    if member.kind == SymbolKind::Constructor {
                        continue;
                    }
                    let label = format!("{owner_part}.{}", member.name);
                    if !member.name.to_lowercase().starts_with(&prefix_lower)
                        || !seen.insert(label.clone())
                    {
                        continue;
                    }
                    items.push(json!({
                        "label": label,
                        "kind": completion_kind(member.kind),
                        "detail": member.detail,
                        "sortText": format!("0{}", member.name)
                    }));
                    if items.len() >= MAX_COMPLETION_ITEMS {
                        break;
                    }
                }
            }
        }
    } else {
        let prefix = typed.replace('*', "");
        for ty in index.types() {
            let fqn = format!("{}.{}", ty.package, ty.name);
            if !fqn.starts_with(&prefix) || !seen.insert(fqn.clone()) {
                continue;
            }
            items.push(json!({
                "label": fqn,
                "kind": completion_kind(ty.kind),
                "detail": "JDK",
                "sortText": format!("0{}", ty.name)
            }));
            if items.len() >= MAX_COMPLETION_ITEMS {
                break;
            }
        }
        // Types declared in workspace files.
        for file in files {
            if file.package.is_empty() {
                continue;
            }
            for symbol in &file.symbols {
                if !symbol.kind.is_type() {
                    continue;
                }
                let fqn = format!("{}.{}", file.package, symbol.name);
                if !fqn.starts_with(&prefix) || !seen.insert(fqn.clone()) {
                    continue;
                }
                items.push(json!({
                    "label": fqn,
                    "kind": completion_kind(symbol.kind),
                    "detail": "workspace",
                    "sortText": format!("1{}", symbol.name)
                }));
                if items.len() >= MAX_COMPLETION_ITEMS {
                    break;
                }
            }
        }
        // Source-only Kotlin/Groovy/Scala types from the workspace.
        if items.len() < MAX_COMPLETION_ITEMS {
            let foreign = crate::foreign::snapshot();
            for (ty, _file) in foreign.types() {
                if ty.package.is_empty() {
                    continue;
                }
                let fqn = ty.fqn.as_str();
                if !fqn.starts_with(&prefix) || !seen.insert(fqn.to_owned()) {
                    continue;
                }
                items.push(json!({
                    "label": fqn,
                    "kind": completion_kind(ty.kind),
                    "detail": "workspace",
                    "sortText": format!("1{}", ty.name)
                }));
                if items.len() >= MAX_COMPLETION_ITEMS {
                    break;
                }
            }
        }
        // External classpath/JDK classes (jars, jmods, jimage).
        if items.len() < MAX_COMPLETION_ITEMS {
            for (fqn, kind) in crate::builtins::external_import_candidates(
                &prefix,
                MAX_COMPLETION_ITEMS.saturating_sub(items.len()),
            ) {
                if !seen.insert(fqn.clone()) {
                    continue;
                }
                let simple = fqn.rsplit('.').next().unwrap_or(&fqn);
                items.push(json!({
                    "label": fqn,
                    "kind": completion_kind(kind),
                    "detail": "classpath",
                    "sortText": format!("2{simple}")
                }));
                if items.len() >= MAX_COMPLETION_ITEMS {
                    break;
                }
            }
        }
    }
    json!({"isIncomplete": false, "items": items})
}

fn contains_identifier(text: &str, word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let mut search_from = 0usize;
    while let Some(found) = text[search_from..].find(word) {
        let start = search_from + found;
        let end = start + word.len();
        let before_ok = text[..start]
            .chars()
            .next_back()
            .is_none_or(|ch| !java::is_ident_continue(ch));
        let after_ok = text[end..]
            .chars()
            .next()
            .is_none_or(|ch| !java::is_ident_continue(ch));
        if before_ok && after_ok {
            return true;
        }
        search_from = end;
    }
    false
}

fn is_import_used(document: &Document, import: &ImportInfo) -> bool {
    if import.is_wildcard || import.simple_name.is_empty() {
        return true;
    }
    let name = import.simple_name.as_str();
    let outside_import =
        |range: std::ops::Range<usize>| contains_identifier(&document.text[range], name);
    outside_import(0..import.span_start.min(document.text.len()))
        || outside_import(import.span_end.min(document.text.len())..document.text.len())
}

fn unused_imports(document: &Document) -> Vec<&ImportInfo> {
    let Some(model) = &document.model else {
        return Vec::new();
    };
    let mut imports: Vec<(usize, usize)> = model
        .import_decls
        .iter()
        .map(|import| (import.span_start, import.span_end))
        .collect();
    imports.sort_unstable();
    let mut used_outside: HashSet<&str> = HashSet::new();
    let mut import_index = 0usize;
    for token in &document.index.tokens {
        if token.kind != TokKind::Ident {
            continue;
        }
        while import_index < imports.len() && imports[import_index].1 <= token.start {
            import_index += 1;
        }
        if import_index < imports.len()
            && token.start >= imports[import_index].0
            && token.end <= imports[import_index].1
        {
            continue;
        }
        if let Some(text) = document.text.get(token.start..token.end) {
            used_outside.insert(text);
        }
    }
    let mut seen = HashSet::new();
    model
        .import_decls
        .iter()
        .filter(|import| {
            !import.is_wildcard
                && !import.is_module
                && !import.simple_name.is_empty()
                && seen.insert((import.path.clone(), import.is_static))
                && !used_outside.contains(import.simple_name.as_str())
        })
        .collect()
}

fn multi_edit_for_uri(uri: &str, document: &Document, edits: &[(usize, usize, String)]) -> Value {
    let mut sorted = edits.to_vec();
    sorted.sort_by_key(|edit| (edit.0, edit.1));
    let values: Vec<Value> = sorted
        .iter()
        .map(|(start, end, text)| {
            json!({
                "range": document
                    .lines
                    .range(&document.text, *start, *end),
                "newText": text
            })
        })
        .collect();
    edit_for_uri(uri, values)
}

fn unique_generated_name(text: &str, base: &str) -> String {
    if !contains_identifier(text, base) {
        return base.to_owned();
    }
    let mut index = 2;
    loop {
        let candidate = format!("{base}{index}");
        if !contains_identifier(text, &candidate) {
            return candidate;
        }
        index += 1;
    }
}

fn trimmed_selection(text: &str, start: usize, end: usize) -> Option<(usize, usize, &str)> {
    let len = text.len();
    let start = start.min(len);
    let end = end.min(len);
    if start >= end {
        return None;
    }
    let slice = &text[start..end];
    let trimmed = slice.trim();
    if trimmed.is_empty() {
        return None;
    }
    let leading = slice.find(trimmed)?;
    let selection_start = start + leading;
    Some((selection_start, selection_start + trimmed.len(), trimmed))
}

fn push_extract_actions(
    document: &Document,
    model: &SemanticModel,
    uri: &str,
    start: usize,
    end: usize,
    actions: &mut Vec<Value>,
) {
    let (start, end) = if start == end {
        match refactor::caret_selection(&document.text, model, start) {
            Some(span) => span,
            None => return,
        }
    } else {
        (start, end)
    };
    let Some((start, end, trimmed)) = trimmed_selection(&document.text, start, end) else {
        return;
    };
    if let Some(literal_ty) = literal_type(trimmed) {
        push_extract_constant(
            document, model, uri, start, end, trimmed, literal_ty, actions,
        );
    }
    let inside_body = model.signatures.iter().any(|signature| {
        signature
            .body_span
            .is_some_and(|(body_start, body_end)| start >= body_start && end <= body_end)
    });
    if inside_body
        && !trimmed.contains('\n')
        && !trimmed.contains(';')
        && !trimmed.contains('{')
        && !trimmed.contains('}')
        && !JAVA_KEYWORDS.contains(&trimmed)
    {
        push_extract_variable(document, uri, start, end, trimmed, actions);
    }
    if let Ok(result) =
        refactor::extract_method(&document.text, model, &document.index.tokens, start, end)
    {
        actions.push(json!({
            "title": format!("Extract method '{}'", result.name),
            "kind": "refactor.extract.function",
            "edit": multi_edit_for_uri(uri, document, &result.edits)
        }));
    }
}

fn push_extract_variable(
    document: &Document,
    uri: &str,
    start: usize,
    end: usize,
    trimmed: &str,
    actions: &mut Vec<Value>,
) {
    let text = &document.text;
    let line_start = text[..start].rfind('\n').map_or(0, |index| index + 1);
    let before = &text[line_start..start];
    let unbalanced_parens = before.chars().filter(|ch| *ch == '(').count()
        > before.chars().filter(|ch| *ch == ')').count();
    if unbalanced_parens && before.trim_start().starts_with("for (") {
        return;
    }
    let name = unique_generated_name(text, "extracted");
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    if let Some(delimiter) = before.rfind([';', '{', '}']) {
        let insertion = line_start + delimiter + 1;
        if insertion == start {
            edits.push((start, end, format!("var {name} = {trimmed}; {name}")));
        } else {
            edits.push((insertion, insertion, format!(" var {name} = {trimmed};")));
            edits.push((start, end, name.clone()));
        }
    } else {
        let indent_len = text[line_start..]
            .chars()
            .take_while(|ch| *ch == ' ' || *ch == '\t')
            .map(char::len_utf8)
            .sum::<usize>();
        let indent = &text[line_start..line_start + indent_len];
        if line_start == start {
            edits.push((
                start,
                end,
                format!("{indent}var {name} = {trimmed};\n{name}"),
            ));
        } else {
            edits.push((
                line_start,
                line_start,
                format!("{indent}var {name} = {trimmed};\n"),
            ));
            edits.push((start, end, name.clone()));
        }
    }
    actions.push(json!({
        "title": format!("Extract variable '{name}'"),
        "kind": "refactor.extract.variable",
        "edit": multi_edit_for_uri(uri, document, &edits)
    }));
}

fn push_extract_constant(
    document: &Document,
    model: &SemanticModel,
    uri: &str,
    start: usize,
    end: usize,
    trimmed: &str,
    literal_ty: &str,
    actions: &mut Vec<Value>,
) {
    let text = &document.text;
    let Some(owner) = model
        .types
        .iter()
        .filter(|ty| !ty.name.starts_with('<') && ty.span_start <= start && start <= ty.span_end)
        .min_by_key(|ty| ty.span_end.saturating_sub(ty.span_start))
    else {
        return;
    };
    let Some(close_brace) = text[..owner.span_end.min(text.len())].rfind('}') else {
        return;
    };
    let close_line_start = text[..close_brace].rfind('\n').map_or(0, |index| index + 1);
    let close_indent: String = text[close_line_start..close_brace]
        .chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .collect();
    let member_indent = format!("{close_indent}    ");
    let name = unique_generated_name(text, "CONSTANT");
    let modifiers = if matches!(owner.kind, SymbolKind::Interface) {
        ""
    } else {
        "private static final "
    };
    let declaration = format!("{modifiers}{literal_ty} {name} = {trimmed};");
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    if text[close_line_start..close_brace].trim().is_empty() {
        edits.push((
            close_line_start,
            close_line_start,
            format!("{member_indent}{declaration}\n"),
        ));
    } else {
        edits.push((close_brace, close_brace, format!(" {declaration} ")));
    }
    edits.push((start, end, name.clone()));
    actions.push(json!({
        "title": format!("Extract constant '{name}'"),
        "kind": "refactor.extract.constant",
        "edit": multi_edit_for_uri(uri, document, &edits)
    }));
}

fn declaration_statement_selected(
    text: &str,
    decl: &crate::model::VarDeclSite,
    start: usize,
    end: usize,
) -> bool {
    if start >= end {
        return false;
    }
    let line_start = text[..decl.type_start.min(text.len())]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    start >= line_start
        && start <= decl.name_end
        && end >= decl.name_start
        && (start <= decl.type_start || (start >= decl.name_start && start <= decl.name_end))
}

fn push_inline_variable_action(
    document: &Document,
    model: &SemanticModel,
    uri: &str,
    start: usize,
    end: usize,
    actions: &mut Vec<Value>,
) {
    let text = &document.text;
    let Some(decl) = model.var_decls.iter().find(|decl| {
        !decl.is_field
            && ((start == end && start >= decl.name_start && start <= decl.name_end)
                || declaration_statement_selected(text, decl, start, end))
    }) else {
        return;
    };
    let Some((init_start, init_end)) = decl.init_span else {
        return;
    };
    if init_end > text.len() || init_start >= init_end {
        return;
    }
    let init_text = text[init_start..init_end].trim();
    if init_text.is_empty()
        || init_text.contains('(')
        || init_text.contains(')')
        || init_text.contains('=')
        || init_text.contains("++")
        || init_text.contains("--")
        || init_text.contains("new ")
        || init_text.contains('?')
        || init_text.contains(',')
        || init_text.contains('{')
        || init_text.contains('}')
    {
        return;
    }
    let Some(local) = model.locals.iter().find(|local| {
        local.name == decl.name
            && local.name_start == decl.name_start
            && local.name_end == decl.name_end
    }) else {
        return;
    };
    let line_start = text[..decl.type_start]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let prefix = text[line_start..decl.type_start].trim();
    if !prefix.is_empty() && prefix != "final" {
        return;
    }
    let after_init = text[init_end..]
        .chars()
        .take_while(|ch| *ch != '\n' && *ch != ';')
        .collect::<String>();
    if !after_init.trim().is_empty() {
        return;
    }
    let Some(relative_semi) = text[init_end..].find(';') else {
        return;
    };
    let semi = init_end + relative_semi;
    if !text[init_end..semi].trim().is_empty() {
        return;
    }
    let after_semi = text[semi + 1..]
        .chars()
        .take_while(|ch| *ch != '\n')
        .collect::<String>();
    if !after_semi.trim().is_empty() {
        return;
    }
    let mut remove_end = semi + 1;
    if text[remove_end..].starts_with("\r\n") {
        remove_end += 2;
    } else if text[remove_end..].starts_with('\n') || text[remove_end..].starts_with('\r') {
        remove_end += 1;
    }
    let mut references: Vec<(usize, usize)> = Vec::new();
    for (index, token) in document.index.tokens.iter().enumerate() {
        if token.kind != TokKind::Ident
            || token.start < local.scope_start
            || token.end > local.scope_end
            || (token.start >= decl.name_start && token.end <= decl.name_end)
            || (token.start >= init_start && token.end <= init_end)
            || java::token_text(text, token) != decl.name
        {
            continue;
        }
        if index > 0 && document.index.tokens[index - 1].kind == TokKind::Dot {
            continue;
        }
        references.push((token.start, token.end));
    }
    if references.is_empty() {
        return;
    }
    let replacement = if needs_parentheses(init_text) {
        format!("({init_text})")
    } else {
        init_text.to_owned()
    };
    let mut edits: Vec<(usize, usize, String)> = vec![(line_start, remove_end, String::new())];
    for (ref_start, ref_end) in references {
        edits.push((ref_start, ref_end, replacement.clone()));
    }
    actions.push(json!({
        "title": format!("Inline variable '{}'", decl.name),
        "kind": "refactor.inline",
        "edit": multi_edit_for_uri(uri, document, &edits)
    }));
}

fn push_inline_constant_action(
    document: &Document,
    model: &SemanticModel,
    uri: &str,
    start: usize,
    end: usize,
    actions: &mut Vec<Value>,
) {
    let text = &document.text;
    let Some(decl) = model.var_decls.iter().find(|decl| {
        decl.is_field
            && ((start == end && start >= decl.name_start && start <= decl.name_end)
                || declaration_statement_selected(text, decl, start, end))
    }) else {
        return;
    };
    let Some((init_start, init_end)) = decl.init_span else {
        return;
    };
    if init_end > text.len() || init_start >= init_end {
        return;
    }
    let init_text = text[init_start..init_end].trim();
    if init_text.is_empty()
        || init_text.contains('=')
        || init_text.contains('(')
        || init_text.contains(')')
        || init_text.contains("++")
        || init_text.contains("--")
        || init_text.contains("new ")
        || init_text.contains('?')
        || init_text.contains(',')
        || init_text.contains('{')
        || init_text.contains('}')
    {
        return;
    }
    let line_start = text[..decl.type_start]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let prefix = text[line_start..decl.type_start].trim();
    let modifiers: HashSet<&str> = prefix.split_whitespace().collect();
    if !modifiers.contains("private")
        || !modifiers.contains("static")
        || !modifiers.contains("final")
    {
        return;
    }
    let after_init = text[init_end..]
        .chars()
        .take_while(|ch| *ch != '\n' && *ch != ';')
        .collect::<String>();
    if !after_init.trim().is_empty() {
        return;
    }
    let Some(relative_semi) = text[init_end..].find(';') else {
        return;
    };
    let semi = init_end + relative_semi;
    if !text[init_end..semi].trim().is_empty() {
        return;
    }
    let after_semi = text[semi + 1..]
        .chars()
        .take_while(|ch| *ch != '\n')
        .collect::<String>();
    if !after_semi.trim().is_empty() {
        return;
    }
    let Some(owner) = model
        .types
        .iter()
        .filter(|ty| {
            ty.name == decl.owner_type
                && ty.span_start <= decl.name_start
                && decl.name_end <= ty.span_end
        })
        .min_by_key(|ty| ty.span_end.saturating_sub(ty.span_start))
    else {
        return;
    };
    let mut references = Vec::new();
    for (index, token) in document.index.tokens.iter().enumerate() {
        if token.kind != TokKind::Ident
            || token.start < owner.span_start
            || token.end > owner.span_end
            || (token.start >= decl.name_start && token.end <= decl.name_end)
            || java::token_text(text, token) != decl.name
        {
            continue;
        }
        if index > 0 && document.index.tokens[index - 1].kind == TokKind::Dot {
            // Qualified access would not remain valid after replacing only the
            // identifier with a constant expression.
            return;
        }
        references.push((token.start, token.end));
    }
    if references.is_empty() {
        return;
    }
    let mut remove_end = semi + 1;
    if text[remove_end..].starts_with("\r\n") {
        remove_end += 2;
    } else if text[remove_end..].starts_with('\n') || text[remove_end..].starts_with('\r') {
        remove_end += 1;
    }
    let replacement = if needs_parentheses(init_text) {
        format!("({init_text})")
    } else {
        init_text.to_owned()
    };
    let mut edits: Vec<(usize, usize, String)> = vec![(line_start, remove_end, String::new())];
    for (ref_start, ref_end) in references {
        edits.push((ref_start, ref_end, replacement.clone()));
    }
    actions.push(json!({
        "title": format!("Inline constant '{}'", decl.name),
        "kind": "refactor.inline",
        "edit": multi_edit_for_uri(uri, document, &edits)
    }));
}

fn push_inline_method_action(
    document: &Document,
    model: &SemanticModel,
    uri: &str,
    offset: usize,
    selection_end: usize,
    actions: &mut Vec<Value>,
) {
    let text = &document.text;
    let Some(call) = model.calls.iter().find(|call| {
        if call.is_constructor {
            return false;
        }
        let call_end = call.paren_end.max(call.name_end);
        if selection_end > offset {
            offset <= call.name_start && call_end <= selection_end
        } else {
            offset >= call.name_start && offset <= call_end
        }
    }) else {
        return;
    };
    if call.name_start == 0
        || document
            .index
            .tokens
            .iter()
            .position(|token| token.start == call.name_start)
            .is_some_and(|index| index > 0 && document.index.tokens[index - 1].kind == TokKind::Dot)
    {
        return;
    }
    let Some(target) = call
        .target_display
        .as_deref()
        .or(call.target_type.as_deref())
    else {
        return;
    };
    let (owner, _) = split_type_display(target);
    if owner.is_empty() || call.args.len() != call.arg_types.len() {
        return;
    }
    let candidates: Vec<_> = model
        .signatures
        .iter()
        .filter(|signature| {
            !signature.is_constructor
                && signature.owner == owner
                && signature.name == call.name
                && signature.params.len() == call.args.len()
                && signature.body_span.is_some()
        })
        .collect();
    if candidates.len() != 1 {
        return;
    }
    let signature = candidates[0];
    if signature.params.iter().any(|param| param.name.is_empty()) {
        return;
    }
    let Some((body_start, body_end)) = signature.body_span else {
        return;
    };
    if body_end > text.len() || body_start >= body_end {
        return;
    }
    let body_slice = &text[body_start..body_end];
    let Some(open) = body_slice.find('{') else {
        return;
    };
    let Some(close) = body_slice.rfind('}') else {
        return;
    };
    if close <= open {
        return;
    }
    let inner_start = body_start + open + 1;
    let inner_end = body_start + close;
    let raw_inner = &text[inner_start..inner_end];
    let inside = raw_inner.trim();
    if inside.is_empty()
        || inside.matches(';').count() != 1
        || !inside.ends_with(';')
        || inside.contains('{')
        || inside.contains('}')
        || inside.contains("->")
        || inside.contains("::")
    {
        return;
    }
    let inside_abs = inner_start + raw_inner.find(inside).unwrap_or(0);
    let code = inside[..inside.len() - 1].trim();
    let code_rel = inside[..inside.len() - 1].find(code).unwrap_or(0);
    let code_abs = inside_abs + code_rel;
    let (is_return, expression, expression_abs) = if let Some(rest) = code.strip_prefix("return")
        && rest.chars().next().is_some_and(char::is_whitespace)
    {
        let expression = rest.trim();
        if expression.is_empty() {
            return;
        }
        let expression_rel = code.find(expression).unwrap_or(0);
        (true, expression, code_abs + expression_rel)
    } else {
        if !code.contains('(') || code.contains('=') {
            return;
        }
        (false, code, code_abs)
    };
    if expression.contains(';') || expression.contains('{') || expression.contains('}') {
        return;
    }
    let call_end = call.paren_end.max(call.name_end).min(text.len());
    let before_call = text[..call.name_start].trim_end();
    let previous_boundary = before_call
        .chars()
        .next_back()
        .is_none_or(|previous| matches!(previous, ';' | '{' | '}' | ')' | ':'));
    if !is_return {
        let after_call = text[call_end..].trim_start();
        if !after_call.starts_with(';') || !previous_boundary {
            return;
        }
    } else if text[call_end..].trim_start().starts_with(';') && previous_boundary {
        return;
    }
    let mut arguments: HashMap<String, String> = HashMap::new();
    for (index, param) in signature.params.iter().enumerate() {
        let (arg_start, arg_end) = call.args[index];
        if arg_end > text.len() || arg_start >= arg_end {
            return;
        }
        let arg_text = text[arg_start..arg_end].trim();
        if !is_simple_inline_argument(arg_text) {
            return;
        }
        arguments.insert(param.name.clone(), arg_text.to_owned());
    }
    let expression_end = expression_abs + expression.len();
    if expression_end > text.len() {
        return;
    }
    let mut output = String::new();
    let mut cursor = expression_abs;
    for (token_index, token) in document.index.tokens.iter().enumerate() {
        if token.start < expression_abs || token.end > expression_end {
            continue;
        }
        if token.kind != TokKind::Ident {
            continue;
        }
        let preceded_by_dot =
            token_index > 0 && document.index.tokens[token_index - 1].kind == TokKind::Dot;
        let word = java::token_text(text, token);
        if let Some(argument) = arguments.get(word) {
            if !preceded_by_dot {
                output.push_str(&text[cursor..token.start]);
                output.push_str(argument);
                cursor = token.end;
                continue;
            }
        } else if !preceded_by_dot && model.resolve_local(word, call.name_start).is_some() {
            // Inlining would capture a local variable of the call site.
            return;
        }
    }
    output.push_str(&text[cursor..expression_end]);
    let new_text = if is_return && needs_parentheses(&output) {
        format!("({output})")
    } else {
        output
    };
    let range = document
        .lines
        .range(text, call.name_start.min(text.len()), call_end);
    actions.push(json!({
        "title": format!("Inline method '{}'", call.name),
        "kind": "refactor.inline",
        "edit": edit_for_uri(uri, vec![json!({"range": range, "newText": new_text})])
    }));
}

fn is_simple_inline_argument(argument: &str) -> bool {
    let argument = argument.trim();
    if argument.is_empty() {
        return false;
    }
    if (argument.starts_with('"') && argument.ends_with('"'))
        || (argument.starts_with('\'') && argument.ends_with('\''))
    {
        return argument.len() >= 2;
    }
    argument
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '$' | '.' | '[' | ']'))
}

fn literal_type(text: &str) -> Option<&'static str> {
    let text = text.trim();
    if text == "true" || text == "false" {
        return Some("boolean");
    }
    if text.starts_with('"') && text.ends_with('"') && text.len() >= 2 && !text.contains('+') {
        return Some("String");
    }
    if text.starts_with('\'') && text.ends_with('\'') && text.len() >= 3 && !text.contains('+') {
        return Some("char");
    }
    if text.starts_with('"') || text.starts_with('\'') {
        return None;
    }
    let body = text.strip_prefix('-').unwrap_or(text);
    let first = body.chars().next()?;
    if !first.is_ascii_digit() && first != '.' {
        return None;
    }
    if !body
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | 'x' | 'X' | '+' | '-'))
        || body.matches(['+', '-']).count() > 0
        || body.matches('.').count() > 1
    {
        return None;
    }
    if body.starts_with("0x")
        || body.starts_with("0X")
        || body.starts_with("0b")
        || body.starts_with("0B")
    {
        return Some(if body.ends_with(['l', 'L']) {
            "long"
        } else {
            "int"
        });
    }
    if body.ends_with(['f', 'F']) {
        return Some("float");
    }
    if body.ends_with(['d', 'D']) || body.contains('.') || body.contains(['e', 'E']) {
        return Some("double");
    }
    if body.ends_with(['l', 'L']) {
        return Some("long");
    }
    Some("int")
}

fn needs_parentheses(expression: &str) -> bool {
    let expression = expression.trim();
    if expression.starts_with('(') && expression.ends_with(')') {
        return false;
    }
    expression.chars().any(|ch| {
        matches!(
            ch,
            '+' | '-' | '*' | '/' | '%' | '<' | '>' | '=' | '!' | '&' | '|' | '^' | '?' | ':'
        )
    })
}

fn identifier_modified(text: &str, name: &str) -> bool {
    let mut search_from = 0usize;
    while let Some(found) = text[search_from..].find(name) {
        let start = search_from + found;
        let end = start + name.len();
        search_from = end;
        let before_ok = text[..start]
            .chars()
            .next_back()
            .is_none_or(|ch| !java::is_ident_continue(ch));
        let after_ok = text[end..]
            .chars()
            .next()
            .is_none_or(|ch| !java::is_ident_continue(ch));
        if !before_ok || !after_ok {
            continue;
        }
        let rest = text[end..].trim_start();
        let previous = text[..start].trim_end();
        if rest.starts_with("++")
            || rest.starts_with("--")
            || previous.ends_with("++")
            || previous.ends_with("--")
            || ["+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "<<=", ">>="]
                .iter()
                .any(|operator| rest.starts_with(operator))
        {
            return true;
        }
        if let Some(rest) = rest.strip_prefix('=')
            && !rest.starts_with('=')
        {
            return true;
        }
    }
    false
}

fn parse_cannot_find_message<'a>(message: &'a str, prefix: &str) -> Option<(&'a str, &'a str)> {
    let rest = message.strip_prefix(prefix)?;
    let name_end = rest.find('\'')?;
    let name = &rest[..name_end];
    let rest = &rest[name_end + 1..];
    let owner_start = rest.find('\'')?;
    let rest = &rest[owner_start + 1..];
    let owner_end = rest.find('\'')?;
    Some((name, &rest[..owner_end]))
}

fn push_create_field_quickfix(
    document: &Document,
    model: &SemanticModel,
    uri: &str,
    field_name: &str,
    owner_name: &str,
    issue: &crate::java::Issue,
    actions: &mut Vec<Value>,
) {
    if !is_valid_java_identifier(field_name) {
        return;
    }
    let Some(owner) = model
        .types
        .iter()
        .filter(|ty| ty.name == owner_name && ty.kind == SymbolKind::Class)
        .min_by_key(|ty| {
            (
                usize::from(!(ty.span_start <= issue.start && issue.start <= ty.span_end)),
                ty.span_end.saturating_sub(ty.span_start),
            )
        })
    else {
        return;
    };
    let field_type = model
        .var_decls
        .iter()
        .filter(|decl| {
            !decl.is_field
                && decl
                    .init_span
                    .is_some_and(|(start, end)| start <= issue.start && issue.end <= end)
        })
        .map(|decl| decl.type_display.trim())
        .find(|display| !display.is_empty() && *display != "var")
        .unwrap_or("Object")
        .to_owned();
    let text = &document.text;
    let Some(close_brace) = text[..owner.span_end.min(text.len())].rfind('}') else {
        return;
    };
    let close_line_start = text[..close_brace].rfind('\n').map_or(0, |index| index + 1);
    let close_indent: String = text[close_line_start..close_brace]
        .chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .collect();
    let member_indent = format!("{close_indent}    ");
    let field_text = format!("{member_indent}private {field_type} {field_name};\n");
    let (range, new_text) = if text[close_line_start..close_brace].trim().is_empty() {
        (
            document
                .lines
                .range(text, close_line_start, close_line_start),
            field_text,
        )
    } else {
        (
            document.lines.range(text, close_brace, close_brace),
            format!("\n{field_text}"),
        )
    };
    actions.push(json!({
        "title": format!(
            "Create field '{}' of type '{}' in '{}'",
            field_name, field_type, owner.name
        ),
        "kind": "quickfix",
        "edit": edit_for_uri(uri, vec![json!({"range": range, "newText": new_text})])
    }));
}

fn push_create_method_quickfix(
    document: &Document,
    model: &SemanticModel,
    uri: &str,
    issue: &unresolved::UnresolvedIssue,
    actions: &mut Vec<Value>,
) {
    let call = model.calls.iter().find(|call| {
        !call.is_constructor && call.name == issue.name && call.name_start == issue.start
    });
    let Some(call) = call else {
        return;
    };
    let Some(target) = call
        .target_display
        .as_deref()
        .or(call.target_type.as_deref())
    else {
        return;
    };
    let (owner_name, _) = split_type_display(target);
    if owner_name.is_empty() {
        return;
    }
    let owner = model
        .types
        .iter()
        .filter(|ty| ty.name == owner_name && ty.kind == SymbolKind::Class)
        .min_by_key(|ty| {
            (
                usize::from(!(ty.span_start <= call.name_start && call.name_start <= ty.span_end)),
                ty.span_end.saturating_sub(ty.span_start),
            )
        });
    let Some(owner) = owner else {
        return;
    };
    if call.arg_types.len() != call.args.len() {
        return;
    }
    let mut parameter_types = Vec::new();
    for argument_type in &call.arg_types {
        let Some(argument_type) = argument_type.as_deref() else {
            return;
        };
        let argument_type = argument_type.trim();
        if argument_type.is_empty()
            || matches!(argument_type, "null" | "var" | "void")
            || argument_type.contains('\n')
        {
            return;
        }
        parameter_types.push(argument_type.to_owned());
    }
    let text = &document.text;
    let call_end = call.paren_end.max(call.name_end).min(text.len());
    let after_call = text[call_end..].trim_start();
    let before_call = text[..call.name_start].trim_end();
    let standalone = after_call.starts_with(';')
        && if let Some(chain) = &call.receiver_chain {
            let suffix = format!("{}.", chain.join("."));
            before_call.strip_suffix(&suffix).is_some_and(|prefix| {
                prefix
                    .trim_end()
                    .chars()
                    .next_back()
                    .is_none_or(|previous| matches!(previous, ';' | '{' | '}' | ')' | ':'))
            })
        } else {
            before_call
                .chars()
                .next_back()
                .is_none_or(|previous| matches!(previous, ';' | '{' | '}' | ')' | ':'))
        };
    let (return_type, return_default) = if standalone {
        ("void".to_owned(), String::new())
    } else if let Some(decl) = model.var_decls.iter().find(|decl| {
        !decl.is_field
            && decl
                .init_span
                .is_some_and(|(start, end)| start == call.name_start && end == call_end)
    }) {
        if decl.type_display.trim().is_empty() || decl.type_display.trim() == "var" {
            return;
        }
        (
            decl.type_display.clone(),
            default_return_value(&decl.type_display).to_owned(),
        )
    } else {
        return;
    };
    let static_kw = model
        .signatures
        .iter()
        .filter(|signature| {
            signature
                .body_span
                .is_some_and(|(start, end)| call.name_start >= start && call.name_start <= end)
        })
        .min_by_key(|signature| {
            signature
                .body_span
                .map(|(start, end)| end.saturating_sub(start))
                .unwrap_or(usize::MAX)
        })
        .is_some_and(|signature| signature.is_static)
        .then_some("static ")
        .unwrap_or("");
    let Some(close_brace) = text[..owner.span_end.min(text.len())].rfind('}') else {
        return;
    };
    let close_line_start = text[..close_brace].rfind('\n').map_or(0, |index| index + 1);
    let close_indent: String = text[close_line_start..close_brace]
        .chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .collect();
    let member_indent = format!("{close_indent}    ");
    let body_indent = format!("{member_indent}    ");
    let params: Vec<String> = parameter_types
        .iter()
        .enumerate()
        .map(|(index, ty)| format!("{ty} arg{index}"))
        .collect();
    let body = if return_type == "void" {
        String::new()
    } else {
        format!("{body_indent}return {return_default};\n")
    };
    let signature_text = format!("{}({})", call.name, params.join(", "));
    let method_text = format!(
        "{member_indent}private {static_kw}{return_type} {signature_text} {{\n{body}{member_indent}}}\n"
    );
    let range = if text[close_line_start..close_brace].trim().is_empty() {
        document
            .lines
            .range(text, close_line_start, close_line_start)
    } else {
        document.lines.range(text, close_brace, close_brace)
    };
    let new_text = if text[close_line_start..close_brace].trim().is_empty() {
        method_text
    } else {
        format!("\n{method_text}")
    };
    actions.push(json!({
        "title": format!("Create method '{}' in '{}'", signature_text, owner.name),
        "kind": "quickfix",
        "edit": edit_for_uri(uri, vec![json!({"range": range, "newText": new_text})])
    }));
}

fn assignment_follows(text: &str, mut pos: usize) -> bool {
    let bytes = text.as_bytes();
    let len = bytes.len();
    while pos < len && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    let rest = &text[pos.min(len)..];
    if rest.starts_with("==") || rest.starts_with("<=") || rest.starts_with(">=") {
        return false;
    }
    [
        "=", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "<<=", ">>=", "++", "--",
    ]
    .iter()
    .any(|operator| rest.starts_with(operator))
}

fn push_not_initialized_quickfix(
    document: &Document,
    model: &SemanticModel,
    uri: &str,
    issue: &unresolved::UnresolvedIssue,
    actions: &mut Vec<Value>,
) {
    let Some(local) = model.resolve_local(&issue.name, issue.start) else {
        return;
    };
    let Some(decl) = model.var_decls.iter().find(|decl| {
        !decl.is_field
            && decl.init_span.is_none()
            && decl.name == local.name
            && decl.name_start == local.name_start
            && decl.name_end == local.name_end
    }) else {
        return;
    };
    let scope_end = local.scope_end.min(document.text.len());
    if document.index.tokens.iter().any(|token| {
        token.kind == TokKind::Ident
            && token.start >= decl.name_end
            && token.start < scope_end
            && java::token_text(&document.text, token) == decl.name
            && assignment_follows(&document.text, token.end)
    }) {
        // Initializing a blank variable that is assigned elsewhere would break
        // final/effectively-final or already-initialized rules.
        return;
    }
    let default_value = default_return_value(&local.type_display);
    if default_value.is_empty() {
        return;
    }
    let text = &document.text;
    let Some(relative_semi) = text[decl.name_end.min(text.len())..].find(';') else {
        return;
    };
    let semi = decl.name_end + relative_semi;
    if !text[decl.name_end..semi].trim().is_empty() {
        return;
    }
    let range = document.lines.range(text, semi, semi);
    actions.push(json!({
        "title": format!("Initialize '{}' to '{}'", local.name, default_value),
        "kind": "quickfix",
        "edit": edit_for_uri(uri, vec![json!({
            "range": range,
            "newText": format!(" = {default_value}")
        })])
    }));
}

fn resolved_exception_name(
    document: &Document,
    model: &SemanticModel,
    issue_start: usize,
    issue_end: usize,
    simple: &str,
) -> String {
    if simple.contains('.') {
        return simple.to_owned();
    }
    let full = model
        .throw_sites
        .iter()
        .find(|site| issue_start <= site.end && issue_end >= site.start)
        .and_then(|site| site.exception_type.as_deref())
        .filter(|name| name.contains('.'))
        .map(str::to_owned)
        .or_else(|| {
            builtins().find_type(simple).and_then(|ty| {
                (!ty.package.is_empty()).then(|| format!("{}.{}", ty.package, ty.name))
            })
        });
    if model.types.iter().any(|ty| ty.name == simple) {
        return simple.to_owned();
    }
    if let Some(full) = &full {
        let package = full.rsplit_once('.').map_or("", |(package, _)| package);
        let imported = model.import_decls.iter().any(|import| {
            if import.is_static || import.is_wildcard {
                return false;
            }
            import.path == *full
        });
        let wildcard = model.import_decls.iter().any(|import| {
            if import.is_static || !import.is_wildcard {
                return false;
            }
            import.path.strip_suffix(".*").is_some_and(|prefix| {
                full.strip_prefix(&format!("{prefix}."))
                    .is_some_and(|rest| !rest.contains('.'))
            })
        });
        if imported || wildcard || package == "java.lang" || package == model.package {
            return simple.to_owned();
        }
    }
    if let Some(full) = full {
        return full;
    }
    // If the full name is unknown but a wildcard import or java.lang lookup
    // may provide the simple name, keep it as written.
    if document.text.contains(simple)
        && builtins()
            .find_type(simple)
            .is_some_and(|ty| ty.package == "java.lang")
    {
        return simple.to_owned();
    }
    simple.to_owned()
}

fn push_checked_exception_quickfix(
    document: &Document,
    model: &SemanticModel,
    uri: &str,
    issue: &unresolved::UnresolvedIssue,
    actions: &mut Vec<Value>,
) {
    let simple_exception = issue.name.as_str();
    if simple_exception.is_empty() {
        return;
    }
    let resolved =
        resolved_exception_name(document, model, issue.start, issue.end, simple_exception);
    let exception = resolved.as_str();
    let simple = simple_exception;
    let Some(signature) = model
        .signatures
        .iter()
        .filter(|signature| {
            signature
                .body_span
                .is_some_and(|(start, end)| issue.start >= start && issue.start <= end)
        })
        .min_by_key(|signature| {
            signature
                .body_span
                .map(|(start, end)| end.saturating_sub(start))
                .unwrap_or(usize::MAX)
        })
    else {
        return;
    };
    if signature
        .throws
        .iter()
        .any(|declared| declared.rsplit('.').next().unwrap_or(declared) == simple)
    {
        return;
    }
    let text = &document.text;
    let params_end = signature.params_span.1.min(text.len());
    let search_end = signature
        .body_span
        .map(|(start, _)| start.min(text.len()))
        .unwrap_or_else(|| {
            text[params_end..]
                .find(';')
                .map(|offset| params_end + offset)
                .unwrap_or(text.len())
        });
    if search_end < params_end {
        return;
    }
    let tail = &text[params_end..search_end];
    let (insert_offset, new_text) = if let Some(position) = tail.find("throws") {
        let after = &tail[position + "throws".len()..];
        let trimmed = after.trim_end();
        let insert = params_end + position + "throws".len() + trimmed.len();
        (insert, format!(", {exception}"))
    } else {
        (params_end, format!(" throws {exception}"))
    };
    let range = document.lines.range(text, insert_offset, insert_offset);
    actions.push(json!({
        "title": format!("Add 'throws {}' to '{}'", exception, signature.name),
        "kind": "quickfix",
        "edit": edit_for_uri(uri, vec![json!({
            "range": range,
            "newText": new_text
        })])
    }));
}

fn type_is_writable(id: TypeId) -> bool {
    match crate::types::get(id) {
        crate::types::Ty::Unknown
        | crate::types::Ty::Void
        | crate::types::Ty::Null
        | crate::types::Ty::Wildcard { .. }
        | crate::types::Ty::Intersection(_) => false,
        crate::types::Ty::Prim(_) => true,
        crate::types::Ty::Array(element) => type_is_writable(element),
        crate::types::Ty::Var(var) => {
            let data = crate::types::var_data(var);
            !data.is_inference && data.capture_origin.is_none() && !data.name.starts_with("capture")
        }
        crate::types::Ty::Class(class_ty) => {
            !class_ty.name.contains('$')
                && class_ty.args.iter().all(|&arg| type_arg_is_writable(arg))
                && class_ty.enclosing.is_none_or(type_is_writable)
        }
    }
}

fn type_arg_is_writable(id: TypeId) -> bool {
    match crate::types::get(id) {
        crate::types::Ty::Wildcard { bound, .. } => bound.is_none_or(type_arg_is_writable),
        _ => type_is_writable(id),
    }
}

fn writable_type_display(id: TypeId) -> Option<String> {
    if !type_is_writable(id) {
        return None;
    }
    let rendered = crate::types::render_type(id);
    if rendered.is_empty() || rendered == "unknown" || rendered == "?" {
        return None;
    }
    Some(rendered)
}

fn collect_type_imports(id: TypeId, out: &mut Vec<String>, depth: usize) {
    if depth > 16 {
        return;
    }
    match crate::types::get(id) {
        crate::types::Ty::Array(element) => collect_type_imports(element, out, depth + 1),
        crate::types::Ty::Class(class_ty) => {
            if class_ty.name.contains('.')
                && !out
                    .iter()
                    .any(|existing| existing == class_ty.name.as_ref())
            {
                out.push(class_ty.name.to_string());
            }
            if let Some(enclosing) = class_ty.enclosing {
                collect_type_imports(enclosing, out, depth + 1);
            }
            for arg in &class_ty.args {
                collect_type_imports(*arg, out, depth + 1);
            }
        }
        crate::types::Ty::Wildcard {
            bound: Some(bound), ..
        } => collect_type_imports(bound, out, depth + 1),
        _ => {}
    }
}

/// Imports needed to write `id` in source. `None` means an existing
/// single-type import conflicts with one of the needed names.
fn needed_imports_for_type(model: &SemanticModel, id: TypeId) -> Option<Vec<String>> {
    let mut candidates = Vec::new();
    collect_type_imports(id, &mut candidates, 0);
    let mut needed = Vec::new();
    for fqn in candidates {
        let Some((package, simple)) = fqn.rsplit_once('.') else {
            continue;
        };
        if package == "java.lang" && simple.chars().next().is_some_and(char::is_uppercase) {
            continue;
        }
        if package == model.package {
            continue;
        }
        if model.types.iter().any(|declared| declared.name == simple) {
            continue;
        }
        let mut already_imported = false;
        let mut conflict = false;
        for import in &model.import_decls {
            if import.is_static {
                continue;
            }
            if !import.is_wildcard {
                if import.path == fqn {
                    already_imported = true;
                } else if import.simple_name == simple {
                    conflict = true;
                }
                continue;
            }
            if let Some(prefix) = import.path.strip_suffix(".*")
                && let Some(rest) = fqn.strip_prefix(&format!("{prefix}."))
                && !rest.contains('.')
            {
                already_imported = true;
            }
        }
        if conflict {
            return None;
        }
        if !already_imported && !needed.iter().any(|existing| existing == &fqn) {
            needed.push(fqn);
        }
    }
    Some(needed)
}

fn build_import_edit(
    document: &Document,
    model: &SemanticModel,
    imports: &[String],
) -> Option<Value> {
    if imports.is_empty() {
        return None;
    }
    let lines: String = imports
        .iter()
        .map(|fqn| format!("\nimport {fqn};"))
        .collect();
    let (insert_offset, new_text) = if let Some(last) = model
        .import_decls
        .iter()
        .max_by_key(|import| import.span_end)
    {
        (last.span_end, lines)
    } else if let Some((_, end)) = model.package_span {
        (end, lines)
    } else {
        (
            0,
            format!(
                "import {};\n\n",
                imports
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(";\nimport ")
            ),
        )
    };
    let offset = insert_offset.min(document.text.len());
    Some(json!({
        "range": document.lines.range(&document.text, offset, offset),
        "newText": new_text
    }))
}

fn find_mismatch_decl<'a>(
    model: &'a SemanticModel,
    text: &str,
    start: usize,
    end: usize,
) -> Option<&'a crate::model::VarDeclSite> {
    let mut decl = model.var_decls.iter().find(|decl| {
        decl.init_span
            .is_some_and(|(init_start, init_end)| start == init_start && end == init_end)
    });
    if decl.is_some() {
        return decl;
    }
    let target = assignment_target_before(text, start)?;
    if let Some(local) = model.resolve_local(&target, start) {
        decl = model.var_decls.iter().find(|decl| {
            !decl.is_field
                && decl.name == target
                && decl.name_start == local.name_start
                && decl.name_end == local.name_end
        });
    }
    if decl.is_none() {
        let owner = model
            .types
            .iter()
            .find(|ty| ty.span_start <= start && start <= ty.span_end)
            .map(|ty| ty.name.as_str());
        decl = model.var_decls.iter().find(|decl| {
            decl.is_field
                && decl.name == target
                && owner.is_none_or(|owner| decl.owner_type == owner)
        });
    }
    decl
}

fn decl_has_post_name_dims(text: &str, decl: &crate::model::VarDeclSite) -> bool {
    let end = decl.init_span.map(|(start, _)| start).unwrap_or_else(|| {
        text[decl.name_end.min(text.len())..]
            .find(['=', ';'])
            .map_or(text.len(), |offset| decl.name_end.min(text.len()) + offset)
    });
    let end = end.min(text.len());
    decl.name_end <= end && text[decl.name_end..end].contains('[')
}

fn push_type_change_quickfix(
    document: &Document,
    model: &SemanticModel,
    uri: &str,
    start: usize,
    end: usize,
    actual_display: &str,
    actual_ty: Option<TypeId>,
    actions: &mut Vec<Value>,
) -> bool {
    let Some(decl) = find_mismatch_decl(model, &document.text, start, end) else {
        return false;
    };
    if decl.type_display.trim() == "var"
        || decl.type_display.trim() == actual_display
        || decl.type_start >= decl.type_end
        || decl.type_end > document.text.len()
        || decl_has_post_name_dims(&document.text, decl)
        || actual_display.contains(" & ")
    {
        return true;
    }
    let mut edits = vec![json!({
        "range": document
            .lines
            .range(&document.text, decl.type_start, decl.type_end),
        "newText": actual_display
    })];
    if let Some(ty) = actual_ty {
        let Some(imports) = needed_imports_for_type(model, ty) else {
            return true;
        };
        if let Some(edit) = build_import_edit(document, model, &imports) {
            edits.push(edit);
        }
    }
    actions.push(json!({
        "title": format!("Change type of '{}' to '{}'", decl.name, actual_display),
        "kind": "quickfix",
        "edit": edit_for_uri(uri, edits)
    }));
    true
}

fn push_change_return_type_quickfix(
    document: &Document,
    model: &SemanticModel,
    uri: &str,
    start: usize,
    actual_display: &str,
    actual_ty: Option<TypeId>,
    actions: &mut Vec<Value>,
) {
    let Some(signature) = model.signatures.iter().find(|signature| {
        !signature.is_constructor
            && signature.return_type_span.is_some()
            && signature
                .body_span
                .is_some_and(|(body_start, body_end)| start >= body_start && start <= body_end)
    }) else {
        return;
    };
    let Some((type_start, type_end)) = signature.return_type_span else {
        return;
    };
    if type_end > document.text.len() {
        return;
    }
    let mut edits = vec![json!({
        "range": document.lines.range(&document.text, type_start, type_end),
        "newText": actual_display
    })];
    if let Some(ty) = actual_ty {
        let Some(imports) = needed_imports_for_type(model, ty) else {
            return;
        };
        if let Some(edit) = build_import_edit(document, model, &imports) {
            edits.push(edit);
        }
    }
    actions.push(json!({
        "title": format!("Change return type of '{}' to '{}'", signature.name, actual_display),
        "kind": "quickfix",
        "edit": edit_for_uri(uri, edits)
    }));
}

fn push_structured_incompatible_quickfix(
    document: &Document,
    model: &SemanticModel,
    uri: &str,
    issue: &crate::diagnostics::Diagnostic,
    actions: &mut Vec<Value>,
) {
    let text = &document.text;
    let len = text.len();
    let start = issue.start.min(len);
    let end = issue.end.min(len).max(start);
    let expr = &text[start..end];
    if issue.castable
        && let Some(to) = issue.to_type
        && type_is_writable(to)
    {
        let target = crate::types::render_type(to);
        if !target.is_empty() && target != "unknown" && target != "?" {
            actions.push(json!({
                "title": format!("Cast to '{target}'"),
                "kind": "quickfix",
                "edit": edit_for_uri(uri, vec![json!({
                    "range": document.lines.range(text, start, end),
                    "newText": format!("({target}) ({expr})")
                })])
            }));
        }
    }
    if issue.unwrap_optional && !expr.trim().is_empty() {
        actions.push(json!({
            "title": "Unwrap with orElseThrow()",
            "kind": "quickfix",
            "edit": edit_for_uri(uri, vec![json!({
                "range": document.lines.range(text, start, end),
                "newText": format!("({expr}).orElseThrow()")
            })])
        }));
    }
    let actual_display = issue
        .from_type
        .and_then(writable_type_display)
        .filter(|display| !display.contains(" & "));
    if let Some(display) = actual_display {
        use crate::diagnostics::ConversionContext;
        match issue.conversion_context {
            ConversionContext::Initializer | ConversionContext::Assignment => {
                push_type_change_quickfix(
                    document,
                    model,
                    uri,
                    start,
                    end,
                    &display,
                    issue.from_type,
                    actions,
                );
            }
            ConversionContext::Return => {
                push_change_return_type_quickfix(
                    document,
                    model,
                    uri,
                    start,
                    &display,
                    issue.from_type,
                    actions,
                );
            }
            ConversionContext::Other => {}
        }
    }
}

fn push_incompatible_type_quickfix(
    document: &Document,
    model: &SemanticModel,
    uri: &str,
    issue: &crate::java::Issue,
    actions: &mut Vec<Value>,
) {
    let Some(rest) = issue.message.strip_prefix("incompatible types: ") else {
        return;
    };
    let Some((actual, _expected)) = rest.split_once(" cannot be converted to ") else {
        return;
    };
    let actual = actual.trim();
    if actual.is_empty()
        || matches!(actual, "null" | "var" | "void")
        || actual.contains(" & ")
        || actual.contains("capture")
    {
        return;
    }
    let mut decl = model.var_decls.iter().find(|decl| {
        decl.init_span
            .is_some_and(|(start, end)| issue.start >= start && issue.start <= end)
    });
    if decl.is_none()
        && let Some(target) = assignment_target_before(&document.text, issue.start)
    {
        if let Some(local) = model.resolve_local(&target, issue.start) {
            decl = model.var_decls.iter().find(|decl| {
                !decl.is_field
                    && decl.name == target
                    && decl.name_start == local.name_start
                    && decl.name_end == local.name_end
            });
        }
        if decl.is_none() {
            let owner = model
                .types
                .iter()
                .find(|ty| ty.span_start <= issue.start && issue.start <= ty.span_end)
                .map(|ty| ty.name.as_str());
            decl = model.var_decls.iter().find(|decl| {
                decl.is_field
                    && decl.name == target
                    && owner.is_none_or(|owner| decl.owner_type == owner)
            });
        }
    }
    if let Some(decl) = decl {
        if decl.type_display.trim() != "var"
            && decl.type_display.trim() != actual
            && decl.type_start < decl.type_end
            && decl.type_end <= document.text.len()
            && !decl_has_post_name_dims(&document.text, decl)
        {
            let range = document
                .lines
                .range(&document.text, decl.type_start, decl.type_end);
            actions.push(json!({
                "title": format!("Change type of '{}' to '{}'", decl.name, actual),
                "kind": "quickfix",
                "edit": edit_for_uri(uri, vec![json!({"range": range, "newText": actual})])
            }));
        }
        return;
    }
    if let Some(signature) = model.signatures.iter().find(|signature| {
        !signature.is_constructor
            && signature.return_type_span.is_some()
            && signature
                .body_span
                .is_some_and(|(start, end)| issue.start >= start && issue.start <= end)
    }) && let Some((type_start, type_end)) = signature.return_type_span
        && type_end <= document.text.len()
    {
        let range = document.lines.range(&document.text, type_start, type_end);
        actions.push(json!({
            "title": format!("Change return type of '{}' to '{}'", signature.name, actual),
            "kind": "quickfix",
            "edit": edit_for_uri(uri, vec![json!({"range": range, "newText": actual})])
        }));
    }
}

fn assignment_target_before(text: &str, offset: usize) -> Option<String> {
    let offset = offset.min(text.len());
    let statement_start = text[..offset]
        .rfind([';', '{', '}', '\n'])
        .map_or(0, |index| index + 1);
    let slice = &text[statement_start..offset];
    let eq = slice.rfind('=')?;
    let before = slice[..eq].trim_end();
    let after = slice[eq + 1..].trim_start();
    if !after.is_empty() {
        return None;
    }
    let previous = before.chars().next_back()?;
    if matches!(
        previous,
        '=' | '!' | '<' | '>' | '+' | '-' | '*' | '/' | '%' | '&' | '|' | '^'
    ) {
        return None;
    }
    let mut start = before.len();
    for (index, ch) in before.char_indices().rev() {
        if java::is_ident_continue(ch) {
            start = index;
        } else {
            break;
        }
    }
    let name = &before[start..];
    if !name.is_empty() && name.chars().next().is_some_and(java::is_ident_start) {
        Some(name.to_owned())
    } else {
        None
    }
}

fn push_call_signature_quickfix(
    document: &Document,
    model: &SemanticModel,
    uri: &str,
    issue: &crate::java::Issue,
    actions: &mut Vec<Value>,
) {
    let (name, is_constructor) =
        if let Some(rest) = issue.message.strip_prefix("no suitable method '") {
            let Some((name, _)) = rest.split_once('\'') else {
                return;
            };
            (name.to_owned(), false)
        } else if let Some(rest) = issue.message.strip_prefix("no suitable constructor for '") {
            let Some((name, _)) = rest.split_once('\'') else {
                return;
            };
            (name.to_owned(), true)
        } else {
            return;
        };
    let Some(call) = model.calls.iter().find(|call| {
        call.is_constructor == is_constructor && call.name == name && call.name_start == issue.start
    }) else {
        return;
    };
    let Some(target_display) = call
        .target_display
        .as_deref()
        .or(call.target_type.as_deref())
    else {
        return;
    };
    let (base, _) = split_type_display(target_display);
    if base.is_empty() || call.arg_types.len() != call.args.len() {
        return;
    }
    let mut signatures: Vec<_> = model
        .signatures
        .iter()
        .filter(|signature| {
            signature.owner == base
                && signature.name == call.name
                && signature.is_constructor == call.is_constructor
        })
        .collect();
    signatures.sort_by_key(|signature| {
        (signature.params.len() as isize - call.args.len() as isize).unsigned_abs()
    });
    let Some(signature) = signatures.first().copied() else {
        return;
    };
    if signature.params.iter().any(|param| param.varargs) {
        return;
    }
    let declaration_start = document.text[..signature.name_start.min(document.text.len())]
        .rfind(['{', '}', ';'])
        .map_or(0, |index| index + 1);
    let signature_prefix_end = signature
        .return_type_span
        .map(|(start, _)| start)
        .unwrap_or(signature.name_start)
        .min(document.text.len());
    if declaration_start < signature_prefix_end
        && document.text[declaration_start..signature_prefix_end].contains('<')
    {
        // Changing the parameter types of a generic method can invalidate its
        // type variables, bounds or return type.
        return;
    }
    let mut params = Vec::new();
    for (index, arg_type) in call.arg_types.iter().enumerate() {
        let Some(arg_type) = arg_type.as_deref() else {
            return;
        };
        let arg_type = arg_type.trim();
        if arg_type.is_empty() || matches!(arg_type, "null" | "var" | "void") {
            return;
        }
        let param_name = signature
            .params
            .get(index)
            .map(|param| param.name.as_str())
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("arg{index}"));
        params.push(format!("{arg_type} {param_name}"));
    }
    let params_text = params.join(", ");
    let signature_text = format!("{}({})", call.name, params_text);
    let title = if call.is_constructor {
        format!("Change constructor '{}' to '{}'", call.name, signature_text)
    } else {
        format!(
            "Change signature of '{}' to '{}'",
            call.name, signature_text
        )
    };
    let range = document.lines.range(
        &document.text,
        signature.params_span.0,
        signature.params_span.1,
    );
    actions.push(json!({
        "title": title,
        "kind": "quickfix",
        "edit": edit_for_uri(uri, vec![json!({"range": range, "newText": format!("({params_text})")})])
    }));
}

fn is_literal_argument(argument: &str) -> bool {
    let text = argument.trim();
    text.starts_with('"')
        || text.starts_with('\'')
        || text.starts_with(|ch: char| ch.is_ascii_digit())
        || (text.starts_with('-') && text[1..].starts_with(|ch: char| ch.is_ascii_digit()))
        || matches!(text, "true" | "false" | "null")
}

pub(crate) fn apply_format_settings(options: &mut formatter::FormatOptions, settings: &Value) {
    if !settings.is_object() {
        return;
    }
    if let Some(format) = settings.get("format") {
        options.apply_json(format);
    }
    if let Some(code_style) = settings.get("codeStyle") {
        options.apply_json(code_style);
    }
    if let Some(java) = settings.get("java") {
        if let Some(format) = java.get("format") {
            options.apply_json(format);
        }
        if let Some(code_style) = java.get("codeStyle") {
            options.apply_json(code_style);
        }
    }
    options.apply_json(settings);
}

fn apply_editorconfig_text(options: &mut formatter::FormatOptions, params: &Value) {
    let Some(options_value) = params.get("options") else {
        return;
    };
    for key in ["editorconfig", "editorConfig", "editorconfigText"] {
        if let Some(text) = options_value.get(key).and_then(Value::as_str) {
            formatter::apply_editorconfig(options, text);
        }
    }
}

pub(crate) fn format_document_with(
    text: &str,
    base: &formatter::FormatOptions,
    params: &Value,
) -> String {
    let mut options = base.clone();
    apply_format_settings(&mut options, params.get("options").unwrap_or(&Value::Null));
    apply_editorconfig_text(&mut options, params);
    formatter::format_with_options(text, &options)
}

fn is_project_metadata_path(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    matches!(
        name,
        "pom.xml" | "build.gradle" | "build.gradle.kts" | "libs.versions.toml" | ".classpath"
    ) || path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("jar"))
}

fn configured_severity(
    inspections: &HashMap<String, String>,
    suffix: &str,
    default: u64,
) -> Option<u64> {
    let full = format!("org.eclipse.jdt.core.compiler.problem.{suffix}");
    let Some(value) = inspections.get(&full).or_else(|| inspections.get(suffix)) else {
        return Some(default);
    };
    match value.trim().to_ascii_lowercase().as_str() {
        "ignore" | "off" | "false" | "disabled" => None,
        "error" | "true" => Some(1),
        "warning" => Some(2),
        "info" | "information" => Some(3),
        _ => Some(default),
    }
}

fn document_diagnostics_params(
    uri: &str,
    document: &Document,
    workspace_known: bool,
    unresolved_enabled: bool,
    inspections: &HashMap<String, String>,
) -> Value {
    let len = document.text.len();
    let mut diagnostics: Vec<Value> = document
        .index
        .issues
        .iter()
        .filter_map(|issue| {
            let start = issue.start.min(len);
            let end = issue.end.min(len).max(start);
            let (message, code) = crate::diagnostics::canonical_legacy(&issue.message, None);
            let severity = if message.starts_with("duplicate import '") {
                2
            } else if message == "unreachable statement" {
                configured_severity(inspections, "deadCode", 1).unwrap_or(0)
            } else {
                1
            };
            if severity == 0 {
                return None;
            }
            let mut diagnostic = json!({
                "range": document.lines.range(&document.text, start, end),
                "severity": severity,
                "source": "arro-jls",
                "message": message
            });
            if let Some(code) = code {
                diagnostic["code"] = json!(code);
            }
            Some(diagnostic)
        })
        .collect();
    let is_module_info = document
        .path
        .as_ref()
        .and_then(|path| path.file_name())
        .and_then(|name| name.to_str())
        .is_some_and(|name| name == "module-info.java");
    if unresolved_enabled
        && !is_module_info
        && let Some(model) = &document.model
    {
        let mut legacy: Vec<(u64, Option<String>, String)> = diagnostics
            .iter()
            .map(|value| {
                (
                    value["range"]["start"]["line"].as_u64().unwrap_or(0),
                    value["code"].as_str().map(str::to_owned),
                    value["message"].as_str().unwrap_or("").to_owned(),
                )
            })
            .collect();
        let structured = model.analysis.is_some() && workspace_known;
        let mut flow_issues: Vec<unresolved::UnresolvedIssue> =
            unresolved::definite_assignment_issues(model, &document.text, &document.index.tokens);
        if !structured {
            flow_issues.extend(unresolved::checked_exception_issues(model));
        }
        let issues = flow_issues.into_iter().chain(unresolved::analyze(
            model,
            &document.index.tokens,
            &document.text,
            workspace_known,
        ));
        for issue in issues {
            if model.is_repaired_span(issue.start, issue.end) {
                continue;
            }
            let start = issue.start.min(len);
            let end = issue.end.min(len).max(start);
            let range = document.lines.range(&document.text, start, end);
            let line = u64::from(range.start.line);
            let (message, code) =
                crate::diagnostics::canonical_legacy(&issue.message, Some(issue.code));
            let code = code.unwrap_or(issue.code);
            legacy.push((line, Some(code.to_owned()), message.clone()));
            diagnostics.push(json!({
                "range": range,
                "severity": 1,
                "source": "arro-jls",
                "code": code,
                "message": message
            }));
        }
        if workspace_known && let Some(analysis) = &model.analysis {
            let has_unresolved_import = diagnostics
                .iter()
                .any(|diagnostic| diagnostic["code"] == "unresolved-import");
            let mut legacy_by_line: HashMap<u64, Vec<(Option<String>, String)>> = HashMap::new();
            for (legacy_line, legacy_code, legacy_message) in &legacy {
                legacy_by_line
                    .entry(*legacy_line)
                    .or_default()
                    .push((legacy_code.clone(), legacy_message.clone()));
            }
            let mut seen: HashSet<(u64, u64, u64, &'static str, String)> = HashSet::new();
            for issue in &analysis.diagnostics {
                if model.is_repaired_span(issue.start, issue.end) {
                    continue;
                }
                let start = issue.start.min(len);
                let end = issue.end.min(len).max(start);
                let range = document.lines.range(&document.text, start, end);
                let line = u64::from(range.start.line);
                let start_char = u64::from(range.start.character);
                let end_char = u64::from(range.end.character);
                if !seen.insert((
                    line,
                    start_char,
                    end_char,
                    issue.code,
                    issue.message.clone(),
                )) {
                    continue;
                }
                if matches!(
                    issue.code,
                    "duplicate-field"
                        | "duplicate-method"
                        | "duplicate-constructor"
                        | "duplicate-type"
                        | "duplicate-local"
                ) {
                    continue;
                }
                if has_unresolved_import
                    && (issue.message.starts_with("cannot find symbol: ")
                        || issue.code.starts_with("unresolved-"))
                {
                    continue;
                }
                let redundant = legacy_by_line.get(&line).is_some_and(|entries| {
                    entries.iter().any(|(legacy_code, legacy_message)| {
                        if legacy_message == &issue.message {
                            return true;
                        }
                        let code = issue.code;
                        if code == "missing-return" && legacy_message == "missing return statement"
                        {
                            return true;
                        }
                        if code == "unexpected-return-value"
                            && legacy_message == "cannot return a value from void method"
                        {
                            return true;
                        }
                        if code.starts_with("incompatible-types")
                            && legacy_message.starts_with("incompatible types:")
                        {
                            return true;
                        }
                        if matches!(
                            code,
                            "no-suitable-method" | "unresolved-constructor" | "ambiguous-call"
                        ) && legacy_message.starts_with("no suitable ")
                        {
                            return true;
                        }
                        if matches!(code, "checked-exception" | "override-throws")
                            && legacy_code.as_deref().is_some_and(|c| {
                                matches!(c, "checked-exception" | "override-throws")
                            })
                        {
                            return true;
                        }
                        if code.starts_with("unresolved-")
                            && (legacy_code
                                .as_deref()
                                .is_some_and(|c| c.starts_with("unresolved-"))
                                || legacy_message.starts_with("cannot find")
                                || legacy_message.starts_with("cannot resolve"))
                        {
                            return true;
                        }
                        false
                    })
                });
                if redundant {
                    continue;
                }
                // Missing-return diagnostics are emitted by the legacy flow
                // pass when it knows the method; only add the new one when the
                // legacy pass skipped the method (for example, due to switch).
                if issue.code == "missing-return"
                    && legacy
                        .iter()
                        .any(|(_, _, message)| message == "missing return statement")
                {
                    continue;
                }
                diagnostics.push(json!({
                    "range": range,
                    "severity": issue.severity,
                    "source": "arro-jls",
                    "code": issue.code,
                    "message": issue.message
                }));
            }
        }
    }
    let new_inspections_enabled = inspections.keys().any(|key| {
        let suffix = key.rsplit('.').next().unwrap_or(key.as_str());
        crate::inspections::is_inspection_suffix(suffix)
    });
    if new_inspections_enabled {
        for finding in
            crate::inspections::analyze(&document.text, &document.index, document.model.as_ref())
        {
            let full = format!("org.eclipse.jdt.core.compiler.problem.{}", finding.suffix);
            if !inspections.contains_key(&full) && !inspections.contains_key(finding.suffix) {
                continue;
            }
            let Some(severity) = configured_severity(inspections, finding.suffix, finding.severity)
            else {
                continue;
            };
            if severity == 1 {
                // Inspections are warnings only; never turn them into errors.
                continue;
            }
            let start = finding.start.min(len);
            let end = finding.end.min(len).max(start);
            diagnostics.push(json!({
                "range": document.lines.range(&document.text, start, end),
                "severity": severity,
                "source": "arro-jls",
                "code": finding.code,
                "message": finding.message
            }));
        }
    }
    add_unused_member_warnings(document, len, &mut diagnostics, inspections);
    if let Some(severity) = configured_severity(inspections, "unusedImport", 2) {
        for import in unused_imports(document) {
            let start = import.span_start.min(len);
            let end = import.span_end.min(len).max(start);
            diagnostics.push(json!({
                "range": document.lines.range(&document.text, start, end),
                "severity": severity,
                "source": "arro-jls",
                "code": "unused-import",
                "message": format!("unused import '{}'", import.path)
            }));
        }
    }
    diagnostics.sort_by_key(|diagnostic| {
        (
            diagnostic["range"]["start"]["line"].as_u64().unwrap_or(0),
            diagnostic["range"]["start"]["character"]
                .as_u64()
                .unwrap_or(0),
        )
    });
    let mut params = json!({"uri": uri, "diagnostics": diagnostics});
    if let Some(version) = document.version {
        params["version"] = json!(version);
    }
    params
}

fn publish_document_diagnostics(
    uri: &str,
    document: &Document,
    workspace_known: bool,
    unresolved_enabled: bool,
    inspections: &HashMap<String, String>,
    send: &mut dyn FnMut(Value),
) {
    let params = document_diagnostics_params(
        uri,
        document,
        workspace_known,
        unresolved_enabled,
        inspections,
    );
    send(notification("textDocument/publishDiagnostics", params));
}

/// Full from-scratch diagnostics used to verify the incremental quick answer.
pub(crate) fn verified_open_diagnostics(
    uri: &str,
    document: &Document,
    workspace_known: bool,
    unresolved_enabled: bool,
    inspections: &HashMap<String, String>,
) -> Vec<Value> {
    let _snapshot = crate::semantic::analysis_snapshot();
    let fresh = Document::new(
        uri,
        document.text.clone(),
        document.version,
        workspace_known,
    );
    let params = document_diagnostics_params(
        uri,
        &fresh,
        workspace_known,
        unresolved_enabled,
        inspections,
    );
    params
        .get("diagnostics")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// Diagnostics of an open document, computed on the background worker.
pub(crate) fn open_document_diagnostics(
    uri: &str,
    document: &Document,
    workspace_known: bool,
    unresolved_enabled: bool,
    inspections: &HashMap<String, String>,
) -> Vec<Value> {
    let params = document_diagnostics_params(
        uri,
        document,
        workspace_known,
        unresolved_enabled,
        inspections,
    );
    params
        .get("diagnostics")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// Diagnostics of a closed workspace file, computed on the background worker.
pub(crate) fn background_diagnostics(
    uri: &str,
    path: &Path,
    unresolved_enabled: bool,
    inspections: &HashMap<String, String>,
) -> Option<Vec<Value>> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_SCAN_FILE_BYTES {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let _snapshot = crate::semantic::analysis_snapshot();
    let document = Document::new(uri, text, None, true);
    let params = document_diagnostics_params(uri, &document, true, unresolved_enabled, inspections);
    Some(
        params
            .get("diagnostics")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    )
}

fn count_ident_occurrences(text: &str, name: &str) -> usize {
    if name.is_empty() {
        return 0;
    }
    let mut count = 0usize;
    let mut i = 0usize;
    while i < text.len() {
        let ch = text[i..].chars().next().expect("char boundary");
        if java::is_ident_start(ch) {
            let start = i;
            i += ch.len_utf8();
            while i < text.len() {
                let c = text[i..].chars().next().expect("char boundary");
                if java::is_ident_continue(c) {
                    i += c.len_utf8();
                } else {
                    break;
                }
            }
            if &text[start..i] == name {
                count += 1;
            }
        } else {
            i += ch.len_utf8();
        }
    }
    count
}

fn identifier_counts(text: &str) -> HashMap<&str, usize> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    let mut i = 0usize;
    while i < text.len() {
        let ch = text[i..].chars().next().expect("char boundary");
        if java::is_ident_start(ch) {
            let start = i;
            i += ch.len_utf8();
            while i < text.len() {
                let c = text[i..].chars().next().expect("char boundary");
                if java::is_ident_continue(c) {
                    i += c.len_utf8();
                } else {
                    break;
                }
            }
            *counts.entry(&text[start..i]).or_insert(0) += 1;
        } else {
            i += ch.len_utf8();
        }
    }
    counts
}

fn add_unused_member_warnings(
    document: &Document,
    len: usize,
    diagnostics: &mut Vec<Value>,
    inspections: &HashMap<String, String>,
) {
    if document
        .model
        .as_ref()
        .is_none_or(|m| !m.repaired_spans.is_empty())
    {
        return;
    }
    let Some(model) = document.model.as_ref() else {
        return;
    };
    if model.has_lombok {
        return;
    }
    let counts = identifier_counts(&document.text);
    let mut push_warning = |start: usize, end: usize, code: &str, suffix: &str, message: String| {
        let Some(severity) = configured_severity(inspections, suffix, 2) else {
            return;
        };
        let start = start.min(len);
        let end = end.min(len).max(start);
        diagnostics.push(json!({
            "range": document.lines.range(&document.text, start, end),
            "severity": severity,
            "source": "arro-jls",
            "code": code,
            "message": message
        }));
    };
    for decl in &model.var_decls {
        if decl.is_field || decl.implicitly_initialized || decl.name.is_empty() {
            continue;
        }
        if counts.get(decl.name.as_str()).copied().unwrap_or(0) <= 1 {
            push_warning(
                decl.name_start,
                decl.name_end,
                "unused-variable",
                "unusedLocalVariable",
                format!("local variable '{}' is never used", decl.name),
            );
        }
    }
    for ty in &model.types {
        for member in &ty.members {
            if !member.is_private || member.kind == SymbolKind::Constructor {
                continue;
            }
            if counts.get(member.name.as_str()).copied().unwrap_or(0) > 1 {
                continue;
            }
            let kind = if member.kind == SymbolKind::Method {
                "method"
            } else {
                "field"
            };
            push_warning(
                member.name_start,
                member.name_end,
                "unused-private-member",
                "unusedPrivateMember",
                format!("private {kind} '{}' is never used", member.name),
            );
        }
    }
}

fn innermost_type(index: &JavaIndex, offset: usize) -> Option<usize> {
    index
        .symbols
        .iter()
        .enumerate()
        .filter(|(_, symbol)| {
            symbol.kind.is_type() && symbol.start <= offset && offset <= symbol.end
        })
        .min_by_key(|(_, symbol)| symbol.end - symbol.start)
        .map(|(position, _)| position)
}

fn owner_type_range(index: &JavaIndex, symbol_index: usize) -> Option<(usize, usize)> {
    let mut parent = index.symbols.get(symbol_index)?.parent;
    while let Some(parent_index) = parent {
        let symbol = &index.symbols[parent_index];
        if symbol.kind.is_type() {
            return Some((symbol.start, symbol.end));
        }
        parent = symbol.parent;
    }
    None
}

fn resolve_local_symbol(
    index: &JavaIndex,
    offset: usize,
    name: &str,
    token_start: usize,
    token_end: usize,
) -> Option<usize> {
    if let Some(symbol_index) = index
        .symbols
        .iter()
        .position(|symbol| symbol.name_start == token_start && symbol.name_end == token_end)
    {
        return Some(symbol_index);
    }
    let mut current = innermost_type(index, offset);
    while let Some(type_index) = current {
        let type_symbol = &index.symbols[type_index];
        if type_symbol.name == name {
            return Some(type_index);
        }
        if let Some(symbol_index) = index.symbols.iter().position(|symbol| {
            symbol.parent == Some(type_index) && symbol.name == name && !symbol.kind.is_type()
        }) {
            return Some(symbol_index);
        }
        if let Some(symbol_index) = index.symbols.iter().position(|symbol| {
            symbol.parent == Some(type_index) && symbol.name == name && symbol.kind.is_type()
        }) {
            return Some(symbol_index);
        }
        current = type_symbol.parent;
    }
    if let Some(symbol_index) = index
        .symbols
        .iter()
        .position(|symbol| symbol.name == name && symbol.kind.is_type())
    {
        return Some(symbol_index);
    }
    index.symbols.iter().position(|symbol| symbol.name == name)
}

fn local_variable_type(
    tokens: &[java::Token],
    text: &str,
    name: &str,
    offset: usize,
) -> Option<String> {
    let mut idx = tokens.partition_point(|token| token.start < offset);
    while idx > 0 {
        idx -= 1;
        let token = tokens[idx];
        if token.kind != TokKind::Ident || java::token_text(text, &token) != name {
            continue;
        }
        if idx > 0 && tokens[idx - 1].kind == TokKind::Dot {
            continue;
        }
        if let Some(next) = tokens.get(idx + 1)
            && matches!(next.kind, TokKind::Dot | TokKind::LParen)
        {
            continue;
        }
        if let Some(type_name) = java::type_before_ident(tokens, text, idx) {
            return Some(type_name);
        }
    }
    None
}

fn nest_host(key: &str, package: &str) -> String {
    let relative = if package.is_empty() {
        key
    } else {
        key.strip_prefix(&format!("{package}.")).unwrap_or(key)
    };
    let host = relative.split(['.', '$']).next().unwrap_or(relative);
    if package.is_empty() {
        host.to_owned()
    } else {
        format!("{package}.{host}")
    }
}

fn member_accessible(
    universe: &mut crate::typeenv::Universe,
    package: &str,
    current_key: &str,
    member: &crate::typeenv::ResolvedMember,
    receiver_ty: TypeId,
    receiver_is_special: bool,
) -> bool {
    use crate::typeenv::Visibility;
    if current_key.is_empty() {
        // No enclosing type information: be conservative for public members
        // and package-private members in the same package.
        return match member.member.visibility {
            Visibility::Public => true,
            Visibility::Package => member.owner_package == package,
            Visibility::Protected | Visibility::Private => false,
        };
    }
    if member.member.visibility == Visibility::Public {
        return true;
    }
    let same_nest =
        nest_host(current_key, package) == nest_host(&member.owner_key, &member.owner_package);
    match member.member.visibility {
        Visibility::Public => true,
        Visibility::Private => same_nest,
        Visibility::Package => member.owner_package == package || same_nest,
        Visibility::Protected => {
            if member.owner_package == package || same_nest {
                return true;
            }
            let current_ty = crate::types::class(current_key, Vec::new());
            let owner_ty = crate::types::class(&member.owner_key, Vec::new());
            let current_known = universe.class_info(current_key).is_some();
            let owner_known = universe.class_info(&member.owner_key).is_some();
            if !current_known || !owner_known {
                return false;
            }
            if !universe.is_subtype(current_ty, owner_ty) {
                return false;
            }
            let receiver_known = crate::types::class_name(receiver_ty)
                .is_some_and(|name| universe.class_info(&name).is_some());
            if !receiver_is_special
                && !member.member.is_static
                && (!receiver_known || !universe.is_subtype(receiver_ty, current_ty))
            {
                return false;
            }
            true
        }
    }
}

fn fallback_member_allowed(
    member: &crate::model::MemberType,
    current_key: &str,
    current_package: &str,
    receiver_key: &str,
    receiver_package: &str,
) -> bool {
    if member.is_public {
        return true;
    }
    let same_type = !current_key.is_empty() && current_key == receiver_key;
    let same_nest = !current_key.is_empty()
        && nest_host(current_key, current_package) == nest_host(receiver_key, receiver_package);
    if member.is_private {
        return same_nest;
    }
    if member.is_protected {
        return same_type || same_nest;
    }
    receiver_package == current_package || same_nest
}

fn members_of_type(index: &JavaIndex, type_index: usize) -> Vec<(String, SymbolKind, String)> {
    index
        .symbols
        .iter()
        .filter(|symbol| {
            symbol.parent == Some(type_index) && symbol.kind != SymbolKind::Constructor
        })
        .map(|symbol| (symbol.name.clone(), symbol.kind, symbol.detail.clone()))
        .collect()
}

fn completion_kind(kind: SymbolKind) -> u32 {
    match kind {
        SymbolKind::Method => 2,
        SymbolKind::Constructor => 4,
        SymbolKind::Field => 5,
        SymbolKind::Local => 6,
        SymbolKind::Class | SymbolKind::Record => 7,
        SymbolKind::Interface => 8,
        SymbolKind::Enum => 13,
    }
}

fn import_additional_edit(document: &Document, fqn: &str, simple_name: &str) -> Option<Value> {
    let model = document.model.as_ref()?;
    if model.types.iter().any(|ty| ty.name == simple_name) {
        return None;
    }
    let (package, _) = fqn.rsplit_once('.').unwrap_or(("", fqn));
    if package == model.package {
        return None;
    }
    if model.import_decls.iter().any(|import| {
        !import.is_static
            && ((!import.is_wildcard && import.simple_name == simple_name)
                || (import.is_wildcard && import.path == format!("{package}.*")))
    }) {
        return None;
    }
    let (insert_offset, new_text) = import_insert_edit(model, fqn);
    let range = document
        .lines
        .range(&document.text, insert_offset, insert_offset);
    Some(json!({"range": range, "newText": new_text}))
}

fn import_insert_edit(model: &SemanticModel, fqn: &str) -> (usize, String) {
    if let Some(last) = model
        .import_decls
        .iter()
        .max_by_key(|import| import.span_end)
    {
        (last.span_end, format!("\nimport {fqn};"))
    } else if let Some((_, end)) = model.package_span {
        (end, format!("\nimport {fqn};"))
    } else {
        (0, format!("import {fqn};\n\n"))
    }
}

fn push_completion_item(
    items: &mut Vec<Value>,
    seen: &mut HashSet<String>,
    prefix_lower: &str,
    label: &str,
    kind: u32,
    detail: &str,
    sort: &str,
) -> bool {
    if !prefix_lower.is_empty() && !label.to_lowercase().starts_with(prefix_lower) {
        return true;
    }
    if items.len() >= MAX_COMPLETION_ITEMS {
        return false;
    }
    if !seen.insert(label.to_owned()) {
        return true;
    }
    items.push(json!({
        "label": label,
        "kind": kind,
        "detail": detail,
        "sortText": format!("{sort}{label}")
    }));
    true
}

fn document_may_reference(index: &JavaIndex, target_package: &str, name: &str) -> bool {
    if index.package == target_package {
        return true;
    }
    if target_package.is_empty() {
        return false;
    }
    let qualified = format!("{target_package}.{name}");
    let wildcard = format!("{target_package}.*");
    index
        .imports
        .iter()
        .any(|import| import == &qualified || import == &wildcard)
}

fn is_workspace_subtype(files: &[WorkspaceFile], sub: &str, sup: &str) -> bool {
    if sub == sup {
        return true;
    }
    let mut stack = vec![sub.to_owned()];
    let mut seen = HashSet::new();
    while let Some(current) = stack.pop() {
        if !seen.insert(current.clone()) {
            continue;
        }
        let Some(supertypes) = files.iter().find_map(|file| {
            file.symbols
                .iter()
                .find(|symbol| symbol.kind.is_type() && symbol.name == current)
                .map(|symbol| symbol.supertypes.as_slice())
        }) else {
            continue;
        };
        for parent in supertypes {
            if parent == sup {
                return true;
            }
            stack.push(parent.clone());
        }
    }
    false
}

fn workspace_may_reference(file: &WorkspaceFile, target_package: &str, name: &str) -> bool {
    if file.package == target_package {
        return true;
    }
    if target_package.is_empty() {
        return false;
    }
    let qualified = format!("{target_package}.{name}");
    let wildcard = format!("{target_package}.*");
    file.semantics.as_ref().is_some_and(|model| {
        model
            .import_decls
            .iter()
            .any(|import| import.path == qualified || import.path == wildcard)
    })
}

struct TypeHierarchy {
    supertypes: HashMap<String, Vec<String>>,
}

impl TypeHierarchy {
    fn new(open: &HashMap<String, Arc<Document>>, files: &[WorkspaceFile]) -> Self {
        let mut supertypes: HashMap<String, Vec<String>> = HashMap::new();
        for file in files {
            for symbol in &file.symbols {
                if symbol.kind.is_type() {
                    supertypes
                        .entry(symbol.name.clone())
                        .or_insert_with(|| symbol.supertypes.clone());
                }
            }
        }
        for document in open.values() {
            let Some(model) = &document.model else {
                continue;
            };
            for ty in &model.types {
                if !ty.name.starts_with('<') {
                    supertypes
                        .entry(ty.name.clone())
                        .or_insert_with(|| ty.supertypes.clone());
                }
            }
        }
        Self { supertypes }
    }

    fn is_subtype(&self, sub: &str, sup: &str) -> bool {
        if sub == sup {
            return true;
        }
        let mut stack = vec![sub.to_owned()];
        let mut seen = HashSet::new();
        while let Some(current) = stack.pop() {
            if !seen.insert(current.clone()) {
                continue;
            }
            if let Some(parents) = self.supertypes.get(&current) {
                for parent in parents {
                    if parent == sup {
                        return true;
                    }
                    stack.push(parent.clone());
                }
                continue;
            }
            if let Some(ty) = builtins().find_type(&current) {
                for parent in &ty.supertypes {
                    if parent == sup {
                        return true;
                    }
                    stack.push(parent.clone());
                }
            }
        }
        false
    }
}

fn documents_may_reference_member(index: &JavaIndex, target_package: &str, owner: &str) -> bool {
    if index.package == target_package {
        return true;
    }
    if target_package.is_empty() || owner.is_empty() {
        return false;
    }
    let qualified = format!("{target_package}.{owner}");
    let wildcard = format!("{target_package}.*");
    index.imports.iter().any(|import| {
        import == &qualified
            || import == &wildcard
            || import == &format!("{qualified}.*")
            || import.starts_with(&format!("{qualified}."))
    })
}

fn workspace_may_reference_member(file: &WorkspaceFile, target_package: &str, owner: &str) -> bool {
    if file.package == target_package {
        return true;
    }
    if target_package.is_empty() || owner.is_empty() {
        return false;
    }
    let qualified = format!("{target_package}.{owner}");
    let wildcard = format!("{target_package}.*");
    let qualified_member_wildcard = format!("{qualified}.*");
    let qualified_prefix = format!("{qualified}.");
    file.semantics.as_ref().is_some_and(|model| {
        model.import_decls.iter().any(|import| {
            import.path == qualified
                || import.path == wildcard
                || import.path == qualified_member_wildcard
                || import.path.starts_with(&qualified_prefix)
        })
    })
}

fn call_result_display(model: &SemanticModel, call: &crate::model::CallSite) -> Option<String> {
    if call.is_constructor {
        return call
            .target_display
            .clone()
            .or_else(|| call.target_type.clone());
    }
    let receiver = call
        .target_display
        .clone()
        .or_else(|| call.target_type.clone())?;
    let member = crate::semantic::members_for_model(model, &receiver, true)
        .and_then(|members| {
            members
                .into_iter()
                .find(|member| member.name == call.name && member.kind == SymbolKind::Method)
        })
        .or_else(|| {
            model
                .all_members_with_inherited_for(&receiver)
                .into_iter()
                .find(|member| member.name == call.name && member.kind == SymbolKind::Method)
        })
        .or_else(|| {
            builtins()
                .all_members_with_inherited_for(&receiver)
                .into_iter()
                .find(|member| member.name == call.name && member.kind == SymbolKind::Method)
        })?;
    if member.type_display.is_empty() || member.type_display == "void" {
        None
    } else {
        Some(member.type_display)
    }
}

/// Infers the rendered type of the expression immediately before a `.` at
/// `dot_start`, including chained call results like `names.stream()`.
fn receiver_display_before_dot(
    document: &Document,
    model: &SemanticModel,
    dot_start: usize,
) -> Option<String> {
    let tokens = &document.index.tokens;
    let index = tokens
        .partition_point(|token| token.start < dot_start)
        .checked_sub(1)?;
    let token = tokens[index];
    if token.kind == TokKind::Ident {
        let name = java::token_text(&document.text, &token);
        return model.variable_type_display(name, dot_start);
    }
    if token.kind == TokKind::RParen {
        let call = model
            .calls
            .iter()
            .filter(|call| call.paren_end == token.end)
            .max_by_key(|call| call.paren_start)
            .or_else(|| {
                model
                    .calls
                    .iter()
                    .filter(|call| call.paren_start <= token.start && call.paren_end >= token.end)
                    .max_by_key(|call| call.paren_start)
            })?;
        return call_result_display(model, call);
    }
    None
}

fn enclosing_model_type_name(model: &SemanticModel, offset: usize) -> Option<String> {
    model
        .types
        .iter()
        .filter(|ty| ty.span_start <= offset && offset <= ty.span_end)
        .min_by_key(|ty| ty.span_end.saturating_sub(ty.span_start))
        .map(|ty| ty.name.clone())
}

fn static_import_brings_member(model: &SemanticModel, owner: &str, member_name: &str) -> bool {
    model.import_decls.iter().any(|import| {
        if !import.is_static {
            return false;
        }
        if import.is_wildcard {
            import
                .path
                .strip_suffix(".*")
                .and_then(|path| path.rsplit('.').next())
                == Some(owner)
        } else {
            import.simple_name == member_name
                && import
                    .path
                    .rsplit_once('.')
                    .and_then(|(owner_path, _)| owner_path.rsplit('.').next())
                    == Some(owner)
        }
    })
}

fn type_declares_member(
    model: &SemanticModel,
    type_name: &str,
    member_name: &str,
    member_kind: SymbolKind,
) -> bool {
    model.find_type(type_name).is_some_and(|ty| {
        ty.members
            .iter()
            .any(|member| member.name == member_name && member.kind == member_kind)
    })
}

#[allow(clippy::too_many_arguments)]
fn collect_member_occurrences(
    text: &str,
    tokens: &[java::Token],
    lines: &LineIndex,
    model: &SemanticModel,
    owner: &str,
    member_name: &str,
    member_kind: SymbolKind,
    hierarchy: &TypeHierarchy,
    uri: &str,
    skip_range: Option<(usize, usize)>,
    decls: &HashSet<(usize, usize)>,
    out: &mut Vec<Location>,
) {
    if !matches!(member_kind, SymbolKind::Method | SymbolKind::Field) {
        return;
    }
    for (index, token) in tokens.iter().enumerate() {
        if token.kind != TokKind::Ident || java::token_text(text, token) != member_name {
            continue;
        }
        if let Some((start, end)) = skip_range
            && token.start >= start
            && token.end <= end
        {
            continue;
        }
        if decls.contains(&(token.start, token.end)) {
            continue;
        }
        let mut in_matching_static_import = false;
        if let Some(import) = model
            .import_decls
            .iter()
            .find(|import| token.start >= import.span_start && token.end <= import.span_end)
        {
            let owner_matches = import
                .path
                .rsplit_once('.')
                .and_then(|(owner_path, _)| owner_path.rsplit('.').next())
                == Some(owner);
            if import.is_static
                && !import.is_wildcard
                && import.simple_name == member_name
                && owner_matches
            {
                in_matching_static_import = true;
            } else {
                continue;
            }
        } else if model
            .package_span
            .is_some_and(|(start, end)| token.start >= start && token.end <= end)
        {
            continue;
        }
        if model.resolve_local(member_name, token.start).is_some() {
            continue;
        }
        let prev_kind = index
            .checked_sub(1)
            .and_then(|position| tokens.get(position))
            .map(|token| token.kind);
        let next_kind = tokens.get(index + 1).map(|token| token.kind);
        let prev_is_method_ref = prev_kind == Some(TokKind::Colon)
            && index >= 2
            && tokens[index - 2].kind == TokKind::Colon;
        if !in_matching_static_import {
            match member_kind {
                SymbolKind::Method => {
                    if next_kind != Some(TokKind::LParen) && !prev_is_method_ref {
                        continue;
                    }
                }
                SymbolKind::Field => {
                    if next_kind == Some(TokKind::LParen) {
                        continue;
                    }
                }
                _ => continue,
            }
        }
        let accepted = if in_matching_static_import {
            true
        } else if prev_kind == Some(TokKind::Dot) {
            let Some(receiver_token) = index
                .checked_sub(2)
                .and_then(|position| tokens.get(position))
            else {
                continue;
            };
            if receiver_token.kind == TokKind::Ident {
                let receiver = java::token_text(text, receiver_token);
                if receiver == "this" {
                    enclosing_model_type_name(model, token.start)
                        .is_some_and(|name| hierarchy.is_subtype(&name, owner))
                } else if receiver == "super" {
                    enclosing_model_type_name(model, token.start)
                        .is_some_and(|name| name != owner && hierarchy.is_subtype(&name, owner))
                } else {
                    let receiver_type = model
                        .variable_type(receiver, token.start)
                        .unwrap_or_else(|| receiver.to_owned());
                    let (base, _) = split_type_display(&receiver_type);
                    hierarchy.is_subtype(base, owner)
                }
            } else if receiver_token.kind == TokKind::RParen {
                let call = model
                    .calls
                    .iter()
                    .filter(|call| call.paren_end == receiver_token.end)
                    .max_by_key(|call| call.paren_start)
                    .or_else(|| {
                        model.calls.iter().find(|call| {
                            call.paren_start <= receiver_token.start
                                && call.paren_end >= receiver_token.end
                        })
                    });
                let Some(call) = call else {
                    continue;
                };
                let Some(display) = call_result_display(model, call) else {
                    continue;
                };
                let (base, _) = split_type_display(&display);
                hierarchy.is_subtype(base, owner)
            } else {
                continue;
            }
        } else if prev_is_method_ref {
            let Some(receiver_token) = index
                .checked_sub(3)
                .and_then(|position| tokens.get(position))
            else {
                continue;
            };
            if receiver_token.kind != TokKind::Ident {
                continue;
            }
            let receiver = java::token_text(text, receiver_token);
            let receiver_type = model
                .variable_type(receiver, token.start)
                .unwrap_or_else(|| receiver.to_owned());
            hierarchy.is_subtype(&receiver_type, owner)
        } else {
            if static_import_brings_member(model, owner, member_name) {
                true
            } else {
                enclosing_model_type_name(model, token.start).is_some_and(|enclosing| {
                    enclosing != owner
                        && hierarchy.is_subtype(&enclosing, owner)
                        && !type_declares_member(model, &enclosing, member_name, member_kind)
                })
            }
        };
        if accepted {
            out.push(Location {
                uri: uri.to_owned(),
                range: lines.range(text, token.start, token.end),
            });
            if out.len() >= MAX_REFERENCES {
                break;
            }
        }
    }
}

fn collect_occurrences(
    text: &str,
    tokens: &[java::Token],
    lines: &LineIndex,
    search_range: Option<(usize, usize)>,
    name: &str,
    uri: &str,
    include_declaration: bool,
    decls: &HashSet<(usize, usize)>,
    model: Option<&SemanticModel>,
    out: &mut Vec<Location>,
) -> bool {
    for token in tokens {
        if token.kind != TokKind::Ident {
            continue;
        }
        if let Some((start, end)) = search_range
            && (token.start < start || token.end > end)
        {
            continue;
        }
        if java::token_text(text, token) != name {
            continue;
        }
        if model.is_some_and(|model| model.resolve_local(name, token.start).is_some()) {
            continue;
        }
        if !include_declaration && decls.contains(&(token.start, token.end)) {
            continue;
        }
        out.push(Location {
            uri: uri.to_owned(),
            range: lines.range(text, token.start, token.end),
        });
        if out.len() >= MAX_REFERENCES {
            return true;
        }
    }
    false
}

fn is_valid_java_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !java::is_ident_start(first) || JAVA_KEYWORDS.contains(&name) {
        return false;
    }
    chars.all(java::is_ident_continue)
}

fn workspace_declarations(
    files: Option<&[WorkspaceFile]>,
    path: &Path,
    name: &str,
) -> HashSet<(usize, usize)> {
    files
        .and_then(|files| files.iter().find(|file| file.path == path))
        .map(|file| {
            file.symbols
                .iter()
                .filter(|symbol| symbol.name == name)
                .map(|symbol| (symbol.name_start, symbol.name_end))
                .collect()
        })
        .unwrap_or_default()
}

fn compact_semantics(mut model: SemanticModel) -> Arc<SemanticModel> {
    // Closed-file semantics only need types/locals/imports for cross-file
    // resolution; calls/field sites/diagnostics and duplicate import paths are
    // dropped to keep the project index compact. Assign fresh empty vectors
    // instead of clear() so their transient capacities are released.
    model.calls = Vec::new();
    model.field_sites = Vec::new();
    model.type_refs = Vec::new();
    model.ident_sites = Vec::new();
    model.var_decls = Vec::new();
    model.signatures = Vec::new();
    model.throw_sites = Vec::new();
    model.flow_issues = Vec::new();
    model.issues = Vec::new();
    model.repaired_spans = Vec::new();
    model.imports = Vec::new();
    model.analysis = None;
    model.legacy_members_cache = Arc::new(std::sync::Mutex::new(HashMap::new()));
    model.legacy_supertypes_cache = Arc::new(std::sync::Mutex::new(HashMap::new()));
    model.legacy_expr_cache = Arc::new(std::sync::Mutex::new(HashMap::new()));
    Arc::new(model)
}

fn build_workspace_file(
    uri: String,
    path: PathBuf,
    text: &str,
    index: &JavaIndex,
    lines: &LineIndex,
    semantics: Option<Arc<SemanticModel>>,
) -> WorkspaceFile {
    let symbols = index
        .symbols
        .iter()
        .map(|symbol| WorkspaceSymbol {
            name: symbol.name.clone(),
            kind: symbol.kind,
            detail: symbol.detail.clone(),
            selection_range: lines.range(text, symbol.name_start, symbol.name_end),
            container: symbol
                .parent
                .map(|parent| index.symbols[parent].name.clone()),
            start: symbol.start,
            end: symbol.end,
            name_start: symbol.name_start,
            name_end: symbol.name_end,
            supertypes: symbol.supertypes.clone(),
        })
        .collect();
    WorkspaceFile {
        uri,
        path,
        package: index.package.clone(),
        symbols,
        semantics,
    }
}

fn workspace_file_from_document(uri: &str, document: &Document) -> WorkspaceFile {
    let semantics = document
        .model
        .as_ref()
        .map(|model| Arc::new(model.compact_clone()));
    build_workspace_file(
        uri.to_owned(),
        document.path.clone().unwrap_or_default(),
        &document.text,
        &document.index,
        &document.lines,
        semantics,
    )
}

fn upsert_workspace_file(files: &mut Vec<WorkspaceFile>, workspace_file: WorkspaceFile) {
    if let Some(existing) = files
        .iter_mut()
        .find(|file| file.path == workspace_file.path)
    {
        *existing = workspace_file;
    } else {
        files.push(workspace_file);
    }
}

fn scan_single_file(path: &Path) -> Option<WorkspaceFile> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_SCAN_FILE_BYTES {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    let index = java::parse(&text);
    let lines = LineIndex::new(&text);
    let _ = builtins();
    let semantics = SemanticModel::parse_closed(&text).map(compact_semantics);
    Some(build_workspace_file(
        path_to_uri(path),
        path.to_path_buf(),
        &text,
        &index,
        &lines,
        semantics,
    ))
}

fn scan_root(
    root: &Path,
    out: &mut Vec<WorkspaceFile>,
    foreign_out: &mut Vec<crate::foreign::ForeignFile>,
) {
    let mut paths = Vec::new();
    let mut foreign_paths = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .collect();
        children.sort();
        for path in children.into_iter().rev() {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let Ok(file_type) = fs::symlink_metadata(&path).map(|metadata| metadata.file_type())
            else {
                continue;
            };
            if file_type.is_dir() {
                if SKIPPED_DIRS.contains(&name.as_str()) {
                    if matches!(name.as_str(), "target" | "build" | "out") {
                        if let Ok(entries) = fs::read_dir(&path) {
                            for entry in entries.flatten() {
                                let child = entry.path();
                                let child_name =
                                    entry.file_name().to_string_lossy().to_ascii_lowercase();
                                if entry.file_type().map(|t| t.is_dir()).unwrap_or(false)
                                    && (child_name == "generated"
                                        || child_name.starts_with("generated-")
                                        || child_name.starts_with("generated_"))
                                {
                                    stack.push(child);
                                }
                            }
                        }
                    }
                } else {
                    stack.push(path);
                }
            } else if file_type.is_file() {
                if name.ends_with(".java") && name != "module-info.java" {
                    paths.push(path);
                } else if crate::foreign::is_foreign_source(&path)
                    && crate::foreign::is_source_path(&path)
                {
                    foreign_paths.push(path);
                }
            }
        }
    }
    paths.sort();
    foreign_paths.sort();
    if paths.len() < 32 {
        for path in paths {
            if let Some(workspace_file) = scan_single_file(&path) {
                out.push(workspace_file);
            }
        }
    } else {
        let workers = std::thread::available_parallelism()
            .map(|count| count.get())
            .unwrap_or(1)
            .min(8)
            .min(paths.len());
        if workers <= 1 {
            for path in paths {
                if let Some(workspace_file) = scan_single_file(&path) {
                    out.push(workspace_file);
                }
            }
        } else {
            let chunk_size = paths.len().div_ceil(workers);
            let batches: Vec<Vec<WorkspaceFile>> = std::thread::scope(|scope| {
                let handles: Vec<_> = paths
                    .chunks(chunk_size)
                    .map(|chunk| {
                        std::thread::Builder::new()
                            .name("arro-index".to_owned())
                            .stack_size(32 * 1024 * 1024)
                            .spawn_scoped(scope, move || {
                                let mut files = Vec::new();
                                for path in chunk {
                                    if let Some(workspace_file) = scan_single_file(path) {
                                        files.push(workspace_file);
                                    }
                                }
                                files
                            })
                            .expect("spawn index worker")
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|handle| handle.join().unwrap_or_default())
                    .collect()
            });
            for batch in batches {
                out.extend(batch);
            }
        }
    }
    for path in foreign_paths {
        if let Some(file) = crate::foreign::scan_file(&path) {
            foreign_out.push(file);
        }
    }
}

fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    let decoded = percent_decode(rest);
    let path = if cfg!(windows)
        && decoded.len() >= 3
        && decoded.starts_with('/')
        && decoded.as_bytes()[1].is_ascii_alphabetic()
        && decoded.as_bytes()[2] == b':'
    {
        &decoded[1..]
    } else {
        decoded.as_str()
    };
    Some(PathBuf::from(path))
}

fn path_to_uri(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let mut out = String::from("file://");
    if !text.starts_with('/') {
        out.push('/');
    }
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/' | b':' | b'@' | b'+')
        {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push(high * 16 + low);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

const JAVA_KEYWORDS: &[&str] = &[
    "abstract",
    "assert",
    "boolean",
    "break",
    "byte",
    "case",
    "catch",
    "char",
    "class",
    "const",
    "continue",
    "default",
    "do",
    "double",
    "else",
    "enum",
    "extends",
    "final",
    "finally",
    "float",
    "for",
    "goto",
    "if",
    "implements",
    "import",
    "instanceof",
    "int",
    "interface",
    "long",
    "native",
    "new",
    "package",
    "private",
    "protected",
    "public",
    "record",
    "return",
    "short",
    "static",
    "strictfp",
    "super",
    "switch",
    "synchronized",
    "this",
    "throw",
    "throws",
    "transient",
    "try",
    "var",
    "volatile",
    "while",
    "yield",
    "true",
    "false",
    "null",
];

#[cfg(test)]
mod publication_tests {
    use super::*;
    use std::sync::mpsc;

    fn background_result(uri: &str, revision: u64) -> crate::background::Result {
        crate::background::Result {
            generation: 0,
            revision,
            uri: uri.to_owned(),
            diagnostics: vec![json!({"message": "problem"})],
            open: false,
            version: None,
        }
    }

    #[test]
    fn background_diagnostics_are_dropped_while_a_file_is_open_or_superseded() {
        let (events, _received) = mpsc::channel();
        let mut server = Server::new(events);
        let uri = "file:///tmp/PublicationOpen.java";
        server.handle(
            json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {"textDocument": {
                    "uri": uri,
                    "languageId": "java",
                    "version": 1,
                    "text": "class PublicationOpen {}"
                }}
            }),
            &mut |_| {},
        );
        server.files = Some(Vec::new());
        server.background_generation = 0;
        assert!(
            server
                .on_background_result(background_result(uri, 0))
                .is_empty(),
            "an open document must ignore background diagnostics"
        );
        server.handle(
            json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didClose",
                "params": {"textDocument": {"uri": uri}}
            }),
            &mut |_| {},
        );
        let latest = *server.background_revisions.get(uri).unwrap();
        assert!(latest > 0);
        assert!(
            server
                .on_background_result(background_result(uri, latest - 1))
                .is_empty(),
            "a superseded background revision must be dropped"
        );
        let accepted = server.on_background_result(background_result(uri, latest));
        assert_eq!(accepted.len(), 1, "{accepted:?}");
        assert_eq!(
            accepted[0]["params"]["diagnostics"][0]["message"],
            "problem"
        );
    }
}
