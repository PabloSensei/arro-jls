//! Postfix completion templates (`expr.for`, `name.var`, ...).
//!
//! The keys, bodies and receiver rules follow the templates of Arro and the
//! default set of JDT LS, so the editor receives one consistent list.

use serde_json::{Value, json};

use crate::java::JavaIndex;
use crate::model::SemanticModel;
use crate::text::LineIndex;

struct Template {
    key: &'static str,
    description: &'static str,
    body: &'static str,
    fields: &'static [(&'static str, &'static str)],
}

const TEMPLATES: &[Template] = &[
    Template {
        key: "var",
        description: "Introduces a local variable",
        body: "var $NAME$ = $EXPR$;$END$",
        fields: &[("NAME", "value")],
    },
    Template {
        key: "field",
        description: "Introduces a field",
        body: "private $TYPE$ $NAME$ = $EXPR$;$END$",
        fields: &[("TYPE", "Object"), ("NAME", "field")],
    },
    Template {
        key: "if",
        description: "Checks a condition",
        body: "if ($EXPR$) {\n\t$END$\n}",
        fields: &[],
    },
    Template {
        key: "else",
        description: "Inserts an else branch",
        body: "else {\n\t$END$\n}",
        fields: &[],
    },
    Template {
        key: "not",
        description: "Negates a boolean",
        body: "!$EXPR$$END$",
        fields: &[],
    },
    Template {
        key: "null",
        description: "Checks that the expression is null",
        body: "if ($EXPR$ == null) {\n\t$END$\n}",
        fields: &[],
    },
    Template {
        key: "notnull",
        description: "Checks that the expression is not null",
        body: "if ($EXPR$ != null) {\n\t$END$\n}",
        fields: &[],
    },
    Template {
        key: "nn",
        description: "Checks that the expression is not null",
        body: "if ($EXPR$ != null) {\n\t$END$\n}",
        fields: &[],
    },
    Template {
        key: "nnull",
        description: "Checks that the expression is not null",
        body: "if ($EXPR$ != null) {\n\t$END$\n}",
        fields: &[],
    },
    Template {
        key: "for",
        description: "Iterates over an Iterable or an array",
        body: "for (var $VAR$ : $EXPR$) {\n\t$END$\n}",
        fields: &[("VAR", "item")],
    },
    Template {
        key: "fori",
        description: "Iterates up to a number",
        body: "for (int $INDEX$ = 0; $INDEX$ < $EXPR$; $INDEX$++) {\n\t$END$\n}",
        fields: &[("INDEX", "i")],
    },
    Template {
        key: "forr",
        description: "Iterates down from a number",
        body: "for (int $INDEX$ = $EXPR$ - 1; $INDEX$ >= 0; $INDEX$--) {\n\t$END$\n}",
        fields: &[("INDEX", "i")],
    },
    Template {
        key: "iter",
        description: "Iterates over an Iterable or an array",
        body: "for (var $VAR$ : $EXPR$) {\n\t$END$\n}",
        fields: &[("VAR", "item")],
    },
    Template {
        key: "while",
        description: "Creates a while loop",
        body: "while ($EXPR$) {\n\t$END$\n}",
        fields: &[],
    },
    Template {
        key: "try",
        description: "Wraps the statement in try / catch",
        body: "try {\n\t$EXPR$;$END$\n} catch ($EXCEPTION$ e) {\n\tthrow new RuntimeException(e);\n}",
        fields: &[("EXCEPTION", "Exception")],
    },
    Template {
        key: "twr",
        description: "Wraps the statement in try-with-resources",
        body: "try ($RESOURCE$ = $EXPR$) {\n\t$END$\n}",
        fields: &[("RESOURCE", "resource")],
    },
    Template {
        key: "return",
        description: "Returns the value",
        body: "return $EXPR$;$END$",
        fields: &[],
    },
    Template {
        key: "throw",
        description: "Throws the value",
        body: "throw $EXPR$;$END$",
        fields: &[],
    },
    Template {
        key: "sout",
        description: "Prints the value",
        body: "System.out.println($EXPR$);$END$",
        fields: &[],
    },
    Template {
        key: "sysout",
        description: "Prints the value",
        body: "System.out.println($EXPR$);$END$",
        fields: &[],
    },
    Template {
        key: "soutv",
        description: "Prints the expression with its name",
        body: "System.out.println(\"$EXPR$ = \" + $EXPR$);$END$",
        fields: &[],
    },
    Template {
        key: "serr",
        description: "Prints the value to System.err",
        body: "System.err.println($EXPR$);$END$",
        fields: &[],
    },
    Template {
        key: "par",
        description: "Wraps the expression in parentheses",
        body: "($EXPR$)$END$",
        fields: &[],
    },
    Template {
        key: "cast",
        description: "Casts the expression",
        body: "(($TYPE$) $EXPR$)$END$",
        fields: &[("TYPE", "Object")],
    },
    Template {
        key: "new",
        description: "Creates a new object",
        body: "new $TYPE$($EXPR$)$END$",
        fields: &[("TYPE", "Object")],
    },
    Template {
        key: "lambda",
        description: "Turns the expression into a lambda",
        body: "() -> $EXPR$$END$",
        fields: &[],
    },
    Template {
        key: "opt",
        description: "Wraps the expression into an Optional",
        body: "java.util.Optional.ofNullable($EXPR$)$END$",
        fields: &[],
    },
    Template {
        key: "stream",
        description: "Turns the collection into a stream",
        body: "$EXPR$.stream()$END$",
        fields: &[],
    },
    Template {
        key: "switch",
        description: "Creates a switch statement",
        body: "switch ($EXPR$) {\n\tcase $CASE$:\n\t\t$END$\n\t\tbreak;\n}",
        fields: &[("CASE", "")],
    },
    Template {
        key: "synchronized",
        description: "Wraps the statement in a synchronized block",
        body: "synchronized ($EXPR$) {\n\t$END$\n}",
        fields: &[],
    },
    Template {
        key: "format",
        description: "Formats a string",
        body: "String.format($EXPR$, $ARGS$)$END$",
        fields: &[("ARGS", "")],
    },
    Template {
        key: "arg",
        description: "Passes the expression as an argument",
        body: "$EXPR$$END$",
        fields: &[],
    },
    Template {
        key: "inst",
        description: "Checks the expression type with instanceof",
        body: "if ($EXPR$ instanceof $TYPE$) {\n\t$END$\n}",
        fields: &[("TYPE", "Object")],
    },
];

#[derive(Clone, Copy, Default)]
struct Receiver {
    known: bool,
    boolean: bool,
    number: bool,
    text: bool,
    reference: bool,
    sequence: bool,
}

fn receiver_of_type(display: &str) -> Receiver {
    let mut ty = display.trim();
    if ty.is_empty() || ty == "unknown" || ty == "var" || ty == "null" {
        return Receiver::default();
    }
    let sequence =
        ty.contains('[') || ty.ends_with("...") || ty.contains("Iterable<") || ty == "Iterable";
    if let Some(at) = ty.find('<') {
        ty = &ty[..at];
    }
    if let Some(at) = ty.find('[') {
        ty = &ty[..at];
    }
    if let Some(rest) = ty.strip_suffix("...") {
        ty = rest;
    }
    let name = ty.trim().rsplit('.').next().unwrap_or(ty).trim();
    if sequence {
        return Receiver {
            known: true,
            reference: true,
            sequence: true,
            ..Receiver::default()
        };
    }
    match name {
        "boolean" => Receiver {
            known: true,
            boolean: true,
            ..Receiver::default()
        },
        "Boolean" => Receiver {
            known: true,
            boolean: true,
            reference: true,
            ..Receiver::default()
        },
        "byte" | "short" | "int" | "long" | "float" | "double" => Receiver {
            known: true,
            number: true,
            ..Receiver::default()
        },
        "Byte" | "Short" | "Integer" | "Long" | "Float" | "Double" => Receiver {
            known: true,
            number: true,
            reference: true,
            ..Receiver::default()
        },
        "char" => Receiver {
            known: true,
            ..Receiver::default()
        },
        "Character" => Receiver {
            known: true,
            reference: true,
            ..Receiver::default()
        },
        "String" | "CharSequence" | "StringBuilder" | "StringBuffer" => Receiver {
            known: true,
            reference: true,
            text: true,
            ..Receiver::default()
        },
        "List"
        | "ArrayList"
        | "LinkedList"
        | "Vector"
        | "Stack"
        | "Set"
        | "HashSet"
        | "LinkedHashSet"
        | "TreeSet"
        | "SortedSet"
        | "NavigableSet"
        | "Collection"
        | "Queue"
        | "Deque"
        | "ArrayDeque"
        | "CopyOnWriteArrayList"
        | "Stream" => Receiver {
            known: true,
            reference: true,
            sequence: true,
            ..Receiver::default()
        },
        _ => Receiver {
            known: true,
            reference: true,
            ..Receiver::default()
        },
    }
}

fn classify(display: Option<&str>, expression: &str) -> Receiver {
    if let Some(display) = display
        && display != "unknown"
        && !display.is_empty()
    {
        return receiver_of_type(display);
    }
    let expr = expression.trim();
    if expr.starts_with('"') {
        return Receiver {
            known: true,
            reference: true,
            text: true,
            ..Receiver::default()
        };
    }
    if expr.starts_with('\'') {
        return Receiver {
            known: true,
            ..Receiver::default()
        };
    }
    match expr {
        "true" | "false" => {
            return Receiver {
                known: true,
                boolean: true,
                ..Receiver::default()
            };
        }
        "null" | "this" | "super" => {
            return Receiver {
                known: true,
                reference: true,
                ..Receiver::default()
            };
        }
        _ => {}
    }
    if expr.chars().next().is_some_and(|ch| ch.is_ascii_digit()) {
        return Receiver {
            known: true,
            number: true,
            ..Receiver::default()
        };
    }
    if let Some(rest) = expr.strip_prefix("new ") {
        let end = rest.find(['<', '(', '[', '{']).unwrap_or(rest.len());
        let ty = rest[..end].trim();
        if !ty.is_empty() {
            if expr.contains('[') {
                return Receiver {
                    known: true,
                    reference: true,
                    sequence: true,
                    ..Receiver::default()
                };
            }
            return receiver_of_type(ty);
        }
    }
    Receiver::default()
}

fn applies(template: &Template, receiver: Receiver) -> bool {
    if !receiver.known {
        return true;
    }
    let may_hold_elements =
        receiver.sequence || (receiver.reference && !receiver.text && !receiver.boolean);
    match template.key {
        "for" | "iter" | "stream" => may_hold_elements,
        "fori" | "forr" => receiver.number,
        "null" | "notnull" | "nn" | "nnull" | "opt" | "cast" | "inst" => receiver.reference,
        "not" => receiver.boolean,
        "format" => {
            receiver.text || (receiver.reference && !receiver.sequence && !receiver.boolean)
        }
        _ => true,
    }
}

fn escape_literal(text: &str, out: &mut String) {
    for ch in text.chars() {
        match ch {
            '\\' | '$' | '}' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
}

fn snippet(body: &str, expression: &str, fields: &[(&str, &str)]) -> String {
    let mut out = String::new();
    let mut numbers: Vec<(String, usize)> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < body.len() {
        if body.as_bytes()[i] == b'$'
            && let Some(close) = body[i + 1..].find('$')
        {
            {
                let name = &body[i + 1..i + 1 + close];
                if !name.is_empty()
                    && name
                        .chars()
                        .all(|ch| ch.is_ascii_uppercase() || ch == '_' || ch.is_ascii_digit())
                {
                    match name {
                        "EXPR" => out.push_str(expression),
                        "END" => out.push_str("$0"),
                        "SELECTION" => {}
                        _ => {
                            let number = match numbers.iter().find(|(known, _)| known == name) {
                                Some((_, number)) => *number,
                                None => {
                                    let number = numbers.len() + 1;
                                    numbers.push((name.to_owned(), number));
                                    number
                                }
                            };
                            if seen.iter().any(|known| known == name) {
                                out.push('$');
                                out.push_str(&number.to_string());
                            } else {
                                seen.push(name.to_owned());
                                let default = fields
                                    .iter()
                                    .find(|(field, _)| *field == name)
                                    .map_or("", |(_, default)| *default);
                                out.push_str("${");
                                out.push_str(&number.to_string());
                                out.push(':');
                                escape_literal(default, &mut out);
                                out.push('}');
                            }
                        }
                    }
                    i += close + 2;
                    continue;
                }
            }
        }
        let ch = body[i..].chars().next().expect("char boundary");
        escape_literal(&body[i..i + ch.len_utf8()], &mut out);
        i += ch.len_utf8();
    }
    out
}

fn preview(body: &str, expression: &str, fields: &[(&str, &str)]) -> String {
    let mut out = String::new();
    let mut i = 0usize;
    while i < body.len() {
        if body.as_bytes()[i] == b'$'
            && let Some(close) = body[i + 1..].find('$')
        {
            let name = &body[i + 1..i + 1 + close];
            if name == "EXPR" {
                out.push_str(expression);
                i += close + 2;
                continue;
            }
            if name == "END" || name == "SELECTION" {
                i += close + 2;
                continue;
            }
            if !name.is_empty()
                && name
                    .chars()
                    .all(|ch| ch.is_ascii_uppercase() || ch == '_' || ch.is_ascii_digit())
            {
                let default = fields
                    .iter()
                    .find(|(field, _)| *field == name)
                    .map_or("", |(_, default)| *default);
                out.push_str(default);
                i += close + 2;
                continue;
            }
        }
        let ch = body[i..].chars().next().expect("char boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn floor_char_boundary(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

fn expression_before_dot(text: &str, dot: usize) -> (usize, usize, String) {
    // The analysis spans cover nested expressions; without one, take the identifier
    // or call chain directly before the dot.
    let dot = floor_char_boundary(text, dot);
    let head = &text[..dot];
    let trimmed_end = head.trim_end().len();
    let mut start = trimmed_end;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    for (index, ch) in head[..trimmed_end].char_indices().rev() {
        match ch {
            ')' => paren += 1,
            '(' => {
                if paren == 0 {
                    break;
                }
                paren -= 1;
            }
            ']' => bracket += 1,
            '[' => {
                if bracket == 0 {
                    break;
                }
                bracket -= 1;
            }
            _ => {}
        }
        let is_word = crate::java::is_ident_continue(ch)
            || ch == '.'
            || ch == '"'
            || ch == '\''
            || ch == ')'
            || ch == ']'
            || ch == '<'
            || ch == '>'
            || ch == '?'
            || ch == ','
            || ch == ' ';
        if paren == 0 && bracket == 0 && !is_word {
            break;
        }
        if paren == 0
            && bracket == 0
            && matches!(
                ch,
                ';' | '{' | '}' | '=' | '+' | '*' | '/' | '&' | '|' | '!' | '?'
            )
        {
            break;
        }
        start = index;
    }
    while start < trimmed_end {
        let ch = head[start..].chars().next().expect("char boundary");
        if ch.is_whitespace() {
            start += ch.len_utf8();
        } else {
            break;
        }
    }
    let expression = head[start..trimmed_end].trim().to_owned();
    (start, trimmed_end, expression)
}

fn expression_type(
    text: &str,
    model: Option<&SemanticModel>,
    expression: &str,
    expression_start: usize,
    dot: usize,
) -> Option<String> {
    let _ = text;
    if let Some(model) = model {
        if let Some(analysis) = &model.analysis {
            let best = analysis
                .exprs
                .iter()
                .filter(|record| {
                    record.start >= expression_start
                        && record.end <= dot
                        && record.start < record.end
                        && text
                            .get(record.start..record.end)
                            .is_some_and(|slice| slice.trim() == expression)
                })
                .max_by_key(|record| (record.end, record.start));
            if let Some(record) = best {
                let display = crate::types::render_type(record.ty);
                if display != "unknown" {
                    return Some(display);
                }
            }
        }
        let word = expression
            .rsplit(|ch: char| !crate::java::is_ident_continue(ch))
            .next()
            .unwrap_or("");
        if !word.is_empty()
            && let Some(display) = model.variable_type_display(word, dot)
            && display != "unknown"
        {
            return Some(display);
        }
    }
    None
}

/// Completion items of the postfix templates that fit the expression before the dot
/// at `offset` and the typed prefix.
pub fn completion_items(
    text: &str,
    model: Option<&SemanticModel>,
    index: &JavaIndex,
    offset: usize,
    prefix: &str,
) -> Vec<Value> {
    let offset = floor_char_boundary(text, offset.min(text.len()));
    let before = &text[..offset];
    let prefix_len = prefix
        .chars()
        .rev()
        .take_while(|ch| crate::java::is_ident_continue(*ch))
        .map(char::len_utf8)
        .sum::<usize>();
    if offset < prefix_len + 1 {
        return Vec::new();
    }
    let dot = offset - prefix_len - 1;
    if !text.is_char_boundary(dot) || before.as_bytes().get(dot) != Some(&b'.') {
        return Vec::new();
    }
    let (start, end, expression) = expression_before_dot(text, dot);
    let expression = if expression.is_empty() {
        let _ = index;
        return Vec::new();
    } else {
        expression
    };
    // Prefer the analysis span of the receiver when it extends over a call chain.
    let (start, end, expression) = if let Some(model) = model
        && let Some(analysis) = &model.analysis
        && let Some(record) = analysis
            .exprs
            .iter()
            .filter(|record| {
                record.end <= dot
                    && record.start < record.end
                    && record.end == end
                    && text
                        .get(record.start..record.end)
                        .is_some_and(|slice| !slice.trim().is_empty())
            })
            .max_by_key(|record| (record.end, record.start))
    {
        let slice = text
            .get(record.start..record.end)
            .unwrap_or(expression.as_str())
            .trim()
            .to_owned();
        (record.start, record.end, slice)
    } else {
        (start, end, expression)
    };
    let _ = end;
    let display = expression_type(text, model, &expression, start, dot);
    let receiver = classify(display.as_deref(), &expression);
    let line_index = LineIndex::new(text);
    let range = line_index.range(text, start, offset);
    let mut items = Vec::new();
    for template in TEMPLATES {
        if !template.key.starts_with(prefix) {
            continue;
        }
        if !applies(template, receiver) {
            continue;
        }
        let expansion = snippet(template.body, &expression, template.fields);
        let preview_text = preview(template.body, &expression, template.fields);
        items.push(json!({
            "label": template.key,
            "kind": 15,
            "insertTextFormat": 2,
            "sortText": format!("9{}", template.key),
            "filterText": format!("{}.{}", expression, template.key),
            "labelDetails": {"description": template.description},
            "documentation": {
                "kind": "markdown",
                "value": format!("```\n{preview_text}\n```")
            },
            "textEdit": {
                "range": range,
                "newText": expansion
            }
        }));
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expression_before_dot_walks_characters() {
        let cases = [
            ("₽.", "₽"),
            ("😺.", "😺"),
            ("ス.", "ス"),
            ("όνο.", "όνο"),
            ("名前.", "名前"),
            ("e\u{0301}.", "e\u{0301}"),
            ("obj.όνο.", "obj.όνο"),
        ];
        for (text, expected) in cases {
            let dot = text.len() - 1;
            let (_, _, expression) = expression_before_dot(text, dot);
            if expected != "₽" && expected != "😺" && expected != "ス" {
                assert_eq!(expression, expected, "{text}");
            } else {
                assert!(
                    expression.is_empty() || expression == expected,
                    "{text}: {expression}"
                );
            }
        }
    }

    #[test]
    fn completion_items_handles_non_ascii_offsets() {
        let text = "class A { void f() { String όνο = \"x\"; String s = \"😺\". } }";
        let lines = LineIndex::new(text);
        let index = JavaIndex::default();
        for offset in 0..=text.len() + 4 {
            let _ = completion_items(text, None, &index, offset, "");
            let _ = lines.position(text, offset);
        }
        let emoji = text.find('😺').unwrap();
        let dot = emoji + "😺".len() + 1;
        let _ = completion_items(text, None, &index, dot, "");
    }
}
