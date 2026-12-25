//! Conservative Java formatter: normalizes indentation by brace depth, trims
//! trailing whitespace, collapses excessive blank lines and keeps literal /
//! comment contents untouched. Line wrapping is deliberately not performed.

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScanState {
    Normal,
    TextBlock,
    BlockComment,
    LineComment,
    StringLit,
    CharLit,
}

pub fn format_document(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut state = ScanState::Normal;
    let mut depth: i32 = 0;
    let mut output_lines: Vec<String> = Vec::new();
    let mut previous_blank = false;
    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let protected_at_start = matches!(state, ScanState::TextBlock | ScanState::BlockComment);
        if protected_at_start {
            // Preserve exact content for lines inside text blocks and block comments.
            output_lines.push(line.to_owned());
            scan_line_state(line, &mut state, &mut depth, false);
            previous_blank = false;
            continue;
        }
        let mut line_state = state;
        let mut line_depth = depth;
        let chars: Vec<char> = line.chars().collect();
        let mut code_chars = String::new();
        let mut i = 0usize;
        let mut in_line_comment = false;
        while i < chars.len() {
            let ch = chars[i];
            match line_state {
                ScanState::StringLit => {
                    code_chars.push(ch);
                    if ch == '\\' && i + 1 < chars.len() {
                        code_chars.push(chars[i + 1]);
                        i += 2;
                        continue;
                    }
                    if ch == '"' || ch == '\n' || ch == '\r' {
                        line_state = ScanState::Normal;
                    }
                    i += 1;
                }
                ScanState::CharLit => {
                    code_chars.push(ch);
                    if ch == '\\' && i + 1 < chars.len() {
                        code_chars.push(chars[i + 1]);
                        i += 2;
                        continue;
                    }
                    if ch == '\'' {
                        line_state = ScanState::Normal;
                    }
                    i += 1;
                }
                ScanState::BlockComment => {
                    if ch == '*' && chars.get(i + 1) == Some(&'/') {
                        code_chars.push('*');
                        code_chars.push('/');
                        i += 2;
                        line_state = ScanState::Normal;
                    } else {
                        i += 1;
                    }
                }
                ScanState::TextBlock => {
                    if ch == '\\' && i + 1 < chars.len() {
                        i += 2;
                    } else if ch == '"'
                        && chars.get(i + 1) == Some(&'"')
                        && chars.get(i + 2) == Some(&'"')
                    {
                        i += 3;
                        line_state = ScanState::Normal;
                    } else {
                        i += 1;
                    }
                }
                ScanState::LineComment => break,
                ScanState::Normal => {
                    if ch == '/' && chars.get(i + 1) == Some(&'/') {
                        in_line_comment = true;
                        break;
                    }
                    if ch == '/' && chars.get(i + 1) == Some(&'*') {
                        line_state = ScanState::BlockComment;
                        code_chars.push(' ');
                        i += 2;
                        continue;
                    }
                    if ch == '"' {
                        if chars.get(i + 1) == Some(&'"') && chars.get(i + 2) == Some(&'"') {
                            line_state = ScanState::TextBlock;
                            code_chars.push('"');
                            i += 1;
                            while chars.get(i) == Some(&'"') {
                                i += 1;
                            }
                            continue;
                        }
                        line_state = ScanState::StringLit;
                        code_chars.push(ch);
                        i += 1;
                        continue;
                    }
                    if ch == '\'' {
                        line_state = ScanState::CharLit;
                        code_chars.push(ch);
                        i += 1;
                        continue;
                    }
                    code_chars.push(ch);
                    match ch {
                        '{' => line_depth += 1,
                        '}' => line_depth -= 1,
                        _ => {}
                    }
                    i += 1;
                }
            }
        }
        let _ = in_line_comment;
        let code_trimmed = code_chars.trim();
        let trimmed = line.trim();
        let protected_end = matches!(line_state, ScanState::TextBlock | ScanState::BlockComment);
        if trimmed.is_empty() {
            if !previous_blank && !output_lines.is_empty() && !protected_end {
                output_lines.push(String::new());
                previous_blank = true;
            }
            state = line_state;
            continue;
        }
        let leading_closes = code_trimmed.chars().take_while(|ch| *ch == '}').count() as i32;
        let indent_level = (depth - leading_closes).max(0);
        // Restore comments stripped from the code skeleton by appending nothing:
        // we re-indent the original trimmed line, preserving its internal text.
        let mut formatted = "    ".repeat(indent_level as usize);
        formatted.push_str(trimmed.trim_end());
        output_lines.push(formatted);
        previous_blank = false;
        depth = line_depth.max(0);
        state = line_state;
        if protected_end {
            // Keep state for next line, and do not attempt further depth inference.
            let _ = depth;
        }
    }
    while output_lines.last().is_some_and(|line| line.is_empty()) {
        output_lines.pop();
    }
    let mut result = output_lines.join("\n");
    result.push('\n');
    result
}

fn scan_line_state(line: &str, state: &mut ScanState, depth: &mut i32, count_braces: bool) {
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        match *state {
            ScanState::TextBlock => {
                if ch == '\\' && i + 1 < chars.len() {
                    i += 2;
                } else if ch == '"'
                    && chars.get(i + 1) == Some(&'"')
                    && chars.get(i + 2) == Some(&'"')
                {
                    i += 3;
                    *state = ScanState::Normal;
                } else {
                    i += 1;
                }
            }
            ScanState::BlockComment => {
                if ch == '*' && chars.get(i + 1) == Some(&'/') {
                    i += 2;
                    *state = ScanState::Normal;
                } else {
                    i += 1;
                }
            }
            ScanState::LineComment => {
                *state = ScanState::Normal;
                i += 1;
            }
            ScanState::StringLit => {
                if ch == '\\' && i + 1 < chars.len() {
                    i += 2;
                } else if ch == '"' {
                    i += 1;
                    *state = ScanState::Normal;
                } else {
                    i += 1;
                }
            }
            ScanState::CharLit => {
                if ch == '\\' && i + 1 < chars.len() {
                    i += 2;
                } else if ch == '\'' {
                    i += 1;
                    *state = ScanState::Normal;
                } else {
                    i += 1;
                }
            }
            ScanState::Normal => {
                if ch == '/' && chars.get(i + 1) == Some(&'/') {
                    *state = ScanState::LineComment;
                    break;
                }
                if ch == '/' && chars.get(i + 1) == Some(&'*') {
                    *state = ScanState::BlockComment;
                    i += 2;
                    continue;
                }
                if ch == '"' {
                    if chars.get(i + 1) == Some(&'"') && chars.get(i + 2) == Some(&'"') {
                        *state = ScanState::TextBlock;
                        i += 3;
                        continue;
                    }
                    *state = ScanState::StringLit;
                } else if ch == '\'' {
                    *state = ScanState::CharLit;
                } else if count_braces {
                    match ch {
                        '{' => *depth += 1,
                        '}' => *depth = (*depth - 1).max(0),
                        _ => {}
                    }
                }
                i += 1;
            }
        }
    }
    if *state == ScanState::LineComment
        || *state == ScanState::StringLit
        || *state == ScanState::CharLit
    {
        // Normal Java string/char literals and line comments end at a newline.
        if *state != ScanState::LineComment {
            *state = ScanState::Normal;
        } else {
            *state = ScanState::Normal;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_simple_indentation_and_idempotent() {
        let source = "package demo;\nclass A {\nvoid f() {\nint x = 1;\n}\n}\n";
        let formatted = format_document(source);
        assert_eq!(
            formatted,
            "package demo;\nclass A {\n    void f() {\n        int x = 1;\n    }\n}\n"
        );
        assert_eq!(format_document(&formatted), formatted);
    }

    #[test]
    fn preserves_strings_comments_and_text_blocks() {
        let source = "class A {\nString s = \"{ not a brace\"; // }\nString t = \"\"\"\n  {keep}\n  trailing   \n\"\"\";\n/*\n {block}\n*/\nvoid f() {}\n}\n";
        let formatted = format_document(source);
        assert!(formatted.contains("String s = \"{ not a brace\"; // }"));
        assert!(
            formatted.contains("\n  {keep}\n  trailing   \n\"\"\";"),
            "{formatted}"
        );
        assert!(formatted.contains("/*\n {block}\n*/"), "{formatted}");
        assert!(formatted.contains("\n    void f() {}\n"), "{formatted}");
        assert_eq!(format_document(&formatted), formatted);
    }

    #[test]
    fn handles_braces_inside_literals() {
        let source = "class T {\n    char c = '}'; String s = \"{{\"; void m() { if (true) { int x = 1; } }\n}\n";
        let formatted = format_document(source);
        assert!(formatted.contains("char c = '}';"));
        assert_eq!(format_document(&formatted), formatted);
    }

    #[test]
    fn formats_demo_fixture_idempotently() {
        let text = include_str!("../fixtures/demo/src/main/java/demo/Main.java");
        let formatted = format_document(text);
        assert!(formatted.contains("    private final String greeting = \"hello\";"));
        assert!(formatted.contains("        Main app = new Main();"));
        assert_eq!(format_document(&formatted), formatted);
    }

    #[test]
    fn collapses_blank_lines_and_trims_trailing() {
        let source = "class A {   \n\n\n\n    int x;   \n}\n";
        let formatted = format_document(source);
        assert_eq!(formatted, "class A {\n\n    int x;\n}\n");
    }
}
