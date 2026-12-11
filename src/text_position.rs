use lsp_types::{Position, PositionEncodingKind};
use ropey::Rope;

/// Convert an LSP position to a rope character index without confusing
/// tree-sitter byte columns with LSP UTF-16 code-unit columns.
pub fn position_to_char(
    rope: &Rope,
    position: Position,
    encoding: &PositionEncodingKind,
) -> usize {
    let requested_line = position.line as usize;
    let line = requested_line.min(rope.len_lines().saturating_sub(1));
    let requested_column = position.character as usize;

    if *encoding == PositionEncodingKind::UTF8 {
        let start = rope.line_to_byte(line);
        let end = if line + 1 < rope.len_lines() {
            rope.line_to_byte(line + 1)
        } else {
            rope.len_bytes()
        };
        let byte = start.saturating_add(requested_column).clamp(start, end);
        rope.byte_to_char(byte)
    } else {
        let start = rope.char_to_utf16_cu(rope.line_to_char(line));
        let end = if line + 1 < rope.len_lines() {
            rope.char_to_utf16_cu(rope.line_to_char(line + 1))
        } else {
            rope.len_utf16_cu()
        };
        let utf16 = start.saturating_add(requested_column).clamp(start, end);
        rope.utf16_cu_to_char(utf16)
    }
}

pub fn char_to_position(
    rope: &Rope,
    char_index: usize,
    encoding: &PositionEncodingKind,
) -> Position {
    let char_index = char_index.min(rope.len_chars());
    let line = rope.char_to_line(char_index);
    let character = if *encoding == PositionEncodingKind::UTF8 {
        rope.char_to_byte(char_index) - rope.line_to_byte(line)
    } else {
        rope.char_to_utf16_cu(char_index)
            - rope.char_to_utf16_cu(rope.line_to_char(line))
    };
    Position::new(
        u32::try_from(line).unwrap_or(u32::MAX),
        u32::try_from(character).unwrap_or(u32::MAX),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_and_utf8_positions_differ_after_emoji() {
        let rope = Rope::from_str("let 🦀 = value;\nnext");
        let character = rope.char_to_utf16_cu(0) + "let 🦀 = ".encode_utf16().count();
        let utf16_position = Position::new(0, character as u32);
        let index = position_to_char(&rope, utf16_position, &PositionEncodingKind::UTF16);
        assert_eq!(&rope.slice(index..index + 5).to_string(), "value");

        let byte_character = "let 🦀 = ".len();
        let utf8_position = Position::new(0, byte_character as u32);
        assert_eq!(
            position_to_char(&rope, utf8_position, &PositionEncodingKind::UTF8),
            index
        );
        assert_eq!(
            char_to_position(&rope, index, &PositionEncodingKind::UTF16),
            utf16_position
        );
        assert_eq!(
            char_to_position(&rope, index, &PositionEncodingKind::UTF8),
            utf8_position
        );
    }

    #[test]
    fn clamps_out_of_range_positions() {
        let rope = Rope::from_str("a\nb");
        let end = position_to_char(
            &rope,
            Position::new(99, 99),
            &PositionEncodingKind::UTF16,
        );
        assert_eq!(end, rope.len_chars());
    }
}
