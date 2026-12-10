use darkwire_cardputer::app::{App, Memory, cut, duration};
use gh0st_app::Tone;

#[test]
fn token_counts_read_as_the_web_reads_them() {
    let app = App::new(Box::new(Memory::default()));
    for (n, shown) in [
        (999, "999"),
        (1_000, "1k"),
        (1_234, "1.23k"),
        (41_234, "41.2k"),
        (999_949, "1M"),
        (1_050_000, "1.05M"),
    ] {
        assert_eq!(app.tokens(n), shown, "{n}");
    }
}

#[test]
fn a_share_of_the_window_reads_and_warns_as_the_web_does() {
    let app = App::new(Box::new(Memory::default()));
    let w = app.words;
    assert_eq!(w.share(0, 0), None, "no window, no figure");
    assert_eq!(w.share(0, 1_000), Some(("0%", Tone::Info)));
    assert_eq!(w.share(1, 1_000), Some(("<1%", Tone::Info)));
    assert_eq!(
        w.share(799, 1_000),
        Some(("80%", Tone::Info)),
        "warns at 80% used, not rounded"
    );
    assert_eq!(w.share(800, 1_000), Some(("80%", Tone::Warning)));
    assert_eq!(w.share(950, 1_000), Some(("95%", Tone::Critical)));
    assert_eq!(
        w.share(999, 1_000),
        Some(("99%", Tone::Critical)),
        "never 100% while it fits"
    );
    assert_eq!(w.share(1_000, 1_000), Some(("100%", Tone::Critical)));
    assert_eq!(w.share(1_120, 1_000), Some((w.over, Tone::Critical)));
}

#[test]
fn a_duration_reads_as_the_web_reads_it() {
    for (ms, shown) in [
        (850, "850ms"),
        (4_240, "4.2s"),
        (12_400, "12s"),
        (125_000, "2m 05s"),
        (3_780_000, "1h 03m"),
    ] {
        assert_eq!(duration(ms), shown, "{ms}");
    }
}

#[test]
fn a_time_reads_back_and_forward_in_the_largest_unit() {
    let app = App::new(Box::new(Memory::default()));
    let minute = 60_000;
    let now = 10 * 24 * 60 * minute;
    assert_eq!(app.ago(now, now - 59_000), "now");
    assert_eq!(app.ago(now, now - 5 * minute), "5 min");
    assert_eq!(app.ago(now, now - 3 * 60 * minute), "3 h");
    assert_eq!(app.ago(now, now - 2 * 24 * 60 * minute), "2 d");
    assert_eq!(
        app.ago(now, now + minute),
        "now",
        "a stamp ahead of this clock"
    );
    assert_eq!(app.until(now, now + 5 * minute), "in 5 min");
    assert_eq!(app.until(now, now + 30_000), "due");
    assert_eq!(app.until(now, now - minute), "due", "late is due");
}

#[test]
fn a_cut_lands_on_a_character_and_says_so() {
    let mut short = "kept".to_owned();
    assert!(!cut(&mut short, 4));
    assert_eq!(short, "kept");
    // "é" is two bytes: a cut through it backs up to before it.
    let mut long = "abé".to_owned();
    assert!(cut(&mut long, 3));
    assert_eq!(long, "ab");
}
