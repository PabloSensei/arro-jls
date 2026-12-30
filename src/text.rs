//! UTF-16 LSP positions <-> byte offsets, with a compact line-start index.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    pub line: u32,
    pub character: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Range {
    pub start: Position,
    pub end: Position,
}

/// Byte offset of the first character of each line. The last entry is always valid
/// even for text with no trailing newline.
#[derive(Clone, Debug, Default)]
pub struct LineIndex {
    starts: Vec<usize>,
}

impl LineIndex {
    pub fn new(text: &str) -> Self {
        let mut starts = Vec::with_capacity(text.len() / 32 + 1);
        starts.push(0);
        for (i, byte) in text.bytes().enumerate() {
            if byte == b'\n' {
                starts.push(i + 1);
            }
        }
        Self { starts }
    }

    #[cfg(test)]
    pub fn line_count(&self) -> usize {
        self.starts.len()
    }

    pub fn line_start(&self, line: usize) -> usize {
        self.starts.get(line).copied().unwrap_or(0)
    }

    pub fn line_end(&self, text: &str, line: usize) -> usize {
        let end = self.starts.get(line + 1).copied().unwrap_or(text.len());
        let mut end = end.min(text.len());
        if end > self.line_start(line) && text.as_bytes().get(end - 1) == Some(&b'\n') {
            end -= 1;
            if end > self.line_start(line) && text.as_bytes().get(end - 1) == Some(&b'\r') {
                end -= 1;
            }
        }
        end
    }

    pub fn position(&self, text: &str, offset: usize) -> Position {
        let mut offset = offset.min(text.len());
        while offset > 0 && !text.is_char_boundary(offset) {
            offset -= 1;
        }
        let line = self
            .starts
            .partition_point(|start| *start <= offset)
            .saturating_sub(1);
        let start = self.starts[line];
        let mut units: u32 = 0;
        for ch in text[start..offset].chars() {
            units += ch.len_utf16() as u32;
        }
        Position {
            line: line as u32,
            character: units,
        }
    }

    pub fn offset(&self, text: &str, position: Position) -> usize {
        let line = position.line as usize;
        let Some(&start) = self.starts.get(line) else {
            return text.len();
        };
        let end = self.line_end(text, line);
        let mut units: u32 = 0;
        let mut offset = start;
        for ch in text[start..end].chars() {
            if units >= position.character {
                break;
            }
            let next = units + ch.len_utf16() as u32;
            if next > position.character {
                // A position in the middle of a surrogate pair falls before the character.
                break;
            }
            units = next;
            offset += ch.len_utf8();
        }
        offset.min(end)
    }

    pub fn range(&self, text: &str, start: usize, end: usize) -> Range {
        Range {
            start: self.position(text, start),
            end: self.position(text, end),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_use_utf16_units() {
        let text = "a😀b\r\nsecond\n";
        let lines = LineIndex::new(text);
        assert_eq!(lines.line_count(), 3);
        let b = text.find('b').unwrap();
        assert_eq!(
            lines.position(text, b),
            Position {
                line: 0,
                character: 3
            }
        );
        assert_eq!(
            lines.offset(
                text,
                Position {
                    line: 0,
                    character: 3
                }
            ),
            b
        );
        let second = text.find("second").unwrap();
        assert_eq!(
            lines.position(text, second),
            Position {
                line: 1,
                character: 0
            }
        );
        assert_eq!(
            lines.offset(
                text,
                Position {
                    line: 1,
                    character: 0
                }
            ),
            second
        );
    }

    #[test]
    fn non_boundary_offsets_clamp_instead_of_panicking() {
        let text = "😺x
";
        let lines = LineIndex::new(text);
        assert_eq!(
            lines.position(text, 1),
            Position {
                line: 0,
                character: 0
            }
        );
        assert_eq!(
            lines.position(text, 2),
            Position {
                line: 0,
                character: 0
            }
        );
        assert_eq!(
            lines.position(text, 4),
            Position {
                line: 0,
                character: 2
            }
        );
        let offset = lines.offset(
            text,
            Position {
                line: 0,
                character: 1,
            },
        );
        assert!(text.is_char_boundary(offset));
    }

    #[test]
    fn out_of_range_positions_clamp() {
        let text = "x\ny\n";
        let lines = LineIndex::new(text);
        assert_eq!(
            lines.offset(
                text,
                Position {
                    line: 99,
                    character: 0
                }
            ),
            text.len()
        );
        assert_eq!(
            lines.offset(
                text,
                Position {
                    line: 0,
                    character: 99
                }
            ),
            1
        );
        assert_eq!(
            lines.position(text, 999),
            Position {
                line: 2,
                character: 0
            }
        );
    }
}
