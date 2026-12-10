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
