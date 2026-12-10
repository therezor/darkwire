use darkwire_cardputer::widgets::editor::{Edited, Editor};
use gh0st_app::Key;
use gh0st_app::gfx::{Canvas, Rect, Theme};

fn typed(text: &str) -> Editor {
    let mut e = Editor::new(64);
    for ch in text.chars() {
        e.key(Key::Char(ch));
    }
    e
}

#[test]
fn keys_type_delete_and_move_by_characters() {
    let mut e = typed("héllo");
    assert_eq!(e.key(Key::Left), Edited::Changed);
    e.key(Key::Left);
    e.key(Key::Backspace);
    assert_eq!(e.text(), "hélo");
    e.key(Key::Backspace);
    assert_eq!(e.text(), "hlo", "a two-byte char goes whole");
    e.key(Key::Delete);
    assert_eq!(e.text(), "ho");
    assert_eq!(e.key(Key::Enter), Edited::Ignored);
}

#[test]
fn the_limit_holds_and_cuts_on_a_char_boundary() {
    let mut e = Editor::new(5);
    assert!(!e.insert("abcdé!"));
    assert_eq!(e.text(), "abcd");
    assert!(e.insert(""));
}

#[test]
fn up_and_down_follow_the_wrap_of_the_last_draw() {
    let theme = Theme::default();
    let mut canvas = Canvas::new(320, 170);
    let mut e = typed("one\ntwo\nthree");
    e.key(Key::Up);
    assert_eq!(
        e.caret(),
        0,
        "before a draw there is no wrap: Up goes to the start"
    );
    let mut e = typed("one\ntwo\nthree");
    e.draw(
        &mut canvas,
        &theme,
        theme.f.small,
        Rect::new(0, 0, 300, 60),
        true,
    );
    e.key(Key::Up);
    assert!(e.caret() >= 4 && e.caret() <= 7, "on the second line");
    e.key(Key::Up);
    e.key(Key::Up);
    assert_eq!(e.caret(), 0, "Up on the first line goes to its start");
    e.key(Key::Down);
    e.key(Key::Down);
    e.key(Key::Down);
    assert_eq!(e.caret(), e.text().len());
}

#[test]
fn clearing_empties_it() {
    let mut e = typed("  ");
    assert!(e.is_blank());
    e.insert("x");
    assert!(!e.is_blank());
    e.clear();
    assert_eq!((e.text(), e.caret()), ("", 0));
}

#[test]
fn a_load_puts_the_caret_at_the_start_and_refuses_past_the_limit() {
    let mut e = Editor::new(8);
    assert!(e.load("abc".to_owned()));
    assert_eq!((e.text(), e.caret()), ("abc", 0));
    assert!(!e.load("123456789".to_owned()));
    assert_eq!(e.text(), "abc", "unchanged");
}

#[test]
fn the_revision_moves_with_an_edit_and_not_with_a_move() {
    let mut e = typed("ab");
    let at = e.revision();
    e.key(Key::Left);
    e.key(Key::Right);
    e.key(Key::Delete);
    assert_eq!(e.revision(), at, "a move, and a delete at the end");
    e.key(Key::Backspace);
    assert_ne!(e.revision(), at);
    let at = e.revision();
    assert!(e.insert(""));
    assert_eq!(e.revision(), at, "nothing inserted");
}

#[test]
fn a_crlf_is_one_step_for_the_caret_and_for_deleting() {
    let mut e = Editor::new(64);
    e.load("a\r\nb".to_owned());
    e.key(Key::Right);
    e.key(Key::Right);
    assert_eq!(e.caret(), 3, "over the CRLF at once");
    e.key(Key::Left);
    assert_eq!(e.caret(), 1);
    e.key(Key::Delete);
    assert_eq!(e.text(), "ab");
    let mut e = Editor::new(64);
    e.load("a\r\nb".to_owned());
    e.key(Key::Right);
    e.key(Key::Right);
    e.key(Key::Backspace);
    assert_eq!(e.text(), "ab");
}

#[test]
fn page_down_and_up_move_a_screen_less_one_line() {
    let theme = Theme::default();
    let mut canvas = Canvas::new(320, 170);
    let text = (0..30)
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let mut e = Editor::new(1024);
    e.load(text);
    let lines = 60 / theme.m.line_h;
    e.draw(
        &mut canvas,
        &theme,
        theme.f.mono,
        Rect::new(0, 0, 300, 60),
        true,
    );
    e.key(Key::Other(gh0st_app::codes::PAGEDOWN));
    let line = |e: &Editor| e.text()[..e.caret()].matches('\n').count();
    assert_eq!(line(&e), usize::try_from(lines - 1).unwrap());
    e.key(Key::Other(gh0st_app::codes::PAGEUP));
    assert_eq!(line(&e), 0);
}

#[test]
fn the_wrap_follows_the_width_and_the_face() {
    let theme = Theme::default();
    let e = typed("one two three four");
    let wide = e.line_count(theme.f.small, 300);
    assert!(e.line_count(theme.f.small, 40) > wide);
    assert_eq!(e.line_count(theme.f.small, 300), wide);
    let mono = theme.f.mono;
    let width = mono.measure("one two three four") + 2;
    assert_eq!(e.line_count(mono, width), 1);
    assert!(e.line_count(theme.f.title, width) > 1, "a wider face");
}
