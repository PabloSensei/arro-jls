//! Source actions that generate boilerplate members (getters, setters and
//! constructors) for classes in the current document.

use crate::java::SymbolKind;
use crate::model::{SemanticModel, TypeInfo};

fn enclosing_class(model: &SemanticModel, offset: usize) -> Option<&TypeInfo> {
    let offset = offset.min(model.types.iter().map(|ty| ty.span_end).max().unwrap_or(0));
    model
        .types
        .iter()
        .filter(|ty| {
            ty.kind == SymbolKind::Class
                && !ty.name.starts_with('<')
                && ty.span_start <= offset
                && offset <= ty.span_end
        })
        .min_by_key(|ty| ty.span_end.saturating_sub(ty.span_start))
}

fn type_indent(text: &str, name_start: usize) -> String {
    let line_start = text[..name_start.min(text.len())]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    text[line_start..name_start.min(text.len())]
        .chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .collect()
}

fn insertion_offset(
    text: &str,
    ty: &TypeInfo,
    type_indent: &str,
    body: &str,
) -> Option<(usize, String)> {
    let close_index = text[..ty.span_end.min(text.len())].rfind('}')?;
    if close_index < ty.span_start {
        return None;
    }
    let close_line_start = text[..close_index].rfind('\n').map_or(0, |index| index + 1);
    let before_close = &text[close_line_start..close_index];
    if before_close.trim().is_empty() {
        Some((close_line_start, format!("{body}\n")))
    } else {
        Some((close_index, format!("\n{body}\n{type_indent}")))
    }
}

fn capitalize(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => {
            let mut result = first.to_uppercase().collect::<String>();
            result.push_str(chars.as_str());
            result
        }
        None => String::new(),
    }
}

fn instance_fields(ty: &TypeInfo) -> Vec<&crate::model::MemberType> {
    ty.members
        .iter()
        .filter(|member| {
            member.kind == SymbolKind::Field
                && !member.is_static
                && !member.name.is_empty()
                && !member.type_display.is_empty()
        })
        .collect()
}

fn constructor_parameter_types(detail: &str) -> Vec<String> {
    let Some(open) = detail.find('(') else {
        return Vec::new();
    };
    let Some(close) = detail.rfind(')') else {
        return Vec::new();
    };
    if close <= open {
        return Vec::new();
    }
    let inner = &detail[open + 1..close];
    if inner.trim().is_empty() {
        return Vec::new();
    }
    let mut params = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (index, ch) in inner.char_indices() {
        match ch {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth = (depth - 1).max(0),
            ',' if depth == 0 => {
                params.push(inner[start..index].trim());
                start = index + 1;
            }
            _ => {}
        }
    }
    let tail = inner[start..].trim();
    if !tail.is_empty() {
        params.push(tail);
    }
    params
        .into_iter()
        .map(|param| {
            let mut depth = 0i32;
            let mut split_at = None;
            for (index, ch) in param.char_indices() {
                match ch {
                    '<' | '(' | '[' => depth += 1,
                    '>' | ')' | ']' => depth = (depth - 1).max(0),
                    ch if ch.is_whitespace() && depth == 0 => split_at = Some(index),
                    _ => {}
                }
            }
            match split_at {
                Some(index) => param[..index].trim().to_owned(),
                None => param.to_owned(),
            }
        })
        .collect()
}

/// Generates missing getters and setters for instance fields of the class at
/// `offset`. Returns `(type_name, insertion_offset, new_text)`.
pub fn getters_and_setters(
    text: &str,
    model: &SemanticModel,
    offset: usize,
) -> Option<(String, usize, String)> {
    let ty = enclosing_class(model, offset)?;
    let indent = type_indent(text, ty.name_start);
    let member_indent = format!("{indent}    ");
    let mut blocks = Vec::new();
    for field in instance_fields(ty) {
        let capitalized = capitalize(&field.name);
        let boolean = field.type_display == "boolean";
        let getter_name = if boolean {
            format!("is{capitalized}")
        } else {
            format!("get{capitalized}")
        };
        let has_getter = ty.members.iter().any(|member| {
            member.kind == SymbolKind::Method
                && (member.name == getter_name
                    || (boolean && member.name == format!("get{capitalized}")))
        });
        if !has_getter {
            blocks.push(format!(
                "{member_indent}public {} {}() {{\n{member_indent}    return this.{};\n{member_indent}}}",
                field.type_display, getter_name, field.name
            ));
        }
        if !field.is_final {
            let setter_name = format!("set{capitalized}");
            let has_setter = ty
                .members
                .iter()
                .any(|member| member.kind == SymbolKind::Method && member.name == setter_name);
            if !has_setter {
                blocks.push(format!(
                    "{member_indent}public void {setter_name}({} {}) {{\n{member_indent}    this.{} = {};\n{member_indent}}}",
                    field.type_display, field.name, field.name, field.name
                ));
            }
        }
    }
    if blocks.is_empty() {
        return None;
    }
    let body = blocks.join("\n\n");
    let (insert_offset, new_text) = insertion_offset(text, ty, &indent, &body)?;
    Some((ty.name.clone(), insert_offset, new_text))
}

/// Generates a constructor taking all instance fields of the class at `offset`.
pub fn constructor_with_fields(
    text: &str,
    model: &SemanticModel,
    offset: usize,
) -> Option<(String, usize, String)> {
    let ty = enclosing_class(model, offset)?;
    let fields = instance_fields(ty);
    if fields.is_empty() {
        return None;
    }
    let field_types: Vec<String> = fields
        .iter()
        .map(|field| field.type_display.clone())
        .collect();
    let already_exists = ty.members.iter().any(|member| {
        member.kind == SymbolKind::Constructor
            && constructor_parameter_types(&member.detail) == field_types
    });
    if already_exists {
        return None;
    }
    let indent = type_indent(text, ty.name_start);
    let member_indent = format!("{indent}    ");
    let params = fields
        .iter()
        .map(|field| format!("{} {}", field.type_display, field.name))
        .collect::<Vec<_>>()
        .join(", ");
    let assignments = fields
        .iter()
        .map(|field| format!("{member_indent}    this.{} = {};", field.name, field.name))
        .collect::<Vec<_>>()
        .join("\n");
    let body = format!(
        "{member_indent}public {}({params}) {{\n{assignments}\n{member_indent}}}",
        ty.name
    );
    let (insert_offset, new_text) = insertion_offset(text, ty, &indent, &body)?;
    Some((ty.name.clone(), insert_offset, new_text))
}

/// Generates missing `toString`, `equals` and `hashCode` methods based on the
/// instance fields of the class at `offset`.
pub fn object_methods(
    text: &str,
    model: &SemanticModel,
    offset: usize,
) -> Option<(String, usize, String)> {
    let ty = enclosing_class(model, offset)?;
    let fields = instance_fields(ty);
    let has_method = |name: &str| {
        ty.members
            .iter()
            .any(|member| member.kind == SymbolKind::Method && member.name == name)
    };
    let indent = type_indent(text, ty.name_start);
    let member_indent = format!("{indent}    ");
    let mut blocks = Vec::new();
    if !has_method("toString") {
        let expression = if fields.is_empty() {
            format!("\"{}{{}}\"", ty.name)
        } else {
            // Build `"Name{field=" + field + ", other=" + other + "}"` directly.
            let value = |field: &crate::model::MemberType| {
                if field.type_display.ends_with("[]") {
                    format!("java.util.Arrays.toString({})", field.name)
                } else {
                    field.name.clone()
                }
            };
            let mut rendered = format!("\"{}{{{}=", ty.name, fields[0].name);
            rendered.push_str(&format!("\" + {} + \"", value(fields[0])));
            for field in &fields[1..] {
                rendered.push_str(&format!(", {}=\" + {} + \"", field.name, value(field)));
            }
            rendered.push_str("}\"");
            rendered
        };
        blocks.push(format!(
            "{member_indent}@Override\n{member_indent}public String toString() {{\n{member_indent}    return {expression};\n{member_indent}}}"
        ));
    }
    if !has_method("equals") {
        let comparisons: Vec<String> = fields
            .iter()
            .map(|field| equals_expression(&field.type_display, &field.name))
            .collect();
        let condition = if comparisons.is_empty() {
            format!("{member_indent}    return true;")
        } else {
            format!(
                "{member_indent}    return {};",
                comparisons.join(&format!("\n{member_indent}        && "))
            )
        };
        blocks.push(format!(
            "{member_indent}@Override\n{member_indent}public boolean equals(Object obj) {{\n{member_indent}    if (this == obj) {{\n{member_indent}        return true;\n{member_indent}    }}\n{member_indent}    if (!(obj instanceof {} other)) {{\n{member_indent}        return false;\n{member_indent}    }}\n{condition}\n{member_indent}}}",
            ty.name
        ));
    }
    if !has_method("hashCode") {
        let mut lines = vec![format!("{member_indent}    int result = 1;")];
        for field in &fields {
            lines.push(format!(
                "{member_indent}    result = 31 * result + {};",
                hash_expression(&field.type_display, &field.name)
            ));
        }
        lines.push(format!("{member_indent}    return result;"));
        blocks.push(format!(
            "{member_indent}@Override\n{member_indent}public int hashCode() {{\n{}\n{member_indent}}}",
            lines.join("\n")
        ));
    }
    if blocks.is_empty() {
        return None;
    }
    let body = blocks.join("\n\n");
    let (insert_offset, new_text) = insertion_offset(text, ty, &indent, &body)?;
    Some((ty.name.clone(), insert_offset, new_text))
}

fn equals_expression(type_display: &str, field: &str) -> String {
    match type_display {
        "float" => format!("Float.compare({field}, other.{field}) == 0"),
        "double" => format!("Double.compare({field}, other.{field}) == 0"),
        "byte" | "short" | "int" | "long" | "char" | "boolean" => {
            format!("{field} == other.{field}")
        }
        _ if type_display.ends_with("[]") => {
            format!("java.util.Arrays.equals({field}, other.{field})")
        }
        _ => format!("java.util.Objects.equals({field}, other.{field})"),
    }
}

fn hash_expression(type_display: &str, field: &str) -> String {
    match type_display {
        "boolean" => format!("Boolean.hashCode({field})"),
        "byte" => format!("Byte.hashCode({field})"),
        "short" => format!("Short.hashCode({field})"),
        "char" => format!("Character.hashCode({field})"),
        "int" => format!("Integer.hashCode({field})"),
        "long" => format!("Long.hashCode({field})"),
        "float" => format!("Float.hashCode({field})"),
        "double" => format!("Double.hashCode({field})"),
        _ if type_display.ends_with("[]") => format!("java.util.Arrays.hashCode({field})"),
        _ => format!("java.util.Objects.hashCode({field})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(source: &str) -> SemanticModel {
        SemanticModel::parse(source).expect("valid source")
    }

    #[test]
    fn generates_getters_and_setters_skipping_existing_and_final() {
        let source = "class Person {\n    private String name;\n    private final int id;\n    private boolean active;\n\n    public String getName() { return name; }\n}\n";
        let parsed = model(source);
        let offset = source.find("Person").unwrap();
        let (name, insert_offset, text) = getters_and_setters(source, &parsed, offset).unwrap();
        assert_eq!(name, "Person");
        assert_eq!(insert_offset, source.rfind('}').unwrap());
        assert!(!text.contains("public String getName()"), "{text}");
        assert!(text.contains("public void setName(String name)"), "{text}");
        assert!(text.contains("public int getId()"), "{text}");
        assert!(!text.contains("setId"), "{text}");
        assert!(text.contains("public boolean isActive()"), "{text}");
        assert!(
            text.contains("public void setActive(boolean active)"),
            "{text}"
        );
    }

    #[test]
    fn generates_constructor_and_skips_duplicate_signature() {
        let source = "class Point {\n    int x;\n    int y;\n}\n";
        let parsed = model(source);
        let offset = source.find("Point").unwrap();
        let (_, _, text) = constructor_with_fields(source, &parsed, offset).unwrap();
        assert!(text.contains("public Point(int x, int y)"), "{text}");
        assert!(text.contains("this.x = x;"), "{text}");
        assert!(text.contains("this.y = y;"), "{text}");

        let with_ctor = "class Point {\n    int x;\n    int y;\n    Point(int a, int b) {}\n}\n";
        let parsed = model(with_ctor);
        assert!(
            constructor_with_fields(with_ctor, &parsed, with_ctor.find("Point").unwrap()).is_none()
        );
    }

    #[test]
    fn generates_object_methods_only_when_missing() {
        let source = "class Item {\n    int id;\n    String name;\n    int[] scores;\n}\n";
        let parsed = model(source);
        let (name, _, text) =
            object_methods(source, &parsed, source.find("Item").unwrap()).unwrap();
        assert_eq!(name, "Item");
        assert!(text.contains("public String toString()"), "{text}");
        assert!(text.contains("public boolean equals(Object obj)"), "{text}");
        assert!(text.contains("id == other.id"), "{text}");
        assert!(
            text.contains("java.util.Objects.equals(name, other.name)"),
            "{text}"
        );
        assert!(
            text.contains("java.util.Arrays.equals(scores, other.scores)"),
            "{text}"
        );
        assert!(text.contains("public int hashCode()"), "{text}");
        assert!(text.contains("Integer.hashCode(id)"), "{text}");
        assert!(text.contains("java.util.Objects.hashCode(name)"), "{text}");
        assert!(text.contains("java.util.Arrays.hashCode(scores)"), "{text}");

        let partial =
            "class Item {\n    int id;\n    public String toString() { return \"\"; }\n}\n";
        let parsed = model(partial);
        let (_, _, text) = object_methods(partial, &parsed, partial.find("Item").unwrap()).unwrap();
        assert!(!text.contains("public String toString()"), "{text}");
        assert!(text.contains("public boolean equals(Object obj)"), "{text}");
        assert!(text.contains("public int hashCode()"), "{text}");
    }

    #[test]
    fn no_generation_for_non_class_or_empty_class() {
        let source = "interface Marker {\n    String name();\n}\nclass Empty {}\n";
        let parsed = model(source);
        assert!(getters_and_setters(source, &parsed, source.find("Marker").unwrap()).is_none());
        assert!(constructor_with_fields(source, &parsed, source.find("Empty").unwrap()).is_none());
    }
}
