//! Static types at the frame's source position, taken from the language server's
//! type engine. The debugger uses them for overload selection, generic return
//! types and field owners; the runtime JDWP types remain the fallback.

use std::collections::HashMap;
use std::path::Path;

use crate::model::SemanticModel;
use crate::types;

const PROBE_PREFIX: &str = "Object __arro_dbg_probe__ = (";

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct CallInfo {
    pub owner_key: String,
    pub name: String,
    pub erased_params: Vec<String>,
    pub is_static: bool,
    pub is_constructor: bool,
    pub is_varargs: bool,
}

#[derive(Clone, Debug)]
pub struct FieldInfo {
    pub owner_key: String,
    pub is_static: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Oracle {
    pub expr_type: Option<String>,
    /// Keyed by the offset of the call's name inside the expression text.
    pub calls: HashMap<usize, CallInfo>,
    /// Keyed by the offset of the field's name inside the expression text.
    pub fields: HashMap<usize, FieldInfo>,
    /// Expression spans (relative to the expression text) and their erased types.
    pub expr_types: HashMap<(usize, usize), String>,
}

/// Normalizes a type name so erased signatures from the class file and from the
/// type engine compare equal.
pub fn normalize_erased(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        match ch {
            '/' | '$' => out.push('.'),
            ' ' => {}
            other => out.push(other),
        }
    }
    out
}

/// The erased name of a JVM descriptor parameter, in the format of
/// `types::erased_name`: `java.lang.String[]`, `int`, `pkg.Outer.Inner`.
pub fn descriptor_erased_name(descriptor: &str) -> String {
    let dims = descriptor.bytes().take_while(|b| *b == b'[').count();
    let base = &descriptor[dims..];
    let mut name = match base {
        "B" => "byte".to_owned(),
        "C" => "char".to_owned(),
        "D" => "double".to_owned(),
        "F" => "float".to_owned(),
        "I" => "int".to_owned(),
        "J" => "long".to_owned(),
        "S" => "short".to_owned(),
        "Z" => "boolean".to_owned(),
        "V" => "void".to_owned(),
        other if other.starts_with('L') && other.ends_with(';') => {
            other[1..other.len() - 1].replace('/', ".")
        }
        other => other.to_owned(),
    };
    for _ in 0..dims {
        name.push_str("[]");
    }
    normalize_erased(&name)
}

fn type_name(id: types::TypeId) -> String {
    normalize_erased(&types::erased_name(id))
}

/// Analyzes `expression` at the given one-based source line of `source`.
pub fn analyze(source: Option<&Path>, line: i64, expression: &str) -> Option<Oracle> {
    let path = source?;
    let text = std::fs::read_to_string(path).ok()?;
    let line_index = line.max(1) as usize;
    let line_start = text
        .match_indices('\n')
        .take(line_index.saturating_sub(1))
        .last()
        .map(|(index, _)| index + 1)
        .unwrap_or(0);
    if line_start > text.len() {
        return None;
    }
    let inserted = format!("{PROBE_PREFIX}{expression});\n");
    let expr_start = line_start + PROBE_PREFIX.len();
    let expr_end = expr_start + expression.len();
    let modified = format!("{}{}{}", &text[..line_start], inserted, &text[line_start..]);
    let parse = || SemanticModel::parse_with_error_analyzed_with_workspace(&modified);
    let (model, _) = crate::types::with_raw_erasure(|| {
        crate::model::with_flow_analysis(|| crate::model::with_builtin_fallback(parse))
    });
    let model = model?;
    let analysis = model.analysis.as_ref()?;
    let mut oracle = Oracle::default();
    for record in &analysis.exprs {
        if record.start >= expr_start && record.end <= expr_end {
            oracle.expr_types.insert(
                (record.start - expr_start, record.end - expr_start),
                type_name(record.ty),
            );
        }
        if record.start <= expr_start && record.end >= expr_end {
            let rendered = types::render(record.ty);
            if rendered != "unknown" {
                oracle.expr_type = Some(rendered);
            }
        }
    }
    for call in &analysis.calls {
        if call.name_start < expr_start || call.name_start >= expr_end {
            continue;
        }
        let Some(chosen) = &call.chosen else {
            continue;
        };
        let erased_params = chosen
            .member
            .params
            .iter()
            .map(|&param| type_name(param))
            .collect::<Vec<_>>();
        oracle.calls.insert(
            call.name_start - expr_start,
            CallInfo {
                owner_key: chosen.owner_key.clone(),
                name: chosen.member.name.clone(),
                erased_params,
                is_static: chosen.member.is_static,
                is_constructor: call.is_constructor,
                is_varargs: chosen.member.is_varargs,
            },
        );
    }
    for field in &analysis.fields {
        if field.name_start < expr_start || field.name_start >= expr_end {
            continue;
        }
        oracle.fields.insert(
            field.name_start - expr_start,
            FieldInfo {
                owner_key: field.owner_key.clone(),
                is_static: field.is_static,
            },
        );
    }
    Some(oracle)
}
