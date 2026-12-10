use darkwire_cardputer::render::wrap::wrap;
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
