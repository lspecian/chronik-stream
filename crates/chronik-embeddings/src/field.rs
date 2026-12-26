//! What text of a record is embedded (`vector.field`).
//!
//! One function for every path that embeds a record: the hot (near-real-time)
//! index at produce time and the indexer when it archives. Up to v2.23.11 the
//! hot path embedded the whole value whatever the topic said, so a fresh record
//! was embedded from other text than the same record once archived.

/// The text of a record that `field` names, `None` when it has none (or it is
/// empty):
/// - `"value"` (and any name not listed here): the value, as UTF-8;
/// - `"key"`: the key, as UTF-8;
/// - `"$.path.to.field"`: that field of the value, parsed as JSON (`[n]`
///   indexes an array); a string as it is, any other JSON value as its JSON
///   text.
pub fn text_to_embed(field: &str, key: Option<&[u8]>, value: Option<&[u8]>) -> Option<String> {
    let text = match field {
        "key" => key.and_then(|k| std::str::from_utf8(k).ok()).map(str::to_string),
        path if path.starts_with("$.") => value.and_then(|v| {
            let json: serde_json::Value = serde_json::from_slice(v).ok()?;
            json_path(&json, path)
        }),
        _ => value.and_then(|v| std::str::from_utf8(v).ok()).map(str::to_string),
    }?;
    (!text.is_empty()).then_some(text)
}

/// The value at a dot path (`$.a.b`, `$.items[0].content`) as text.
fn json_path(json: &serde_json::Value, path: &str) -> Option<String> {
    let path = path.strip_prefix("$.")?;
    let mut current = json;
    for part in path.split('.') {
        if let Some(bracket) = part.find('[') {
            let name = &part[..bracket];
            let index: usize = part[bracket + 1..].strip_suffix(']')?.parse().ok()?;
            current = current.get(name)?.get(index)?;
        } else {
            current = current.get(part)?;
        }
    }
    Some(match current {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of_value(field: &str, json: serde_json::Value) -> Option<String> {
        text_to_embed(field, None, Some(json.to_string().as_bytes()))
    }

    #[test]
    fn value_and_key() {
        assert_eq!(text_to_embed("value", None, Some(b"Hello, world!")).as_deref(), Some("Hello, world!"));
        assert_eq!(text_to_embed("key", Some(b"my-key"), Some(b"my-value")).as_deref(), Some("my-key"));
        assert_eq!(text_to_embed("anything", None, Some(b"v")).as_deref(), Some("v"), "unknown names read the value");
    }

    #[test]
    fn nothing_to_embed() {
        assert_eq!(text_to_embed("value", None, None), None);
        assert_eq!(text_to_embed("value", None, Some(b"")), None, "empty");
        assert_eq!(text_to_embed("key", None, Some(b"v")), None, "no key");
        assert_eq!(text_to_embed("value", None, Some(&[0xff, 0xfe])), None, "not UTF-8");
        assert_eq!(text_to_embed("$.message", None, Some(b"not json")), None);
        assert_eq!(of_value("$.nonexistent", serde_json::json!({"message": "Hello"})), None);
        assert_eq!(of_value("$.message", serde_json::json!({"message": ""})), None, "empty field");
    }

    #[test]
    fn json_paths() {
        assert_eq!(of_value("$.message", serde_json::json!({"message": "Hello from JSON!"})).as_deref(), Some("Hello from JSON!"));
        assert_eq!(of_value("$.data.text", serde_json::json!({"data": {"text": "Nested value"}})).as_deref(), Some("Nested value"));
        let items = serde_json::json!({"items": [{"content": "First"}, {"content": "Second"}]});
        assert_eq!(of_value("$.items[0].content", items.clone()).as_deref(), Some("First"));
        assert_eq!(of_value("$.items[1].content", items).as_deref(), Some("Second"));
        assert_eq!(of_value("$.count", serde_json::json!({"count": 42})).as_deref(), Some("42"));
        assert_eq!(of_value("$.active", serde_json::json!({"active": true})).as_deref(), Some("true"));
        assert_eq!(of_value("$.obj", serde_json::json!({"obj": {"a": 1}})).as_deref(), Some(r#"{"a":1}"#));
    }
}
