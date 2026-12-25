//! Extraction of Javadoc comments for hover documentation. Comments are found
//! with a small scanner that understands Java strings, chars and text blocks.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocComment {
    pub span_start: usize,
    pub span_end: usize,
    pub markdown: String,
}

pub fn scan_javadocs(text: &str) -> Vec<DocComment> {
    if !text.contains("/**") && !text.contains("///") {
        return Vec::new();
    }
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut docs = Vec::new();
    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        if b == b'"' {
            if i + 2 < len && bytes[i + 1] == b'"' && bytes[i + 2] == b'"' {
                i += 3;
                while i < len {
                    if bytes[i] == b'\\' {
                        i = (i + 2).min(len);
                        continue;
                    }
                    if i + 2 < len
                        && bytes[i] == b'"'
                        && bytes[i + 1] == b'"'
                        && bytes[i + 2] == b'"'
                    {
                        i += 3;
                        break;
                    }
                    i += 1;
                }
            } else {
                i += 1;
                while i < len {
                    if bytes[i] == b'\\' {
                        i = (i + 2).min(len);
                        continue;
                    }
                    if bytes[i] == b'"' {
                        i += 1;
                        break;
                    }
                    if bytes[i] == b'\n' || bytes[i] == b'\r' {
                        break;
                    }
                    i += 1;
                }
            }
            continue;
        }
        if b == b'\'' {
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                    continue;
                }
                if bytes[i] == b'\'' {
                    i += 1;
                    break;
                }
                if bytes[i] == b'\n' || bytes[i] == b'\r' {
                    break;
                }
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < len {
            if bytes[i + 1] == b'/' {
                let start = i;
                let line_start = text[..start].rfind('\n').map_or(0, |pos| pos + 1);
                let prefix = &text[line_start..start];
                if prefix.trim().is_empty() && bytes.get(i + 2) == Some(&b'/') {
                    // Consecutive `///` Markdown documentation lines.
                    let mut end = i;
                    let mut lines: Vec<String> = Vec::new();
                    while end < len {
                        let line_end = text[end..].find('\n').map_or(len, |pos| end + pos);
                        let line = &text[end..line_end];
                        let trimmed = line.trim_start();
                        if let Some(rest) = trimmed.strip_prefix("///") {
                            lines.push(rest.strip_prefix(' ').unwrap_or(rest).to_owned());
                        } else {
                            break;
                        }
                        end = if line_end < len { line_end + 1 } else { len };
                        if end >= len || !text[end..].trim_start().starts_with("///") {
                            break;
                        }
                    }
                    let markdown = lines.join("\n").trim().to_owned();
                    docs.push(DocComment {
                        span_start: start,
                        span_end: end.saturating_sub(1).max(start),
                        markdown,
                    });
                    i = end;
                    continue;
                }
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if bytes[i + 1] == b'*' {
                let start = i;
                let is_doc = bytes.get(i + 2) == Some(&b'*') && bytes.get(i + 3) != Some(&b'/');
                i += 2;
                let mut closed = false;
                while i + 1 < len {
                    if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        i += 2;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    i = len;
                }
                if is_doc {
                    let raw = &text[start..i];
                    let markdown = clean_block_doc(raw);
                    docs.push(DocComment {
                        span_start: start,
                        span_end: i,
                        markdown,
                    });
                }
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        i += ch.len_utf8();
    }
    docs
}

/// Renders raw Javadoc prose with inline `{@...}` tags and block `@tag`
/// sections as Markdown suitable for LSP hover.
pub fn render_markdown(raw: &str) -> String {
    let inline = render_inline_tags(raw);
    let normalized = inline.replace("\r\n", "\n").replace('\r', "\n");
    let mut body: Vec<String> = Vec::new();
    let mut blocks: Vec<(String, Vec<String>)> = Vec::new();
    let mut current: Option<usize> = None;
    for line in normalized.lines() {
        let trimmed = line.trim_start();
        let tag = trimmed.strip_prefix('@').and_then(|rest| {
            let name_len = rest
                .chars()
                .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
                .map(char::len_utf8)
                .sum::<usize>();
            (name_len > 0).then(|| {
                let name = rest[..name_len].to_ascii_lowercase();
                let content = rest[name_len..].trim_start().to_owned();
                (name, content)
            })
        });
        if let Some((name, content)) = tag {
            let index = blocks.len();
            blocks.push((name, vec![content]));
            current = Some(index);
        } else if let Some(index) = current {
            let content = line.trim();
            if !content.is_empty() {
                blocks[index].1.push(content.to_owned());
            } else if !blocks[index].1.last().is_some_and(|last| last.is_empty()) {
                blocks[index].1.push(String::new());
            }
        } else {
            body.push(line.trim_end().to_owned());
        }
    }
    let body_text = cleanup_html(&body.join("\n")).trim().to_owned();
    let mut sections: Vec<String> = Vec::new();
    if !body_text.is_empty() {
        sections.push(body_text);
    }
    let mut index = 0usize;
    while index < blocks.len() {
        let tag = blocks[index].0.as_str();
        match tag {
            "param" => {
                let mut rendered = String::from("**Parameters:**");
                while index < blocks.len() && blocks[index].0 == "param" {
                    let description = blocks[index].1.join("\n");
                    let description = description.trim();
                    let (name, rest) = split_first_word(description);
                    if name.is_empty() {
                        rendered.push_str("\n- ");
                    } else if rest.is_empty() {
                        rendered.push_str(&format!("\n- `{name}`"));
                    } else {
                        rendered.push_str(&format!("\n- `{name}` — {}", rest.trim()));
                    }
                    index += 1;
                }
                sections.push(rendered);
            }
            "throws" | "exception" => {
                let mut rendered = String::from("**Throws:**");
                while index < blocks.len()
                    && matches!(blocks[index].0.as_str(), "throws" | "exception")
                {
                    let description = blocks[index].1.join("\n");
                    let description = description.trim();
                    let (name, rest) = split_first_word(description);
                    if name.is_empty() {
                        rendered.push_str("\n- ");
                    } else if rest.is_empty() {
                        rendered.push_str(&format!("\n- `{name}`"));
                    } else {
                        rendered.push_str(&format!("\n- `{name}` — {}", rest.trim()));
                    }
                    index += 1;
                }
                sections.push(rendered);
            }
            _ => {
                let content = blocks[index].1.join("\n");
                let content = content.trim();
                let label = match tag {
                    "return" | "returns" => "Returns",
                    "see" | "seealso" => "See also",
                    "since" => "Since",
                    "deprecated" => "Deprecated",
                    "author" => "Author",
                    "version" => "Version",
                    "serial" => "Serialized Form",
                    "serialfield" => "Serialized Fields",
                    "serialdata" => "Serialized Data",
                    "uses" => "Uses",
                    "provides" => "Provides",
                    "hidden" => "Hidden",
                    "apinote" => "API Note",
                    "implspec" => "Implementation Requirements",
                    "implnote" => "Implementation Note",
                    other => {
                        let mut chars = other.chars();
                        let first = chars.next().map(|ch| ch.to_ascii_uppercase());
                        // The label borrows from a temporary when capitalizing;
                        // render directly below instead.
                        if content.is_empty() {
                            let label = first
                                .map(|first| first.to_string() + chars.as_str())
                                .unwrap_or_default();
                            sections.push(format!("**{label}:**"));
                        } else {
                            let label = first
                                .map(|first| first.to_string() + chars.as_str())
                                .unwrap_or_default();
                            sections.push(format!("**{label}:** {content}"));
                        }
                        index += 1;
                        continue;
                    }
                };
                if content.is_empty() {
                    sections.push(format!("**{label}:**"));
                } else {
                    sections.push(format!("**{label}:** {content}"));
                }
                index += 1;
            }
        }
    }
    cleanup_html(&sections.join("\n\n")).trim().to_owned()
}

fn split_first_word(text: &str) -> (&str, &str) {
    let trimmed = text.trim();
    match trimmed.find(char::is_whitespace) {
        Some(index) => (&trimmed[..index], trimmed[index..].trim()),
        None => (trimmed, ""),
    }
}

fn render_inline_tags(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut cursor = 0usize;
    while let Some(offset) = text[cursor..].find("{@") {
        let start = cursor + offset;
        result.push_str(&text[cursor..start]);
        let after = start + 2;
        let tag_end = text[after..]
            .find(|ch: char| ch.is_whitespace() || ch == '}')
            .map_or(text.len(), |index| after + index);
        if tag_end >= text.len() {
            result.push_str(&text[start..]);
            cursor = text.len();
            break;
        }
        let tag = text[after..tag_end].to_ascii_lowercase();
        // Find the matching closing brace, allowing nested braces in code.
        let mut depth = 1usize;
        let mut close = None;
        let mut index = tag_end;
        while index < text.len() {
            let ch = text[index..].chars().next().unwrap();
            if ch == '{' {
                depth += 1;
            } else if ch == '}' {
                depth -= 1;
                if depth == 0 {
                    close = Some(index);
                    break;
                }
            }
            index += ch.len_utf8();
        }
        let Some(close) = close else {
            result.push_str(&text[start..]);
            cursor = text.len();
            break;
        };
        let content = text[tag_end..close].trim();
        let rendered = match tag.as_str() {
            "link" | "linkplain" => {
                let (reference, label) = split_first_word(content);
                let label = if label.is_empty() { reference } else { label };
                if reference.is_empty() {
                    String::new()
                } else {
                    format!("[{}]({})", escape_link_text(label), reference)
                }
            }
            "code" => inline_code(content),
            "literal" => escape_markdown(content),
            "value" => inline_code(if content.is_empty() { "value" } else { content }),
            "systemproperty" => inline_code(content),
            "summary" | "index" => content.to_owned(),
            "snippet" => inline_code(content),
            "inheritdoc" => String::new(),
            "since" => {
                if content.is_empty() {
                    String::new()
                } else {
                    format!("Since {content}")
                }
            }
            _ => content.to_owned(),
        };
        result.push_str(&rendered);
        cursor = close + 1;
    }
    if cursor < text.len() {
        result.push_str(&text[cursor..]);
    }
    result
}

fn inline_code(text: &str) -> String {
    let text = text.replace('\n', " ");
    let mut longest = 0usize;
    let mut run = 0usize;
    for ch in text.chars() {
        if ch == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    let ticks = "`".repeat(longest + 1);
    if text.starts_with('`') || text.ends_with('`') {
        format!("{ticks} {text} {ticks}")
    } else {
        format!("{ticks}{text}{ticks}")
    }
}

fn escape_link_text(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('[', "\\[")
        .replace(']', "\\]")
}

fn escape_markdown(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(
            ch,
            '\\' | '`' | '*' | '_' | '{' | '}' | '[' | ']' | '<' | '>' | '#'
        ) {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

fn cleanup_html(text: &str) -> String {
    let mut result = text.to_owned();
    for (from, to) in [
        ("<br>", "\n"),
        ("<br/>", "\n"),
        ("<br />", "\n"),
        ("</p>", "\n\n"),
        ("<p>", "\n\n"),
        ("<p/>", "\n\n"),
        ("<li>", "\n- "),
        ("</li>", ""),
        ("</ul>", ""),
        ("</ol>", ""),
        ("<ul>", ""),
        ("<ol>", ""),
        ("<b>", "**"),
        ("</b>", "**"),
        ("<strong>", "**"),
        ("</strong>", "**"),
        ("<i>", "*"),
        ("</i>", "*"),
        ("<em>", "*"),
        ("</em>", "*"),
        ("<code>", "`"),
        ("</code>", "`"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&amp;", "&"),
        ("&quot;", "\""),
        ("&nbsp;", " "),
    ] {
        result = result.replace(from, to);
    }
    result
}

fn clean_block_doc(raw: &str) -> String {
    let inner = raw
        .strip_prefix("/**")
        .unwrap_or(raw)
        .strip_suffix("*/")
        .unwrap_or(raw);
    let mut lines = Vec::new();
    for line in inner.lines() {
        let trimmed = line.trim_start();
        let content = if let Some(rest) = trimmed.strip_prefix('*') {
            rest.strip_prefix(' ').unwrap_or(rest)
        } else {
            trimmed
        };
        lines.push(content.trim_end().to_owned());
    }
    while lines.first().is_some_and(|line| line.is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    lines.join("\n").trim().to_owned()
}

/// Finds the Javadoc immediately preceding a declaration name.
pub fn doc_for_declaration(
    docs: &[DocComment],
    text: &str,
    name_start: usize,
) -> Option<DocComment> {
    let name_start = name_start.min(text.len());
    for doc in docs.iter().rev() {
        if doc.span_end > name_start {
            continue;
        }
        let gap = &text[doc.span_end..name_start];
        if gap.contains(';') || gap.contains('{') || gap.contains('}') {
            return None;
        }
        if gap.matches("/**").count() > 0 || gap.contains("*/") {
            return None;
        }
        if doc.markdown.is_empty() {
            return None;
        }
        return Some(doc.clone());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_block_and_line_javadocs() {
        let text = r#"
/** Main class.
 *  <p>Handles things.
 */
public class Main {
    /**
     * Greets the user.
     * @param name user name
     */
    void greet(String name) {
        String s = "/** not a doc */";
    }

    /// Markdown doc line
    /// second line
    int value;
}
"#;
        let docs = scan_javadocs(text);
        assert_eq!(docs.len(), 3, "{docs:?}");
        assert!(docs[0].markdown.contains("Main class."));
        assert!(docs[0].markdown.contains("Handles things."));
        assert!(docs[1].markdown.contains("Greets the user."));
        assert!(docs[1].markdown.contains("@param name user name"));
        assert!(!docs.iter().any(|doc| doc.markdown.contains("not a doc")));
        assert_eq!(docs[2].markdown, "Markdown doc line\nsecond line");
    }

    #[test]
    fn associates_doc_with_declaration() {
        let text = "/** Class doc */\n@Deprecated\npublic class A {\n    /** Field doc */\n    private int x;\n}\n";
        let docs = scan_javadocs(text);
        let field_pos = text.find("x;").unwrap();
        let class_pos = text.find("A {").unwrap();
        assert_eq!(
            doc_for_declaration(&docs, text, class_pos)
                .unwrap()
                .markdown,
            "Class doc"
        );
        assert_eq!(
            doc_for_declaration(&docs, text, field_pos)
                .unwrap()
                .markdown,
            "Field doc"
        );
        let after_semicolon = text.find('}').unwrap();
        assert!(doc_for_declaration(&docs, text, after_semicolon).is_none());
    }

    #[test]
    fn ignores_doc_markers_in_strings_and_text_blocks() {
        let text = "class T {\n  String s = \"\"\"\n/** fake */\n\"\"\";\n  char c = '\"';\n  /** real */\n  int n;\n}\n";
        let docs = scan_javadocs(text);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].markdown, "real");
        assert!(!text[..docs[0].span_start].contains("real"));
    }

    #[test]
    fn handles_unterminated_doc_comment() {
        let text = "/** unfinished\n * text";
        let docs = scan_javadocs(text);
        assert_eq!(docs.len(), 1);
        assert!(docs[0].markdown.contains("unfinished"));
    }

    #[test]
    fn renders_inline_and_block_tags_as_markdown() {
        let raw = "Computes {@link Owner}s and {@linkplain Other label}.\nUses {@code list.size()} and {@literal <T>}.\n@param <T> element type\n@param name user name\n@return answer value\n@throws java.io.IOException when broken\n@since 1.0";
        let markdown = render_markdown(raw);
        assert!(!markdown.contains("{@"), "{markdown}");
        assert!(!markdown.contains("@param"), "{markdown}");
        assert!(!markdown.contains("@return"), "{markdown}");
        assert!(!markdown.contains("@throws"), "{markdown}");
        assert!(!markdown.contains("@since"), "{markdown}");
        assert!(markdown.contains("[Owner](Owner)s"), "{markdown}");
        assert!(markdown.contains("[label](Other)"), "{markdown}");
        assert!(markdown.contains("`list.size()`"), "{markdown}");
        assert!(markdown.contains("\\<T\\>"), "{markdown}");
        assert!(markdown.contains("**Parameters:**"), "{markdown}");
        assert!(markdown.contains("- `<T>` — element type"), "{markdown}");
        assert!(markdown.contains("- `name` — user name"), "{markdown}");
        assert!(markdown.contains("**Returns:** answer value"), "{markdown}");
        assert!(markdown.contains("**Throws:**"), "{markdown}");
        assert!(
            markdown.contains("- `java.io.IOException` — when broken"),
            "{markdown}"
        );
        assert!(markdown.contains("**Since:** 1.0"), "{markdown}");
    }
}
