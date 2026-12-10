use std::fmt::Write as _;
use std::time::{Duration, Instant};

use darkwire_cardputer::app::{App, Memory};
use darkwire_cardputer::net::sock::{Addr, Target};
use darkwire_cardputer::pages::reader::{Reader, SLICE, Window};
use gh0st_app::testing::Driver;
use serde_json::json;

use crate::fake::{Fake, Reply};

/// Lines of every length, some past the carry, in two scripts, as UTF-16.
fn source() -> Vec<u16> {
    let mut text = String::new();
    for i in 0..1200 {
        let width = (i * 37) % 90;
        write!(text, "{i:04} ").unwrap();
        text.push_str(&"é".repeat(width / 3));
        text.push_str(&"ж".repeat(width % 7));
        if i % 300 == 7 {
            text.push_str(&"long".repeat(800));
        }
        text.push('\n');
    }
    text.encode_utf16().collect()
}

fn slice(src: &[u16], at: u64, limit: u64) -> (u64, u64, String) {
    let end = (at + limit).min(src.len() as u64);
    let text = String::from_utf16(&src[at as usize..end as usize]).unwrap();
    (at, end, text)
}

/// The window holds exactly the source between its ends.
fn holds(window: &Window, src: &[u16]) {
    let (start, end) = window.span().unwrap();
    let whole: String = window.texts().collect();
    assert_eq!(
        whole,
        String::from_utf16(&src[start as usize..end as usize]).unwrap(),
        "{start}..{end}"
    );
    for text in window.texts().take(window.texts().count() - 1) {
        let last_line = text.rsplit('\n').next().unwrap();
        assert!(
            text.ends_with('\n') || last_line.len() > 2048,
            "a slice ends mid-line only when the line is too long to carry"
        );
    }
}

#[test]
fn slices_join_at_line_ends_going_down_and_back_up() {
    let src = source();
    let len = src.len() as u64;
    let mut window = Window::new(3);
    let (s, e, t) = slice(&src, 0, SLICE);
    window.reset(s, e, t);
    holds(&window, &src);
    let mut dropped = 0;
    while window.span().unwrap().1 < len {
        let (s, e, t) = slice(&src, window.span().unwrap().1, SLICE);
        if window.append(s, e, t).is_some() {
            dropped += 1;
        }
        holds(&window, &src);
        assert!(window.texts().count() <= 3);
    }
    assert!(dropped > 0, "a long string is never held whole");
    while window.span().unwrap().0 > 0 {
        let start = window.span().unwrap().0;
        let at = start.saturating_sub(SLICE);
        let (s, e, t) = slice(&src, at, start - at);
        window.prepend(s, e, t);
        holds(&window, &src);
    }
}

#[test]
fn the_reader_pages_through_the_server_both_ways() {
    let src = source();
    let total = src.len();
    let fake = Fake::start(move |_, path| {
        let query = path.split_once('?').map_or("", |(_, q)| q);
        let arg = |name: &str| -> u64 {
            query
                .split('&')
                .find_map(|kv| kv.strip_prefix(&format!("{name}=")))
                .and_then(|v| v.parse().ok())
                .unwrap_or(0)
        };
        let (at, limit) = (arg("offset"), arg("limit"));
        let end = (at + limit).min(total as u64);
        let text = String::from_utf16(&src[at as usize..end as usize]).unwrap();
        let mut body = json!({"path": "/s", "value": text, "total": total, "offset": at});
        if end < total as u64 {
            body["nextOffset"] = json!(end);
        }
        Reply::Http(200, body.to_string())
    });
    let app = App::new(Box::new(Memory::default())).shared();
    {
        let mut a = app.borrow_mut();
        let address = format!("http://127.0.0.1:{}", fake.port);
        a.server = Target::parse(&address);
        a.addr = a.server.as_ref().and_then(Target::literal).map(Addr::Tcp);
        a.token = Some("t".into());
    }
    let reader = Reader::new(app.clone(), "s", "/api/x?part=args", "/s");
    let mut d = Driver::sized(reader, 320, 170);
    let offsets = |fake: &Fake| -> Vec<u64> {
        fake.requests()
            .iter()
            .filter_map(|r| {
                let at = r.split("offset=").nth(1)?;
                at.split('&').next()?.parse().ok()
            })
            .collect()
    };
    let settle = |d: &mut Driver, fake: &Fake, n: usize| {
        let until = Instant::now() + Duration::from_secs(10);
        while offsets(fake).len() < n {
            assert!(Instant::now() < until, "{:?}", fake.requests());
            d.pump(10);
        }
        d.pump(30);
    };
    settle(&mut d, &fake, 1);
    assert_eq!(d.lint(), Vec::<String>::new());
    assert!(fake.requests()[0].contains("path=%2Fs&offset=0&limit=8192"));

    // Down to the end: each slice read once, in order.
    for _ in 0..400 {
        let n = offsets(&fake).len();
        d.keys("pagedown");
        d.pump(5);
        if offsets(&fake).len() > n {
            settle(&mut d, &fake, n + 1);
        }
    }
    let down = offsets(&fake);
    assert!(down.windows(2).all(|w| w[0] < w[1]), "{down:?}");
    assert!(
        *down.last().unwrap() + SLICE >= total as u64,
        "it reached the end"
    );

    // Back to the top: the dropped slices are read again, going down.
    for _ in 0..400 {
        let n = offsets(&fake).len();
        d.keys("pageup");
        d.pump(5);
        if offsets(&fake).len() > n {
            settle(&mut d, &fake, n + 1);
        }
    }
    let up = offsets(&fake)[down.len()..].to_vec();
    assert!(
        !up.is_empty() && up.windows(2).all(|w| w[0] > w[1]),
        "{up:?}"
    );
    assert_eq!(*up.last().unwrap(), 0, "it reached the start");
    assert_eq!(d.lint(), Vec::<String>::new());
}
