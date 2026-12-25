//! Java comment scanner and helpers for folding ranges.

use crate::text::LineIndex;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommentKind {
    Line,
    Block,
    DocLine,
    DocBlock,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommentSpan {
    pub kind: CommentKind,
    pub start: usize,
    pub end: usize,
}

pub fn scan_comments(text: &str) -> Vec<CommentSpan> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut spans = Vec::new();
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
                let doc = bytes.get(i + 2) == Some(&b'/');
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
                let end = if i > start && bytes[i - 1] == b'\r' {
                    i - 1
                } else {
                    i
                };
                spans.push(CommentSpan {
                    kind: if doc {
                        CommentKind::DocLine
                    } else {
                        CommentKind::Line
                    },
                    start,
                    end,
                });
                continue;
            }
            if bytes[i + 1] == b'*' {
                let start = i;
                let doc = bytes.get(i + 2) == Some(&b'*') && bytes.get(i + 3) != Some(&b'/');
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
                spans.push(CommentSpan {
                    kind: if doc {
                        CommentKind::DocBlock
                    } else {
                        CommentKind::Block
                    },
                    start,
                    end: i,
                });
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }
    spans
}

/// Folding ranges for multi-line block/doc comments and groups of >= 2
/// consecutive full-line comment lines.
pub fn comment_folding_ranges(text: &str) -> Vec<(u32, u32, &'static str)> {
    let lines = LineIndex::new(text);
    let mut ranges = Vec::new();
    let comments = scan_comments(text);
    for comment in &comments {
        if matches!(comment.kind, CommentKind::Block | CommentKind::DocBlock) {
            let start_line = lines.position(text, comment.start).line;
            let end_line = lines.position(text, comment.end).line;
            if end_line > start_line {
                ranges.push((start_line, end_line, "comment"));
            }
        }
    }
    // Mark lines that start with a full-line // comment.
    let line_count = text.split('\n').count();
    let mut line_comment_flags = vec![false; line_count];
    for comment in &comments {
        if !matches!(comment.kind, CommentKind::Line | CommentKind::DocLine) {
            continue;
        }
        let line = lines.position(text, comment.start).line as usize;
        if line >= line_count {
            continue;
        }
        let line_start = lines.line_start(line);
        if text[line_start..comment.start].trim().is_empty() {
            line_comment_flags[line] = true;
        }
    }
    let mut index = 0usize;
    while index < line_comment_flags.len() {
        if !line_comment_flags[index] {
            index += 1;
            continue;
        }
        let start = index;
        while index + 1 < line_comment_flags.len() && line_comment_flags[index + 1] {
            index += 1;
        }
        if index > start {
            ranges.push((start as u32, index as u32, "comment"));
        }
        index += 1;
    }
    ranges.sort_by_key(|(start, end, _)| (*start, *end));
    ranges
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_comments_and_skips_literals() {
        let text = "String a = \"// not\"; // line\nchar c = '/'; /* block\n * doc */\n/** doc */\nString t = \"\"\"\n/* inside */\n\"\"\";\n/// line doc\n";
        let comments = scan_comments(text);
        let kinds: Vec<CommentKind> = comments.iter().map(|comment| comment.kind).collect();
        assert_eq!(
            kinds,
            vec![
                CommentKind::Line,
                CommentKind::Block,
                CommentKind::DocBlock,
                CommentKind::DocLine
            ],
            "{comments:?}"
        );
        assert_eq!(&text[comments[0].start..comments[0].end], "// line");
        assert_eq!(
            &text[comments[1].start..comments[1].end],
            "/* block\n * doc */"
        );
        assert_eq!(&text[comments[2].start..comments[2].end], "/** doc */");
        assert_eq!(&text[comments[3].start..comments[3].end], "/// line doc");
    }

    #[test]
    fn handles_unclosed_block_comment_and_unicode() {
        let text = "int λ = 1; /* unclosed\ncomment with 😀";
        let comments = scan_comments(text);
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].kind, CommentKind::Block);
        assert_eq!(comments[0].end, text.len());
    }

    #[test]
    fn folds_block_and_consecutive_line_comments() {
        let text = "class A {\n    /* one\n       two */\n    // first\n    // second\n    // third\n    int x; // trailing\n    /**\n     * doc\n     */\n    int y;\n}\n";
        let folds = comment_folding_ranges(text);
        assert!(folds.contains(&(1, 2, "comment")), "{folds:?}");
        assert!(folds.contains(&(3, 5, "comment")), "{folds:?}");
        assert!(folds.contains(&(7, 9, "comment")), "{folds:?}");
        assert!(!folds.iter().any(|(start, _, _)| *start == 6), "{folds:?}");
    }

    #[test]
    fn single_line_comment_does_not_fold() {
        let text = "class A {\n    // only one\n    int x;\n}\n";
        assert!(comment_folding_ranges(text).is_empty());
    }
}
