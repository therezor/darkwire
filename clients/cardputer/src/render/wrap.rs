//! Wrapping that keeps byte ranges, so a caret or a selection can be found
//! on the wrapped lines.

use std::ops::Range;

use gh0st_app::gfx::{Canvas, Color, Font};

/// A tab draws as this many spaces.
const TAB: i32 = 4;

/// Breaks `text` into lines no wider than `width`, as byte ranges into it.
/// A newline ends a line and is in no range, nor is a carriage return
/// before it. A line breaks after a space when it can, and between
/// characters when a word is wider than a line.
pub fn wrap(font: Font, text: &str, width: i32) -> Vec<Range<usize>> {
    let mut lines = Vec::new();
    let mut start = 0;
    for paragraph in text.split('\n') {
        let end = start + paragraph.len();
        let shown = end - usize::from(paragraph.ends_with('\r'));
        wrap_paragraph(font, text, start..shown, width, &mut lines);
        start = end + 1;
    }
    lines
}

/// How wide `ch` draws. The font has no glyph for a tab or a carriage
/// return, so a tab is spaces and a carriage return is nothing.
fn advance(font: Font, ch: char) -> i32 {
    match ch {
        '\t' => TAB * font.measure(" "),
        '\r' => 0,
        _ => font.measure(ch.encode_utf8(&mut [0u8; 4])),
    }
}

/// How wide `text` draws through [`draw`].
pub fn measure(font: Font, text: &str) -> i32 {
    let mut width = 0;
    let mut rest = text;
    while let Some(cut) = rest.find(['\t', '\r']) {
        width += font.measure(&rest[..cut]);
        if rest.as_bytes()[cut] == b'\t' {
            width += advance(font, '\t');
        }
        rest = &rest[cut + 1..];
    }
    width + font.measure(rest)
}

/// Draws `text` with its baseline at `y`, a tab as spaces and a carriage
/// return as nothing.
pub fn draw(font: Font, canvas: &mut Canvas, x: i32, y: i32, text: &str, color: Color) {
    let mut x = x;
    let mut rest = text;
    while let Some(cut) = rest.find(['\t', '\r']) {
        x = font.draw(canvas, x, y, &rest[..cut], color);
        if rest.as_bytes()[cut] == b'\t' {
            x += advance(font, '\t');
        }
        rest = &rest[cut + 1..];
    }
    font.draw(canvas, x, y, rest, color);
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
    for (offset, ch) in text[range.clone()].char_indices() {
        let at = range.start + offset;
        let w = advance(font, ch);
        if ch == ' ' && used + w > width && at > start {
            // A space past the edge hangs there, so the next line starts
            // with its word.
            lines.push(start..at + 1);
            start = at + 1;
            used = 0;
            space = None;
            continue;
        }
        if used + w > width && at > start {
            match space {
                Some((after, before)) if after > start => {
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
