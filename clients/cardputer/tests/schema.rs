//! Settings as their schema describes them: kinds, labels and patches.

use darkwire_cardputer::schema;
use darkwire_cardputer::schema::{Kind, at, at_path, diff, join, kind, put, readable, remove};
use serde_json::{Value, json};

#[test]
fn a_node_is_read_for_the_field_it_makes() {
    assert_eq!(kind(&json!({"type": "boolean"})), Kind::Bool);
    assert_eq!(
        kind(&json!({"type": "string", "enum": ["allow", "ask"]})),
        Kind::Choice(vec!["allow".into(), "ask".into()])
    );
    assert_eq!(
        kind(
            &json!({"oneOf": [{"type": "string", "const": "a"}, {"type": "string", "const": "b"}]})
        ),
        Kind::Choice(vec!["a".into(), "b".into()])
    );
    assert_eq!(
        kind(&json!({"type": "integer", "minimum": 0})),
        Kind::Integer {
            min: Some(0.0),
            max: None
        }
    );
    assert_eq!(
        kind(&json!({"oneOf": [{"type": "null"}, {"type": "number", "maximum": 2}]})),
        Kind::Number {
            min: None,
            max: Some(2.0)
        },
        "a nullable number is a number"
    );
    assert_eq!(kind(&json!({"type": "string"})), Kind::Text);
    assert_eq!(kind(&json!({"type": "array"})), Kind::List);
    assert_eq!(
        kind(&json!({"type": "object", "properties": {}})),
        Kind::Object
    );
    assert_eq!(
        kind(&json!({"type": "object", "additionalProperties": {"type": "string"}})),
        Kind::Map
    );
    assert_eq!(kind(&json!({})), Kind::Other);
}

#[test]
fn a_field_name_reads_as_words() {
    assert_eq!(readable("maxOutputTokens"), "Max output tokens");
    assert_eq!(readable("catch_up"), "Catch up");
}

#[test]
fn a_patch_holds_only_what_moved_but_a_replaced_node_whole() {
    let schema = json!({
        "type": "object",
        "additionalProperties": {
            "type": "object", "x-darkwire-patch": "replace",
            "properties": {"model": {"type": "string"}, "label": {"type": "string"}},
        },
    });
    let before = json!({"a": {"model": "m", "label": "A"}, "b": {"model": "m"}});
    let mut after = before.clone();
    after["a"]["model"] = json!("n");
    after.as_object_mut().unwrap().remove("b");
    after["c"] = json!({"model": "x"});
    assert_eq!(
        diff(&schema, &before, &after),
        Some(json!({"a": {"model": "n", "label": "A"}, "c": {"model": "x"}, "b": null}))
    );
    assert_eq!(diff(&schema, &before, &before), None);

    let plain = json!({"type": "object", "properties": {
        "web": {"type": "object", "properties": {"maxBytes": {"type": "integer"}, "userAgent": {"type": "string"}}},
        "list": {"type": "array"},
    }});
    let before = json!({"web": {"maxBytes": 1, "userAgent": "u"}, "list": [1, 2]});
    let mut after = before.clone();
    after["web"]["maxBytes"] = json!(2);
    after["list"] = json!([1]);
    assert_eq!(
        diff(&plain, &before, &after),
        Some(json!({"web": {"maxBytes": 2}, "list": [1]})),
        "a leaf alone, and a list whole"
    );
}

#[test]
fn a_patch_is_placed_at_its_path() {
    assert_eq!(
        at_path("/agents/list", json!({"a": 1})),
        json!({"agents": {"list": {"a": 1}}})
    );
    assert_eq!(at_path("", json!(1)), json!(1));
    assert_eq!(join("/tools", "a/b"), "/tools/a~1b");
}

#[test]
fn a_pointer_reaches_map_values_items_and_union_members() {
    let schema = json!({"properties": {
        "list": {"additionalProperties": {"properties": {"model": {"type": "string"}}}},
        "rules": {"items": {"type": "string"}},
        "maybe": {"oneOf": [{"type": "null"}, {"properties": {"on": {"type": "boolean"}}}]},
    }});
    assert_eq!(
        at(&schema, "/list/x/model"),
        Some(&json!({"type": "string"}))
    );
    assert_eq!(at(&schema, "/rules/2"), Some(&json!({"type": "string"})));
    assert_eq!(at(&schema, "/maybe/on"), Some(&json!({"type": "boolean"})));
    assert_eq!(at(&schema, "/nope"), None);
}

#[test]
fn a_value_is_written_and_taken_at_a_pointer() {
    let mut root = json!({"a": {"list": [1, 2]}});
    put(&mut root, "/a/b/c", json!(true));
    put(&mut root, "/a/list/1", json!(9));
    put(&mut root, "/a/list/5", json!(3));
    assert_eq!(root, json!({"a": {"list": [1, 9, 3], "b": {"c": true}}}));
    assert_eq!(remove(&mut root, "/a/list/0"), Some(json!(1)));
    assert_eq!(remove(&mut root, "/a/b"), Some(json!({"c": true})));
    assert_eq!(remove(&mut root, "/a/nope"), None);
    assert_eq!(root, json!({"a": {"list": [9, 3]}}));
    put(&mut root, "", json!(1));
    assert_eq!(root, json!(1));
}

/// Every node under the sections Settings lists, with the kind the form
/// gives it: a `Kind::Other` is shown but cannot be edited on the device.
fn walk(node: &Value, at: &str, out: &mut Vec<(String, schema::Kind)>) {
    let kind = schema::kind(node);
    out.push((at.to_owned(), kind.clone()));
    match kind {
        schema::Kind::Object => {
            for (name, sub) in schema::fields(node) {
                walk(sub, &schema::join(at, name), out);
            }
        }
        schema::Kind::Map => {
            if let Some(sub) = schema::child(node, "*") {
                walk(sub, &schema::join(at, "*"), out);
            }
        }
        schema::Kind::List => {
            if let Some(sub) = schema::unwrap(node).get("items") {
                walk(sub, &schema::join(at, "0"), out);
            }
        }
        schema::Kind::Union(tags) => {
            for tag in tags {
                let shape = schema::member(node, &tag).unwrap();
                for (name, sub) in schema::fields(shape) {
                    walk(sub, &schema::join(at, name), out);
                }
            }
        }
        _ => {}
    }
}

#[test]
fn every_setting_a_section_holds_is_one_the_form_edits() {
    let whole = darkwire_protocol::registered("Config")
        .unwrap()
        .generate()
        .to_value();
    let roots = [
        "/agents/list",
        "/providers",
        "/tools/mcpServers",
        "/tools/web",
        "/scheduler",
        "/ui",
        "/server",
    ];
    let mut out = Vec::new();
    for root in roots {
        walk(schema::at(&whole, root).unwrap(), root, &mut out);
    }
    assert!(out.len() > 100, "{}", out.len());
    let other: Vec<&String> = out
        .iter()
        .filter(|(_, kind)| *kind == schema::Kind::Other)
        .map(|(at, _)| at)
        .collect();
    assert_eq!(other, Vec::<&String>::new());
}

#[test]
fn every_setting_is_in_a_section_or_left_to_the_web_by_name() {
    use darkwire_cardputer::pages::settings::{ON_THE_WEB, SECTIONS};
    let whole = darkwire_protocol::registered("Config")
        .unwrap()
        .generate()
        .to_value();
    // Agents and tools are split into sections one level down.
    let mut settings = Vec::new();
    for (top, node) in schema::fields(&whole) {
        if matches!(top, "agents" | "tools") {
            for (sub, _) in schema::fields(node) {
                settings.push(format!("/{top}/{sub}"));
            }
        } else {
            settings.push(format!("/{top}"));
        }
    }
    let mut placed: Vec<String> = SECTIONS
        .iter()
        .map(|(_, root)| (*root).to_owned())
        .chain(ON_THE_WEB.iter().map(|p| (*p).to_owned()))
        .collect();
    settings.sort();
    placed.sort();
    assert_eq!(settings, placed);
}

#[test]
fn a_union_is_one_only_when_every_member_names_its_tag() {
    let tagged = json!({"anyOf": [
        {"type": "object", "properties": {"kind": {"const": "a"}, "x": {"type": "string"}}},
        {"type": "object", "properties": {"kind": {"const": "b"}}},
    ]});
    assert_eq!(
        schema::kind(&tagged),
        schema::Kind::Union(vec!["a".into(), "b".into()])
    );
    assert_eq!(schema::tag_field(&tagged), Some("kind"));
    assert!(schema::member(&tagged, "b").is_some());
    let loose = json!({"anyOf": [
        {"type": "object", "properties": {"kind": {"const": "a"}}},
        {"type": "object", "properties": {"other": {"type": "string"}}},
    ]});
    assert_eq!(schema::tag_field(&loose), None);
    assert_eq!(schema::kind(&loose), schema::Kind::Other);
}

#[test]
fn an_instant_reads_and_types_as_a_date_and_time_in_the_zone() {
    let ms = 1_798_849_800_000;
    assert_eq!(schema::instant_text(ms, "Asia/Tokyo"), "2027-01-02 09:30");
    assert_eq!(
        schema::instant_from(" 2027-01-02  09:30 ", "Asia/Tokyo"),
        Some(ms)
    );
    assert_eq!(
        schema::instant_from("2027-01-02T09:30", "Asia/Tokyo"),
        Some(ms)
    );
    assert_eq!(schema::instant_from("tomorrow", "Asia/Tokyo"), None);
}

#[test]
fn every_field_of_a_job_is_one_the_form_edits() {
    let whole = darkwire_protocol::registered("CreateAutomationJob")
        .unwrap()
        .generate()
        .to_value();
    let mut out = Vec::new();
    walk(&whole, "", &mut out);
    assert!(out.len() > 20, "{}", out.len());
    let other: Vec<&String> = out
        .iter()
        .filter(|(_, kind)| *kind == schema::Kind::Other)
        .map(|(at, _)| at)
        .collect();
    assert!(other.is_empty(), "{other:?}");
}
