//! Wrapping that keeps byte ranges, so a caret or a selection can be found
//! on the wrapped lines.

use std::ops::Range;

use gh0st_app::gfx::Font;

/// Breaks `text` into lines no wider than `width`, as byte ranges into it.
/// A newline ends a line and is in no range. A line breaks after a space
/// when it can, and between characters when a word is wider than a line.
pub fn wrap(font: Font, text: &str, width: i32) -> Vec<Range<usize>> {
    let mut lines = Vec::new();
    let mut start = 0;
    for paragraph in text.split('\n') {
        let end = start + paragraph.len();
        wrap_paragraph(font, text, start..end, width, &mut lines);
        start = end + 1;
    }
    lines
}

fn wrap_paragraph(
    font: Font,
    text: &str,
    range: Range<usize>,
    width: i32,
    lines: &mut Vec<Range<usize>>,
) {
    let mut start = range.start;
    let mut used = 0;
    // Where the line may break: just after the last space, and the width
    // up to there.
    let mut space: Option<(usize, i32)> = None;
    let mut buf = [0u8; 4];
    for (offset, ch) in text[range.clone()].char_indices() {
        let at = range.start + offset;
        let w = font.measure(ch.encode_utf8(&mut buf));
        if used + w > width && at > start {
            match space {
                Some((after, before)) if after > start && ch != ' ' => {
                    lines.push(start..after);
                    start = after;
                    used -= before;
                }
                _ => {
                    lines.push(start..at);
                    start = at;
                    used = 0;
                }
            }
            space = None;
        }
        used += w;
        if ch == ' ' {
            space = Some((at + 1, used));
        }
    }
    lines.push(start..range.end);
}
