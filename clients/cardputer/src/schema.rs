//! Settings as the server's JSON Schema describes them: what kind of field
//! a node is, what it is called, and the patch that writes an edit.
//!
//! Every subschema arrives inline (`GET /api/settings/schema`), so a node
//! is read where it stands. `x-darkwire-*` keys annotate it; see
//! `docs/api.md`.

use serde_json::{Map, Value};

/// What a form shows for a node, and how it is edited.
#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    /// Named fields: one row each, a page of its own.
    Object,
    /// Entries under keys the user chooses.
    Map,
    /// An ordered list.
    List,
    /// On or off.
    Bool,
    /// One of these words.
    Choice(Vec<String>),
    /// A whole number in a range.
    Integer {
        /// The least it may be.
        min: Option<f64>,
        /// The most it may be.
        max: Option<f64>,
    },
    /// A number in a range.
    Number {
        /// The least it may be.
        min: Option<f64>,
        /// The most it may be.
        max: Option<f64>,
    },
    /// Text.
    Text,
    /// One of several shapes, each naming itself in a tag field: these
    /// tags, in the schema's order.
    Union(Vec<String>),
    /// Anything else: shown, not edited here.
    Other,
}

/// The node a nullable or one-member union stands for.
pub fn unwrap(schema: &Value) -> &Value {
    for key in ["oneOf", "anyOf"] {
        if let Some(members) = schema.get(key).and_then(Value::as_array) {
            let real: Vec<&Value> = members.iter().filter(|m| !is_null(m)).collect();
            if let [one] = real.as_slice() {
                return unwrap(one);
            }
        }
    }
    schema
}

fn is_null(schema: &Value) -> bool {
    schema.get("type").and_then(Value::as_str) == Some("null")
}

/// What kind of field `schema` is.
pub fn kind(schema: &Value) -> Kind {
    let node = unwrap(schema);
    if let Some(tags) = tags(node) {
        return Kind::Union(tags);
    }
    if let Some(words) = choices(node) {
        return Kind::Choice(words);
    }
    let bound = |key| node.get(key).and_then(Value::as_f64);
    match node.get("type").and_then(Value::as_str) {
        Some("object") if node.get("properties").is_some() => Kind::Object,
        Some("object")
            if node
                .get("additionalProperties")
                .is_some_and(Value::is_object) =>
        {
            Kind::Map
        }
        Some("array") => Kind::List,
        Some("boolean") => Kind::Bool,
        Some("integer") => Kind::Integer {
            min: bound("minimum"),
            max: bound("maximum"),
        },
        Some("number") => Kind::Number {
            min: bound("minimum"),
            max: bound("maximum"),
        },
        Some("string") => Kind::Text,
        _ => Kind::Other,
    }
}

/// The words an enum, or a union of constants, allows.
fn choices(node: &Value) -> Option<Vec<String>> {
    if let Some(words) = node.get("enum").and_then(Value::as_array) {
        return Some(
            words
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
        );
    }
    let members = node
        .get("oneOf")
        .or_else(|| node.get("anyOf"))?
        .as_array()?;
    members
        .iter()
        .map(|m| m.get("const").and_then(Value::as_str).map(str::to_owned))
        .collect()
}

fn members(node: &Value) -> Option<&Vec<Value>> {
    node.get("oneOf").or_else(|| node.get("anyOf"))?.as_array()
}

fn tag_of<'a>(member: &'a Value, field: &str) -> Option<&'a str> {
    member.get("properties")?.get(field)?.get("const")?.as_str()
}

/// The field a union's members are told apart by: one every member fixes
/// to a constant of its own.
pub fn tag_field(schema: &Value) -> Option<&str> {
    let members = members(unwrap(schema))?;
    let (field, _) = members
        .first()?
        .get("properties")?
        .as_object()?
        .iter()
        .find(|(_, p)| p.get("const").is_some_and(Value::is_string))?;
    members
        .iter()
        .all(|m| tag_of(m, field).is_some())
        .then_some(field.as_str())
}

fn tags(node: &Value) -> Option<Vec<String>> {
    let field = tag_field(node)?;
    members(node)?
        .iter()
        .map(|m| tag_of(m, field).map(str::to_owned))
        .collect()
}

/// The member of a union whose tag is `tag`.
pub fn member<'a>(schema: &'a Value, tag: &str) -> Option<&'a Value> {
    let field = tag_field(schema)?;
    members(unwrap(schema))?
        .iter()
        .find(|m| tag_of(m, field) == Some(tag))
}

/// A union's first member.
pub fn member_first(schema: &Value) -> Option<&Value> {
    members(unwrap(schema))?.first()
}

/// The fields an object node requires.
pub fn required(schema: &Value) -> Vec<&str> {
    unwrap(schema)
        .get("required")
        .and_then(Value::as_array)
        .map(|r| r.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// An instant as it is shown and typed: `2026-12-24 09:00` in `zone`.
pub fn instant_text(ms: i64, zone: &str) -> String {
    darkwire_i18n::zoned_input_value(ms, zone).replacen('T', " ", 1)
}

/// A date and time typed in `zone`, as an instant in ms. `None` when it is
/// not one, or names a time the zone skipped.
pub fn instant_from(text: &str, zone: &str) -> Option<i64> {
    let text = text.trim();
    let text = match text.as_bytes().get(10) {
        Some(b' ') => format!("{}T{}", &text[..10], text[11..].trim_start()),
        _ => text.to_owned(),
    };
    darkwire_i18n::instant_from_zoned_input(&text, zone)
}

/// The schema of `field` inside an object or map node.
pub fn child<'a>(schema: &'a Value, field: &str) -> Option<&'a Value> {
    let node = unwrap(schema);
    node.get("properties")
        .and_then(|p| p.get(field))
        .or_else(|| node.get("additionalProperties").filter(|v| v.is_object()))
}

/// An object node's fields, in the schema's order.
pub fn fields(schema: &Value) -> Vec<(&str, &Value)> {
    unwrap(schema)
        .get("properties")
        .and_then(Value::as_object)
        .map(|p| p.iter().map(|(k, v)| (k.as_str(), v)).collect())
        .unwrap_or_default()
}

/// A string annotation on a node.
pub fn note<'a>(schema: &'a Value, key: &str) -> Option<&'a str> {
    unwrap(schema).get(key).and_then(Value::as_str)
}

/// Whether a patch sends this node whole.
pub fn replaced(schema: &Value) -> bool {
    note(schema, "x-darkwire-patch") == Some("replace")
}

/// `camelCase` as words: `maxOutputTokens` reads "Max output tokens".
pub fn readable(field: &str) -> String {
    let mut out = String::with_capacity(field.len() + 4);
    for (i, c) in field.chars().enumerate() {
        if i == 0 {
            out.extend(c.to_uppercase());
        } else if c.is_uppercase() {
            out.push(' ');
            out.extend(c.to_lowercase());
        } else if c == '_' || c == '-' {
            out.push(' ');
        } else {
            out.push(c);
        }
    }
    out
}

/// What changed from `before` to `after`, as a patch for this node: only
/// the leaves that moved, except under a node sent whole. A key gone from
/// a map is `null`, which deletes it where the server allows that. `None`
/// when nothing changed.
pub fn diff(schema: &Value, before: &Value, after: &Value) -> Option<Value> {
    if before == after {
        return None;
    }
    let (Value::Object(old), Value::Object(new)) = (before, after) else {
        return Some(after.clone());
    };
    if replaced(schema) || !matches!(kind(schema), Kind::Object | Kind::Map) {
        return Some(after.clone());
    }
    let mut out = Map::new();
    for (key, value) in new {
        let below = child(schema, key).unwrap_or(&Value::Null);
        if let Some(change) = diff(below, old.get(key).unwrap_or(&Value::Null), value) {
            out.insert(key.clone(), change);
        }
    }
    for key in old.keys().filter(|k| !new.contains_key(*k)) {
        out.insert(key.clone(), Value::Null);
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

/// `value` placed at a JSON Pointer's path from the root.
pub fn at_path(path: &str, value: Value) -> Value {
    let keys: Vec<String> = segments(path).collect();
    keys.into_iter().rev().fold(value, |inner, key| {
        let mut map = Map::new();
        map.insert(key, inner);
        Value::Object(map)
    })
}

/// A JSON Pointer one key deeper.
pub fn join(path: &str, key: &str) -> String {
    format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"))
}

/// The subschema a JSON Pointer reaches: a map key reaches the map's value
/// schema, an array index its items, and a union is searched member by
/// member. The server walks the same way.
pub fn at<'a>(schema: &'a Value, pointer: &str) -> Option<&'a Value> {
    segments(pointer).try_fold(schema, |node, segment| step(node, &segment))
}

fn step<'a>(node: &'a Value, segment: &str) -> Option<&'a Value> {
    if let Some(found) = node.get("properties").and_then(|p| p.get(segment)) {
        return Some(found);
    }
    if let Some(values) = node.get("additionalProperties").filter(|v| v.is_object()) {
        return Some(values);
    }
    if segment.parse::<usize>().is_ok()
        && let Some(items) = node.get("items")
    {
        return Some(items);
    }
    ["oneOf", "anyOf", "allOf"]
        .iter()
        .filter_map(|key| node.get(*key).and_then(Value::as_array))
        .flatten()
        .find_map(|member| step(member, segment))
}

fn segments(pointer: &str) -> impl Iterator<Item = String> + '_ {
    pointer
        .split('/')
        .skip(1)
        .map(|segment| segment.replace("~1", "/").replace("~0", "~"))
}

/// Writes `value` at `pointer` inside `root`, making the objects on the
/// way. An index past an array's end appends.
pub fn put(root: &mut Value, pointer: &str, value: Value) {
    let keys: Vec<String> = segments(pointer).collect();
    let Some((last, parents)) = keys.split_last() else {
        *root = value;
        return;
    };
    let mut node = root;
    for key in parents {
        node = match node {
            Value::Array(items) => match key.parse::<usize>().ok().and_then(|i| items.get_mut(i)) {
                Some(item) => item,
                None => return,
            },
            other => {
                if !other.is_object() {
                    *other = Value::Object(Map::new());
                }
                let Value::Object(map) = other else { return };
                map.entry(key.clone()).or_insert(Value::Null)
            }
        };
    }
    match node {
        Value::Array(items) => match last.parse::<usize>() {
            Ok(i) if i < items.len() => items[i] = value,
            Ok(_) => items.push(value),
            Err(_) => {}
        },
        other => {
            if !other.is_object() {
                *other = Value::Object(Map::new());
            }
            if let Value::Object(map) = other {
                map.insert(last.clone(), value);
            }
        }
    }
}

/// Takes what is at `pointer` out of `root`: a map entry or a list item.
pub fn remove(root: &mut Value, pointer: &str) -> Option<Value> {
    let (parent, last) = pointer.rsplit_once('/')?;
    let last = last.replace("~1", "/").replace("~0", "~");
    match root.pointer_mut(parent)? {
        Value::Object(map) => map.shift_remove(&last),
        Value::Array(items) => {
            let i = last.parse::<usize>().ok().filter(|i| *i < items.len())?;
            Some(items.remove(i))
        }
        _ => None,
    }
}
