use darkwire_cardputer::render::wrap::{draw, measure, wrap};
use gh0st_app::gfx::Canvas;
use gh0st_app::gfx::Theme;

fn lines(text: &str, width: i32) -> Vec<&str> {
    let font = Theme::default().f.small;
    wrap(font, text, width)
        .into_iter()
        .map(|r| &text[r])
        .collect()
}

#[test]
fn a_line_breaks_after_a_space_and_keeps_it() {
    let font = Theme::default().f.small;
    let width = font.measure("hello wor");
    assert_eq!(lines("hello world", width), ["hello ", "world"]);
}

#[test]
fn a_space_that_does_not_fit_ends_its_line() {
    let font = Theme::default().f.small;
    // The line is full just before the space: the next one starts with the
    // word, not the space.
    let width = font.measure("hello");
    assert_eq!(lines("hello world", width), ["hello ", "world"]);
}

#[test]
fn a_word_wider_than_the_line_breaks_between_characters() {
    let font = Theme::default().f.small;
    let width = font.measure("abcd");
    let got = lines("abcdefghij", width);
    assert!(got.len() >= 3);
    assert_eq!(got.concat(), "abcdefghij");
    assert!(got.iter().all(|l| font.measure(l) <= width));
}

#[test]
fn newlines_end_lines_and_belong_to_none() {
    assert_eq!(lines("a\n\nb", 300), ["a", "", "b"]);
    assert_eq!(lines("", 300), [""]);
}

#[test]
fn ranges_cover_every_byte_but_the_newlines() {
    let text = "naïve café\nüber straße and more words to wrap";
    let font = Theme::default().f.small;
    let width = font.measure("über str");
    let joined: String = wrap(font, text, width)
        .into_iter()
        .map(|r| &text[r])
        .collect();
    assert_eq!(joined, text.replace('\n', ""));
}

#[test]
fn a_carriage_return_before_a_newline_is_in_no_line() {
    assert_eq!(lines("one\r\ntwo\r\n", 300), ["one", "two", ""]);
    assert_eq!(
        lines("a\rb", 300),
        ["a\rb"],
        "a lone one stays, drawn as nothing"
    );
}

#[test]
fn a_tab_measures_as_four_spaces_and_a_carriage_return_as_nothing() {
    let font = Theme::default().f.mono;
    assert_eq!(measure(font, "a\tb"), measure(font, "a    b"));
    assert_eq!(measure(font, "a\rb"), measure(font, "ab"));
    assert_eq!(lines_in(font, "ab\rc", measure(font, "abc")), ["ab\rc"]);
    // Wrapping agrees with it: four spaces and a tab break at the same place.
    let width = measure(font, "abc    de");
    assert_eq!(lines_in(font, "abc\tdefgh", width), ["abc\tde", "fgh"]);
}

fn lines_in(font: gh0st_app::gfx::Font, text: &str, width: i32) -> Vec<&str> {
    wrap(font, text, width)
        .into_iter()
        .map(|r| &text[r])
        .collect()
}

#[test]
fn a_tab_draws_as_spaces_and_a_carriage_return_as_nothing() {
    let theme = Theme::default();
    let ink = |text: &str| {
        let mut canvas = Canvas::new(120, 20);
        draw(theme.f.mono, &mut canvas, 2, 14, text, theme.c.fg);
        canvas.pixels().to_vec()
    };
    let tab = ink("a\tb") == ink("a    b");
    let cr = ink("10%\r20%") == ink("10%20%");
    let space = ink("ab") == ink("a b");
    assert!(
        tab && cr && !space,
        "tab {tab}, cr {cr}, a space draws {space}"
    );
}
