use darkwire_cardputer::render::markdown::{Para, Style, inline, paragraphs};

fn p(style: Style, text: &str) -> Para {
    Para {
        style,
        text: text.into(),
    }
}

#[test]
fn blocks_take_their_style_and_lose_their_marks() {
    let text = "# Title\n\nSome **bold** and `code`.\n\n- one\n  - two\n> quoted\n\n---\n| a | b |\n|---|---|\n| 1 | 2 |";
    assert_eq!(
        paragraphs(text),
        vec![
            p(Style::Heading, "Title"),
            p(Style::Gap, ""),
            p(Style::Body, "Some bold and code."),
            p(Style::Gap, ""),
            p(Style::Body, "• one"),
            p(Style::Body, "  • two"),
            p(Style::Quote, "quoted"),
            p(Style::Gap, ""),
            p(Style::Rule, ""),
            p(Style::Code, "| a | b |"),
            p(Style::Code, "| 1 | 2 |"),
        ]
    );
}

#[test]
fn a_fence_keeps_its_lines_as_they_are() {
    let text = "```rust\nlet **x** = 1;\n\n```\nafter";
    assert_eq!(
        paragraphs(text),
        vec![
            p(Style::Code, "let **x** = 1;"),
            p(Style::Code, ""),
            p(Style::Body, "after")
        ]
    );
}

#[test]
fn gaps_collapse_and_never_end_the_text() {
    assert_eq!(
        paragraphs("a\n\n\n\nb\n\n"),
        vec![p(Style::Body, "a"), p(Style::Gap, ""), p(Style::Body, "b")]
    );
    assert_eq!(paragraphs("\n\n"), vec![]);
}

#[test]
fn links_and_images_read_as_their_text() {
    assert_eq!(
        inline("see [the docs](https://x.y/z) and ![a cat](cat.png)"),
        "see the docs and a cat"
    );
    assert_eq!(inline("[not a link] (x)"), "[not a link] (x)");
    assert_eq!(inline("#hashtag"), "#hashtag");
}
