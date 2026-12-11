//! The `$defs` pool, and the one place a request body becomes a 422.
//!
//! Two failures arrive here from completely different directions and have to
//! leave by the same door. A body whose *shape* is wrong fails while it is
//! being read and is keyed by the path the reader walked to; a body that parsed
//! and then broke a rule fails afterwards and is keyed by the path the rule is
//! declared on. A client fixing either one needs the same thing — which field —
//! so both have to arrive in the same `details` map, keyed the same way.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "a fixture that cannot load is a failing test either way"
)]

use darkwire_protocol::PROTOCOL_SCHEMAS;
use darkwire_protocol::rest::{AgentRename, CredentialNamespace, SetCredentialRequest};
use darkwire_server::schema::{
    PROTOCOL_COMPONENTS, component_ref, inline_for, parse_body, ref_for, validated,
};
use serde_json::json;

// The component pool

#[test]
fn the_pool_carries_every_registered_protocol_schema() {
    assert_eq!(PROTOCOL_COMPONENTS.len(), PROTOCOL_SCHEMAS.len());
    for entry in PROTOCOL_SCHEMAS {
        assert!(
            PROTOCOL_COMPONENTS.contains_key(entry.name),
            "{} is not in the pool",
            entry.name
        );
    }
}

#[test]
fn no_entry_carries_the_dialect_marker() {
    // `$schema` is meaningful at the root of a document and noise inside
    // `components`.
    for (name, schema) in PROTOCOL_COMPONENTS.iter() {
        assert!(
            schema.get("$schema").is_none(),
            "{name} declares a dialect inside the pool"
        );
    }
}

#[test]
fn a_pointer_into_the_pool_is_a_ref() {
    assert_eq!(
        component_ref("LoginRequest"),
        json!({"$ref": "#/components/schemas/LoginRequest"})
    );
}

#[test]
fn a_registered_name_resolves_to_a_ref() {
    // Identity, not structure: two types can generate the same JSON and still
    // be different types.
    assert_eq!(
        ref_for("LoginRequest"),
        Some(json!({"$ref": "#/components/schemas/LoginRequest"}))
    );
}

#[test]
fn a_name_the_pool_does_not_publish_resolves_to_nothing() {
    assert_eq!(ref_for("NotARegisteredSchema"), None);
    assert_eq!(inline_for("NotARegisteredSchema"), None);
}

#[test]
fn a_registered_name_can_be_inlined_instead_of_referenced() {
    let inlined = inline_for("LoginRequest").expect("a registered schema");
    assert!(inlined.get("$ref").is_none());
    assert!(inlined["properties"].is_object());
}

// Reading a body

#[test]
fn a_well_formed_body_becomes_the_value_rather_than_the_input() {
    let parsed: AgentRename = parse_body("body", json!({"from": "reviewer", "to": "code-review"}))
        .expect("a well-formed rename");
    assert_eq!(parsed.from, "reviewer");
    assert_eq!(parsed.to, "code-review");
}

#[test]
fn a_wrong_shape_is_a_422_keyed_by_json_pointer() {
    let failure = parse_body::<AgentRename>("body", json!({"from": 17, "to": "x"}))
        .expect_err("a number is not an agent id");

    assert_eq!(failure.status.as_u16(), 422);
    assert_eq!(failure.message, "Invalid body");
    assert!(
        failure.details.keys().any(|key| key.starts_with('/')),
        "a detail key was not a JSON pointer: {:?}",
        failure.details
    );
    assert!(
        failure.details.contains_key("/from"),
        "{:?}",
        failure.details
    );
}

#[test]
fn a_missing_field_names_the_field_rather_than_its_parent() {
    let failure = parse_body::<SetCredentialRequest>("body", json!({"key": "local", "value": "x"}))
        .expect_err("a credential with no namespace");
    assert_eq!(failure.status.as_u16(), 422);
    assert!(
        failure
            .details
            .keys()
            .any(|key| key.contains("namespace") || key == "/"),
        "{:?}",
        failure.details
    );
}

#[test]
fn a_failure_at_the_root_is_keyed_with_a_bare_slash() {
    // A client rendering the map beside a form needs to tell "this field" from
    // "the request as a whole".
    let failure =
        parse_body::<AgentRename>("body", json!("nope")).expect_err("a string is not a rename");
    assert_eq!(failure.status.as_u16(), 422);
    assert!(failure.details.contains_key("/"), "{:?}", failure.details);
}

#[test]
fn the_part_that_failed_is_named_in_the_message() {
    let failure =
        parse_body::<AgentRename>("querystring", json!(1)).expect_err("a number is not a rename");
    assert_eq!(failure.message, "Invalid querystring");
}

#[test]
fn a_body_that_parses_and_then_breaks_a_rule_is_the_same_422() {
    // The two failures arrive from different directions and leave by the same
    // door, keyed the same way.
    let failure =
        parse_body::<AgentRename>("body", json!({"from": "", "to": "x"})).expect_err("an empty id");
    assert_eq!(failure.status.as_u16(), 422);
    assert!(
        failure.details.contains_key("/from"),
        "{:?}",
        failure.details
    );
}

// Checking a value that is already deserialised

#[test]
fn a_value_that_obeys_its_rules_passes_through_unchanged() {
    let request = SetCredentialRequest {
        namespace: CredentialNamespace::Providers,
        key: "local".to_owned(),
        value: Some("sk-live".to_owned()),
    };
    let checked = validated("body", request).expect("a valid credential write");
    assert_eq!(checked.key, "local");
}

#[test]
fn a_broken_rule_is_a_422_keyed_by_the_path_the_rule_is_declared_on() {
    let request = SetCredentialRequest {
        namespace: CredentialNamespace::Providers,
        // The rule is a minimum length, and it is declared on `key`.
        key: String::new(),
        value: Some("sk-live".to_owned()),
    };
    let failure = validated("body", request).expect_err("an empty key");

    assert_eq!(failure.status.as_u16(), 422);
    assert!(
        failure.details.contains_key("/key"),
        "{:?}",
        failure.details
    );
}

#[test]
fn the_first_message_per_pointer_wins() {
    // A client fixes one field at a time, and a second complaint about the same
    // field is noise on the way there.
    let request = SetCredentialRequest {
        namespace: CredentialNamespace::Providers,
        key: String::new(),
        value: None,
    };
    let failure = validated("body", request).expect_err("an empty key");
    for (pointer, value) in &failure.details {
        assert!(value.is_string(), "{pointer} carried more than one message");
    }
}

#[test]
fn a_422_carries_its_details_into_the_envelope() {
    let failure = parse_body::<AgentRename>("body", json!({"from": 17, "to": "x"}))
        .expect_err("a number is not an agent id");
    let body = failure.body();
    assert_eq!(body.error.code, "bad_request");
    let details = body.error.details.expect("a 422 carries details");
    assert!(!details.is_empty());
}

// A pointer into a schema

#[test]
fn a_pointer_walks_properties_map_values_items_and_unions() {
    use darkwire_server::schema::schema_at;
    let schema = json!({
        "properties": {
            "list": {"additionalProperties": {"properties": {"model": {"type": "string"}}}},
            "rules": {"items": {"properties": {"argv": {"type": "array"}}}},
            "a/b": {"type": "boolean"},
            "maybe": {"oneOf": [{"type": "null"}, {"properties": {"on": {"type": "boolean"}}}]},
        }
    });
    assert_eq!(schema_at(&schema, ""), Some(&schema));
    assert_eq!(
        schema_at(&schema, "/list/anyone/model"),
        Some(&json!({"type": "string"}))
    );
    assert_eq!(
        schema_at(&schema, "/rules/3/argv"),
        Some(&json!({"type": "array"}))
    );
    assert_eq!(
        schema_at(&schema, "/a~1b"),
        Some(&json!({"type": "boolean"}))
    );
    assert_eq!(
        schema_at(&schema, "/maybe/on"),
        Some(&json!({"type": "boolean"}))
    );
    assert_eq!(
        schema_at(&schema, "/rules/first"),
        None,
        "an array takes an index"
    );
    assert_eq!(schema_at(&schema, "/nope"), None);
    assert_eq!(schema_at(&schema, "list"), None, "not a pointer");
}

// A form's annotations

/// Every value under `key` anywhere in `schema`.
fn annotations(schema: &serde_json::Value, key: &str, out: &mut Vec<serde_json::Value>) {
    match schema {
        serde_json::Value::Object(map) => {
            if let Some(value) = map.get(key) {
                out.push(value.clone());
            }
            for value in map.values() {
                annotations(value, key, out);
            }
        }
        serde_json::Value::Array(items) => {
            for value in items {
                annotations(value, key, out);
            }
        }
        _ => {}
    }
}

fn form_schemas() -> Vec<serde_json::Value> {
    ["Config", "CreateAutomationJob", "EnvironmentDefinition"]
        .iter()
        .map(|name| inline_for(name).unwrap())
        .collect()
}

/// Every property named `*Ms` in `schema`, with the path to it.
fn millisecond_fields(
    schema: &serde_json::Value,
    at: &str,
    out: &mut Vec<(String, serde_json::Value)>,
) {
    match schema {
        serde_json::Value::Object(map) => {
            if let Some(serde_json::Value::Object(props)) = map.get("properties") {
                for (name, prop) in props {
                    if name.ends_with("Ms") {
                        out.push((format!("{at}/{name}"), prop.clone()));
                    }
                }
            }
            for (key, value) in map {
                millisecond_fields(value, &format!("{at}/{key}"), out);
            }
        }
        serde_json::Value::Array(items) => {
            for (i, value) in items.iter().enumerate() {
                millisecond_fields(value, &format!("{at}/{i}"), out);
            }
        }
        _ => {}
    }
}

#[test]
fn a_millisecond_field_is_shown_in_a_unit_people_type() {
    let mut fields = Vec::new();
    for schema in form_schemas() {
        millisecond_fields(&schema, "", &mut fields);
    }
    assert!(fields.len() > 3, "{}", fields.len());
    let bare: Vec<_> = fields
        .into_iter()
        .filter(|(_, field)| {
            let shown = field.get("x-darkwire-scale").is_some()
                || field.get("x-darkwire-instant").is_some();
            !shown || field.get("x-darkwire-label").is_none()
        })
        .map(|(at, _)| at)
        .collect();
    assert_eq!(bare, Vec::<String>::new(), "no label and scale");
}

#[test]
fn every_label_and_help_names_a_web_key() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../packages/i18n/locales/en/web.json"
    );
    let web: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let mut keys = Vec::new();
    for schema in form_schemas() {
        annotations(&schema, "x-darkwire-label", &mut keys);
        annotations(&schema, "x-darkwire-help", &mut keys);
    }
    assert!(keys.len() > 20, "the forms are labelled: {}", keys.len());
    for key in keys {
        let key = key.as_str().unwrap();
        let found = key.split('.').try_fold(&web, |node, part| node.get(part));
        assert!(
            found.is_some_and(serde_json::Value::is_string),
            "{key} is not in web.json"
        );
    }
}

#[test]
fn every_choice_source_is_one_a_client_knows() {
    const SOURCES: &[&str] = &[
        "agents",
        "providers",
        "models",
        "tools",
        "environments",
        "workspaces",
        "timezones",
        "locales",
    ];
    let mut found = Vec::new();
    for schema in form_schemas() {
        annotations(&schema, "x-darkwire-options", &mut found);
    }
    assert!(!found.is_empty());
    for source in found {
        assert!(SOURCES.contains(&source.as_str().unwrap()), "{source}");
    }
}
