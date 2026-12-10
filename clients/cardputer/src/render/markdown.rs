//! Markdown, a line at a time: what a 320 px screen can show of it.
//! Headings bold, code in the mono face, lists with a bullet, links as their
//! text. No tables as tables: their rows stay as they are, in mono.

/// How a paragraph is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    /// Body text.
    Body,
    /// A heading.
    Heading,
    /// A line of code, or a table row.
    Code,
    /// A quote.
    Quote,
    /// A rule between sections.
    Rule,
    /// An empty line between paragraphs.
    Gap,
}

/// One source line, styled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Para {
    /// How to draw it.
    pub style: Style,
    /// What to draw, markup taken out.
    pub text: String,
}

/// The paragraphs of `text`.
pub fn paragraphs(text: &str) -> Vec<Para> {
    let mut out: Vec<Para> = Vec::new();
    let mut fence: Option<&str> = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if let Some(mark) = fence {
            if trimmed.starts_with(mark) {
                fence = None;
            } else {
                out.push(para(Style::Code, line.to_owned()));
            }
            continue;
        }
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fence = Some(&trimmed[..3]);
            continue;
        }
        let para = if trimmed.is_empty() {
            if out.last().is_none_or(|p| p.style == Style::Gap) {
                continue;
            }
            para(Style::Gap, String::new())
        } else if let Some(heading) = heading(trimmed) {
            para(Style::Heading, inline(heading))
        } else if let Some(quote) = trimmed.strip_prefix('>') {
            para(Style::Quote, inline(quote.trim_start()))
        } else if is_rule(trimmed) {
            para(Style::Rule, String::new())
        } else if trimmed.starts_with('|') {
            if trimmed.chars().all(|c| matches!(c, '|' | '-' | ':' | ' ')) {
                continue;
            }
            para(Style::Code, trimmed.to_owned())
        } else if let Some(item) = ["- ", "* ", "+ "]
            .iter()
            .find_map(|b| trimmed.strip_prefix(b))
        {
            let depth = (line.len() - trimmed.len()) / 2;
            para(
                Style::Body,
                format!("{}• {}", "  ".repeat(depth), inline(item)),
            )
        } else {
            para(Style::Body, inline(line))
        };
        out.push(para);
    }
    if out.last().is_some_and(|p| p.style == Style::Gap) {
        out.pop();
    }
    out
}

fn para(style: Style, text: String) -> Para {
    Para { style, text }
}

fn heading(line: &str) -> Option<&str> {
    let hashes = line.chars().take_while(|&c| c == '#').count();
    if (1..=6).contains(&hashes) {
        line[hashes..].strip_prefix(' ').map(str::trim)
    } else {
        None
    }
}

fn is_rule(line: &str) -> bool {
    let bare: String = line.chars().filter(|c| !c.is_whitespace()).collect();
    bare.len() >= 3
        && ["-", "*", "_"]
            .iter()
            .any(|m| bare.chars().all(|c| c.to_string() == *m))
}

/// A line's text with emphasis, code ticks and link targets taken out.
pub fn inline(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(ch) = rest.chars().next() {
        if let Some(after) = rest.strip_prefix("**").or_else(|| rest.strip_prefix("__")) {
            rest = after;
            continue;
        }
        if ch == '`' {
            rest = &rest[1..];
            continue;
        }
        if ch == '!' && rest[1..].starts_with('[') {
            rest = &rest[1..];
            continue;
        }
        if ch == '['
            && let Some(close) = rest.find("](")
            && let Some(end) = rest[close..].find(')')
        {
            out.push_str(&rest[1..close]);
            rest = &rest[close + end + 1..];
            continue;
        }
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    out
}
