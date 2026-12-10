use darkwire_cardputer::pages::context::{segments, uncached};

fn pairs(list: &[(&str, f64)]) -> Vec<(String, f64)> {
    list.iter().map(|(k, v)| ((*k).to_owned(), *v)).collect()
}

#[test]
fn sections_come_in_the_order_they_reach_the_model_then_the_rest() {
    let breakdown = pairs(&[
        ("runtimeBlock", 120.0),
        ("zeta", 5.0),
        ("messages", 900.4),
        ("alpha", 7.0),
        ("systemPrompt", 2_000.0),
        ("tools", -3.0),
    ]);
    let parts = segments(breakdown.iter().map(|(k, v)| (k, v)), 3_100);
    let keys: Vec<_> = parts.iter().map(|(k, n)| (k.as_str(), *n)).collect();
    assert_eq!(
        keys,
        [
            ("systemPrompt", 2_000),
            ("tools", 0),
            ("messages", 900),
            ("runtimeBlock", 120),
            ("alpha", 7),
            ("zeta", 5),
            ("other", 68),
        ]
    );
    // Paid again on every step: the live state, and what is not a cacheable
    // section.
    assert_eq!(uncached(&parts), 120 + 7 + 5 + 68);
}

#[test]
fn nothing_unattributed_adds_no_row() {
    let breakdown = pairs(&[("messages", 10.0)]);
    let parts = segments(breakdown.iter().map(|(k, v)| (k, v)), 8);
    assert_eq!(parts, [("messages".to_owned(), 10)]);
}

#[test]
fn past_the_window_says_so_and_a_missing_agent_warns() {
    use darkwire_cardputer::app::{App, Memory};
    use darkwire_cardputer::pages::context::rows;
    use gh0st_app::Tone;

    let app = App::new(Box::new(Memory::default()));
    let c = serde_json::from_value(serde_json::json!({
        "sessionKey": "s1", "systemPrompt": "", "runtimeBlock": "", "tools": [], "messages": [],
        "estimatedTokens": 140_000, "contextWindowTokens": 131_072,
        "breakdown": {"messages": 140_000.0}, "measured": false,
        "agentId": "default", "requestedAgentId": "gone",
    }))
    .unwrap();
    let rows = rows(&app, &c);
    let find = |label: &str| {
        rows.iter()
            .find(|(l, ..)| *l == app.tr(label))
            .map(|(_, v, tone)| (v.clone(), *tone))
    };
    assert_eq!(
        find("context.free"),
        Some((app.tr("context.over"), Some(Tone::Critical)))
    );
    assert_eq!(
        find("context.share"),
        Some(("107%".to_owned(), Some(Tone::Critical)))
    );
    assert_eq!(
        find("context.count"),
        Some((app.tr("context.estimated"), None))
    );
    assert_eq!(
        find("context.missing"),
        Some(("gone".to_owned(), Some(Tone::Warning)))
    );
}
