//! Generation of override/implement method stubs for a type, based on the
//! semantic model and the embedded JDK signature index.

use std::collections::HashMap;

use crate::builtins::builtins;
use crate::java::SymbolKind;
use crate::model::{MemberType, SemanticModel, split_type_display, substitute_type};

#[derive(Clone, Debug)]
pub struct OverrideStub {
    #[allow(dead_code)]
    pub name: String,
    #[allow(dead_code)]
    pub signature: String,
    pub text: String,
}

pub fn missing_overrides(
    model: &SemanticModel,
    type_name: &str,
    member_indent: &str,
) -> Vec<OverrideStub> {
    let Some(ty) = model.find_type(type_name) else {
        return Vec::new();
    };
    let mut implemented = Vec::new();
    for member in &ty.members {
        if member.kind == SymbolKind::Method
            && let Some(key) = method_key(&member.detail)
        {
            implemented.push(key);
        }
    }
    let mut seen = Vec::new();
    let mut visited = Vec::new();
    let mut candidates: Vec<MemberType> = Vec::new();
    let supertypes = if ty.supertypes_full.is_empty() {
        &ty.supertypes
    } else {
        &ty.supertypes_full
    };
    for supertype in supertypes {
        collect_supertype_methods(
            supertype,
            model,
            &mut visited,
            &mut candidates,
            &HashMap::new(),
        );
    }
    let mut stubs = Vec::new();
    for member in candidates {
        if member.kind != SymbolKind::Method || member.is_static {
            continue;
        }
        let Some(key) = method_key(&member.detail) else {
            continue;
        };
        if implemented.contains(&key) || seen.contains(&key) {
            continue;
        }
        seen.push(key);
        let detail = member.detail.trim();
        if detail.is_empty() || detail.starts_with("public ") {
            continue;
        }
        let name = detail
            .find('(')
            .and_then(|index| detail[..index].split_whitespace().last())
            .unwrap_or("")
            .to_owned();
        if name.is_empty() {
            continue;
        }
        let text = format!(
            "{member_indent}@Override\n{member_indent}public {detail} {{\n{member_indent}    throw new UnsupportedOperationException(\"TODO\");\n{member_indent}}}"
        );
        stubs.push(OverrideStub {
            name,
            signature: format!("public {detail}"),
            text,
        });
    }
    stubs
}

pub fn missing_overrides_for_offset(
    text: &str,
    model: &SemanticModel,
    offset: usize,
) -> Option<(String, Vec<OverrideStub>, usize, String)> {
    let offset = offset.min(text.len());
    let ty = model
        .types
        .iter()
        .filter(|ty| ty.kind.is_type() && ty.span_start <= offset && offset <= ty.span_end)
        .min_by_key(|ty| ty.span_end.saturating_sub(ty.span_start))?;
    let line_start = text[..ty.name_start]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let type_indent: String = text[line_start..ty.name_start]
        .chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .collect();
    let member_indent = format!("{type_indent}    ");
    let stubs = missing_overrides(model, &ty.name, &member_indent);
    if stubs.is_empty() {
        return None;
    }
    let close_index = text[..ty.span_end.min(text.len())].rfind('}')?;
    if close_index < ty.span_start {
        return None;
    }
    let close_line_start = text[..close_index].rfind('\n').map_or(0, |index| index + 1);
    let before_close_on_line = &text[close_line_start..close_index];
    let body = stubs
        .iter()
        .map(|stub| stub.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    if before_close_on_line.trim().is_empty() {
        Some((
            ty.name.clone(),
            stubs,
            close_line_start,
            format!("{body}\n"),
        ))
    } else {
        Some((
            ty.name.clone(),
            stubs,
            close_index,
            format!("\n{body}\n{type_indent}"),
        ))
    }
}

fn collect_supertype_methods(
    name: &str,
    model: &SemanticModel,
    visited: &mut Vec<String>,
    out: &mut Vec<MemberType>,
    inherited: &HashMap<String, String>,
) {
    let rendered = substitute_type(name, inherited);
    let (basic, args) = split_type_display(&rendered);
    let simple = basic.rsplit('.').next().unwrap_or(basic);
    if simple == "Object" || visited.iter().any(|seen| seen == simple) {
        return;
    }
    visited.push(simple.to_owned());
    let (type_params, members, supertypes): (Vec<String>, Vec<MemberType>, Vec<String>) =
        if let Some(ty) = model.find_type(simple) {
            (
                ty.type_params.clone(),
                ty.members.clone(),
                if ty.supertypes_full.is_empty() {
                    ty.supertypes.clone()
                } else {
                    ty.supertypes_full.clone()
                },
            )
        } else {
            let index = builtins();
            let Some(ty) = index.find_type(simple) else {
                return;
            };
            (
                ty.type_params.clone(),
                ty.members.clone(),
                if ty.supertypes_full.is_empty() {
                    ty.supertypes.clone()
                } else {
                    ty.supertypes_full.clone()
                },
            )
        };
    let mut substitutions = HashMap::new();
    for (param, arg) in type_params.iter().zip(args.iter()) {
        let arg = arg.trim();
        let arg = arg
            .strip_prefix("? extends ")
            .or_else(|| arg.strip_prefix("? super "))
            .unwrap_or(arg)
            .trim();
        if !arg.is_empty() && arg != "?" {
            substitutions.insert(param.clone(), arg.to_owned());
        }
    }
    for member in members {
        if member.kind != SymbolKind::Method {
            continue;
        }
        out.push(if substitutions.is_empty() {
            member
        } else {
            member.substituted(&substitutions)
        });
    }
    for parent in supertypes {
        collect_supertype_methods(&parent, model, visited, out, &substitutions);
    }
}

fn method_key(detail: &str) -> Option<String> {
    let open = detail.find('(')?;
    let close = detail.rfind(')')?;
    if close < open {
        return None;
    }
    let before = detail[..open].trim();
    let name = before.split_whitespace().last()?;
    let params = &detail[open + 1..close];
    let normalized = split_params(params)
        .into_iter()
        .map(|param| normalized_param_type(&param))
        .collect::<Vec<_>>()
        .join(",");
    Some(format!("{name}({normalized})"))
}

fn split_params(params: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (index, ch) in params.char_indices() {
        match ch {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth = (depth - 1).max(0),
            ',' if depth == 0 => {
                result.push(params[start..index].trim().to_owned());
                start = index + 1;
            }
            _ => {}
        }
    }
    let tail = params[start..].trim();
    if !tail.is_empty() {
        result.push(tail.to_owned());
    }
    result
}

fn normalized_param_type(param: &str) -> String {
    let mut tokens: Vec<&str> = param
        .split_whitespace()
        .filter(|token| !matches!(*token, "final") && !token.starts_with('@'))
        .collect();
    if tokens.len() > 1 {
        tokens.pop();
    }
    tokens.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(source: &str) -> SemanticModel {
        SemanticModel::parse(source).expect("valid source")
    }

    #[test]
    fn generates_interface_and_base_methods_without_duplicates() {
        let source = r#"
interface Greeter {
    void greet(String name);
    default String label() { return "x"; }
}
abstract class Base {
    abstract int value(int x);
    String baseOnly() { return "b"; }
}
class Impl implements Greeter {
    public void greet(String other) {}
    void existing() {}
}
class Child extends Base implements Greeter {
}
"#;
        let parsed = model(source);
        let impl_stubs = missing_overrides(&parsed, "Impl", "    ");
        assert!(!impl_stubs.iter().any(|stub| stub.name == "greet"));
        // `label()` may come from Greeter but is not static; at least generation succeeds.
        let child_stubs = missing_overrides(&parsed, "Child", "    ");
        let names: Vec<&str> = child_stubs.iter().map(|stub| stub.name.as_str()).collect();
        assert!(names.contains(&"value"), "{names:?}");
        assert!(names.contains(&"baseOnly"), "{names:?}");
        let value = child_stubs
            .iter()
            .find(|stub| stub.name == "value")
            .unwrap();
        assert!(value.text.contains("@Override"), "{}", value.text);
        assert!(value.text.contains("public abstract int value(int x)") == false);
        assert!(
            value.text.contains("public int value(int x)"),
            "{}",
            value.text
        );
        assert!(
            value.text.contains("UnsupportedOperationException"),
            "{}",
            value.text
        );
    }

    #[test]
    fn generates_builtin_interface_methods() {
        let source = "import java.util.List;\nclass MyList implements List<String> {\n}\n";
        let parsed = model(source);
        let stubs = missing_overrides(&parsed, "MyList", "    ");
        let names: Vec<&str> = stubs.iter().map(|stub| stub.name.as_str()).collect();
        for expected in ["size", "isEmpty", "get", "add", "iterator"] {
            assert!(names.contains(&expected), "missing {expected}: {names:?}");
        }
    }

    #[test]
    fn computes_insertion_offset_and_text_for_multiline_and_inline_types() {
        let source = "class A implements Runnable {\n    void x() {}\n}\n";
        let parsed = model(source);
        let (name, stubs, offset, new_text) =
            missing_overrides_for_offset(source, &parsed, source.find("A").unwrap()).unwrap();
        assert_eq!(name, "A");
        assert!(stubs.iter().any(|stub| stub.name == "run"));
        let close = source.rfind('}').unwrap();
        let line_start = source[..close].rfind('\n').unwrap() + 1;
        assert_eq!(offset, line_start);
        assert!(new_text.contains("@Override"));
        assert!(new_text.ends_with('\n'));

        let inline = "class B implements Runnable {}\n";
        let parsed = model(inline);
        let (_, _, offset, new_text) =
            missing_overrides_for_offset(inline, &parsed, inline.find('B').unwrap()).unwrap();
        let close = inline.rfind('}').unwrap();
        assert_eq!(offset, close);
        assert!(new_text.starts_with("\n    @Override"));
    }

    #[test]
    fn no_overrides_for_plain_class() {
        let source = "class Plain {\n    void run() {}\n}\n";
        let parsed = model(source);
        assert!(missing_overrides(&parsed, "Plain", "    ").is_empty());
        assert!(missing_overrides_for_offset(source, &parsed, 7).is_none());
    }
}
