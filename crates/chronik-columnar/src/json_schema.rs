//! JSON Schema Inference for Columnar Storage
//!
//! Automatically infers Arrow schema from JSON message values, enabling
//! typed columns instead of raw `_value` binary blobs.
//!
//! ## Usage
//!
//! ```rust,ignore
//! let schema = InferredJsonSchema::infer(&values, 64)?;
//! let fields = schema.to_arrow_fields();
//! // fields: [Field("user_id", Int64), Field("name", Utf8), ...]
//! ```

use std::collections::BTreeMap;

use arrow_schema::{DataType, Field};
use serde_json::Value;

/// Maximum number of JSON fields to include in the inferred schema.
const DEFAULT_MAX_FIELDS: usize = 64;

/// Inferred type for a JSON field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonFieldType {
    /// JSON string → Arrow Utf8
    String,
    /// JSON integer → Arrow Int64
    Int64,
    /// JSON float → Arrow Float64
    Float64,
    /// JSON boolean → Arrow Boolean
    Boolean,
    /// Nested object → serialized as Arrow Utf8 (JSON string)
    Object,
    /// Array → serialized as Arrow Utf8 (JSON string)
    Array,
    /// Only JSON nulls so far: no type yet, and no column in Parquet.
    Null,
}

impl JsonFieldType {
    /// Convert to Arrow DataType.
    pub fn to_arrow_type(&self) -> DataType {
        match self {
            JsonFieldType::String => DataType::Utf8,
            JsonFieldType::Int64 => DataType::Int64,
            JsonFieldType::Float64 => DataType::Float64,
            JsonFieldType::Boolean => DataType::Boolean,
            JsonFieldType::Object => DataType::Utf8,
            JsonFieldType::Array => DataType::Utf8,
            JsonFieldType::Null => DataType::Null,
        }
    }

    /// The type of a field seen as `self` in some records and as `other` in
    /// others: what [`SeenKinds::decide`] says of both together, so the
    /// order they are joined in does not matter.
    fn join(&self, other: &Self) -> Self {
        use JsonFieldType::*;
        match (self, other) {
            (a, b) if a == b => a.clone(),
            (Null, x) | (x, Null) => x.clone(),
            (Int64 | Float64, Float64) | (Float64, Int64) => Float64,
            (n @ (Int64 | Float64), Object | Array) | (Object | Array, n @ (Int64 | Float64)) => n.clone(),
            (Object, Array) | (Array, Object) => Object,
            _ => String,
        }
    }
}

/// The kinds of value one field held across a sample. The field's type is
/// decided from the whole set once the sample is read ([`SeenKinds::decide`]),
/// so it does not depend on the order records arrive in (#218: a pairwise
/// widening made a metrics `value` that is a number for most records and an
/// object for histograms text when a histogram came first, and a number when
/// numbers did).
#[derive(Debug, Clone, Copy, Default)]
struct SeenKinds {
    int: bool,
    float: bool,
    boolean: bool,
    string: bool,
    object: bool,
    array: bool,
}

impl SeenKinds {
    /// Note one value, given as its JSON text (from its first byte, so a
    /// record's nested values are never parsed). A JSON `null` says nothing
    /// about the type: the field is still counted as present, and nullable
    /// columns hold it as NULL.
    fn note(&mut self, raw: &str) {
        let raw = raw.trim();
        match raw.as_bytes().first() {
            Some(b'{') => self.object = true,
            Some(b'[') => self.array = true,
            Some(b'"') => self.string = true,
            Some(b't') | Some(b'f') => self.boolean = true,
            Some(b'n') | None => {}
            Some(_) if raw.parse::<i64>().is_ok() || raw.parse::<u64>().is_ok() => self.int = true,
            Some(_) => self.float = true,
        }
    }

    /// The field's type. Numbers win over objects and arrays: a field that is
    /// a number in some records and a structure in others (a metric's value:
    /// a gauge's number, a histogram's buckets) is numeric, its structured
    /// values NULL, so it sums and averages whatever the sample held first.
    /// Any other mix is text, which holds every value. Only nulls: no type.
    fn decide(&self) -> JsonFieldType {
        let number = self.int || self.float;
        let composite = self.object || self.array;
        if number && !self.string && !self.boolean {
            return if self.float { JsonFieldType::Float64 } else { JsonFieldType::Int64 };
        }
        if self.boolean && !number && !self.string && !composite {
            return JsonFieldType::Boolean;
        }
        if !number && !composite && !self.string && !self.boolean {
            return JsonFieldType::Null;
        }
        if composite && !number && !self.string && !self.boolean {
            return if self.array && !self.object { JsonFieldType::Array } else { JsonFieldType::Object };
        }
        JsonFieldType::String
    }
}

/// Inferred field: name, type, and nullability.
#[derive(Debug, Clone)]
pub struct InferredField {
    pub name: String,
    pub field_type: JsonFieldType,
    pub nullable: bool,
    /// How many samples had this field present.
    pub occurrence_count: usize,
}

/// Schema inferred from JSON message values.
#[derive(Debug, Clone)]
pub struct InferredJsonSchema {
    pub fields: Vec<InferredField>,
}

impl InferredJsonSchema {
    /// Infer the top-level fields and their types from every one of `values`
    /// that is a JSON object (others are skipped). Each value's top level is
    /// read, its nested values only by their first byte, so a whole flush is
    /// cheap to infer from. It used to read a sample of 100, and the stored
    /// types are permanent: a field that is a number in three records out of
    /// four was stored as an object when the sample held only the fourth
    /// (#218).
    ///
    /// `max_fields` limits the number of top-level fields included.
    pub fn infer(values: &[&[u8]], max_fields: usize) -> Option<Self> {
        let max_fields = if max_fields == 0 { DEFAULT_MAX_FIELDS } else { max_fields };
        if values.is_empty() {
            return None;
        }

        // Track: field_name → (kinds of value seen, occurrence_count)
        let mut field_map: BTreeMap<String, (SeenKinds, usize)> = BTreeMap::new();
        let mut valid_samples = 0usize;

        for value in values {
            // Not JSON, or not an object (an array, a string, ...): skipped.
            let Ok(obj) = serde_json::from_slice::<std::collections::HashMap<String, &serde_json::value::RawValue>>(value)
            else {
                continue;
            };

            valid_samples += 1;

            for (key, val) in obj {
                let (kinds, count) = field_map.entry(key).or_default();
                kinds.note(val.get());
                *count += 1;
            }
        }

        if valid_samples == 0 || field_map.is_empty() {
            return None;
        }

        // Sort by occurrence (descending), then alphabetically for stability
        let mut fields: Vec<InferredField> = field_map
            .into_iter()
            .map(|(name, (kinds, occurrence_count))| InferredField {
                nullable: occurrence_count < valid_samples,
                name,
                field_type: kinds.decide(),
                occurrence_count,
            })
            .collect();

        fields.sort_by(|a, b| {
            b.occurrence_count
                .cmp(&a.occurrence_count)
                .then(a.name.cmp(&b.name))
        });
        fields.truncate(max_fields);

        Some(InferredJsonSchema { fields })
    }

    /// The schema of the records of both, as if inferred from them together.
    pub fn joined(mut self, other: &InferredJsonSchema, max_fields: usize) -> Self {
        let max_fields = if max_fields == 0 { DEFAULT_MAX_FIELDS } else { max_fields };
        for f in &other.fields {
            let room = self.fields.len() < max_fields;
            match self.fields.iter_mut().find(|e| e.name == f.name) {
                Some(e) => {
                    e.field_type = e.field_type.join(&f.field_type);
                    e.nullable |= f.nullable;
                    e.occurrence_count += f.occurrence_count;
                }
                None if room => self.fields.push(InferredField { nullable: true, ..f.clone() }),
                None => {}
            }
        }
        self
    }

    /// This (stored) schema after records of `newer` arrived, or `None` when
    /// they change nothing: new fields are appended, up to `max_fields` in
    /// all, and a known field's type widens to hold both (#237): one seen
    /// only as null takes the first type seen, a structure gives way to
    /// numbers, integers to floats. The one mix not followed is a number or
    /// boolean column meeting text: it keeps its type and reads the text as
    /// NULL, so one odd record does not turn a column that is being summed
    /// into text. Segments written under the earlier type read the field from
    /// `_value` instead (`live_parquet`).
    pub fn widened_by(&self, newer: &InferredJsonSchema, max_fields: usize) -> Option<Self> {
        use JsonFieldType::*;
        let mut out = self.clone().joined(newer, max_fields);
        for (after, before) in out.fields.iter_mut().zip(&self.fields) {
            if after.field_type == String && matches!(before.field_type, Int64 | Float64 | Boolean) {
                after.field_type = before.field_type.clone();
            }
            after.nullable = before.nullable;
        }
        let changed = out.fields.len() > self.fields.len()
            || out.fields.iter().zip(&self.fields).any(|(a, b)| a.field_type != b.field_type);
        changed.then_some(out)
    }

    /// Convert to Arrow fields for schema extension.
    pub fn to_arrow_fields(&self) -> Vec<Field> {
        self.fields
            .iter()
            .map(|f| Field::new(&f.name, f.field_type.to_arrow_type(), f.nullable))
            .collect()
    }

    /// Serialize to a compact JSON string for storage in topic config.
    pub fn to_config_string(&self) -> String {
        let entries: Vec<String> = self
            .fields
            .iter()
            .map(|f| {
                let type_str = match f.field_type {
                    JsonFieldType::String => "string",
                    JsonFieldType::Int64 => "int64",
                    JsonFieldType::Float64 => "float64",
                    JsonFieldType::Boolean => "boolean",
                    JsonFieldType::Object => "object",
                    JsonFieldType::Array => "array",
                    JsonFieldType::Null => "null",
                };
                format!(
                    "{}:{}{}",
                    f.name,
                    type_str,
                    if f.nullable { "?" } else { "" }
                )
            })
            .collect();
        entries.join(",")
    }

    /// Parse from config string (reverse of `to_config_string`).
    pub fn from_config_string(s: &str) -> Option<Self> {
        if s.is_empty() {
            return None;
        }

        let mut fields = Vec::new();
        for entry in s.split(',') {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            let (name_and_type, nullable) = match entry.strip_suffix('?') {
                Some(stripped) => (stripped, true),
                None => (entry, false),
            };

            let parts: Vec<&str> = name_and_type.splitn(2, ':').collect();
            if parts.len() != 2 {
                continue;
            }

            let field_type = match parts[1] {
                "string" => JsonFieldType::String,
                "int64" => JsonFieldType::Int64,
                "float64" => JsonFieldType::Float64,
                "boolean" => JsonFieldType::Boolean,
                "object" => JsonFieldType::Object,
                "array" => JsonFieldType::Array,
                "null" => JsonFieldType::Null,
                _ => continue,
            };

            fields.push(InferredField {
                name: parts[0].to_string(),
                field_type,
                nullable,
                occurrence_count: 0,
            });
        }

        if fields.is_empty() {
            None
        } else {
            Some(InferredJsonSchema { fields })
        }
    }
}

/// Extract a JSON field value as a string, int, float, or bool from raw bytes.
///
/// Returns `None` if the value is not valid JSON or the field is missing.
pub fn extract_json_field(value: &[u8], field_name: &str) -> Option<Value> {
    let parsed: Value = serde_json::from_slice(value).ok()?;
    parsed.get(field_name).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_infer_basic_types() {
        let records: Vec<&[u8]> = vec![
            br#"{"name":"Alice","age":30,"score":9.5,"active":true}"#,
            br#"{"name":"Bob","age":25,"score":8.0,"active":false}"#,
        ];
        let schema = InferredJsonSchema::infer(&records, 64).unwrap();
        assert_eq!(schema.fields.len(), 4);

        let by_name: BTreeMap<_, _> = schema.fields.iter().map(|f| (f.name.as_str(), f)).collect();
        assert_eq!(by_name["name"].field_type, JsonFieldType::String);
        assert_eq!(by_name["age"].field_type, JsonFieldType::Int64);
        assert_eq!(by_name["score"].field_type, JsonFieldType::Float64);
        assert_eq!(by_name["active"].field_type, JsonFieldType::Boolean);

        // All fields present in all samples → not nullable
        for field in &schema.fields {
            assert!(!field.nullable);
        }
    }

    #[test]
    fn test_infer_nullable_fields() {
        let records: Vec<&[u8]> = vec![
            br#"{"name":"Alice","age":30}"#,
            br#"{"name":"Bob"}"#,
        ];
        let schema = InferredJsonSchema::infer(&records, 64).unwrap();

        let by_name: BTreeMap<_, _> = schema.fields.iter().map(|f| (f.name.as_str(), f)).collect();
        assert!(!by_name["name"].nullable); // Present in all
        assert!(by_name["age"].nullable); // Missing in second record
    }

    #[test]
    fn test_infer_type_widening() {
        let records: Vec<&[u8]> = vec![
            br#"{"value":42}"#,      // Int64
            br#"{"value":3.14}"#,    // Float64 → widens to Float64
        ];
        let schema = InferredJsonSchema::infer(&records, 64).unwrap();
        assert_eq!(schema.fields[0].field_type, JsonFieldType::Float64);
    }

    #[test]
    fn test_infer_nested_objects_and_arrays() {
        let records: Vec<&[u8]> = vec![
            br#"{"user":{"id":1},"tags":["a","b"],"name":"test"}"#,
        ];
        let schema = InferredJsonSchema::infer(&records, 64).unwrap();

        let by_name: BTreeMap<_, _> = schema.fields.iter().map(|f| (f.name.as_str(), f)).collect();
        assert_eq!(by_name["user"].field_type, JsonFieldType::Object);
        assert_eq!(by_name["tags"].field_type, JsonFieldType::Array);
        assert_eq!(by_name["name"].field_type, JsonFieldType::String);
    }

    #[test]
    fn test_infer_skips_non_json() {
        let records: Vec<&[u8]> = vec![
            b"not json at all",
            br#"{"name":"Alice"}"#,
            b"12345",
        ];
        let schema = InferredJsonSchema::infer(&records, 64).unwrap();
        assert_eq!(schema.fields.len(), 1);
        assert_eq!(schema.fields[0].name, "name");
    }

    #[test]
    fn test_infer_all_non_json_returns_none() {
        let records: Vec<&[u8]> = vec![b"binary data", b"\x00\x01\x02"];
        assert!(InferredJsonSchema::infer(&records, 64).is_none());
    }

    #[test]
    fn test_infer_empty_returns_none() {
        let records: Vec<&[u8]> = vec![];
        assert!(InferredJsonSchema::infer(&records, 64).is_none());
    }

    #[test]
    fn test_max_fields_truncation() {
        // Create JSON with 10 fields
        let json = br#"{"a":1,"b":2,"c":3,"d":4,"e":5,"f":6,"g":7,"h":8,"i":9,"j":10}"#;
        let records: Vec<&[u8]> = vec![json.as_ref()];
        let schema = InferredJsonSchema::infer(&records, 5).unwrap();
        assert_eq!(schema.fields.len(), 5);
    }

    #[test]
    fn test_to_arrow_fields() {
        let records: Vec<&[u8]> = vec![
            br#"{"name":"Alice","age":30,"score":9.5}"#,
        ];
        let schema = InferredJsonSchema::infer(&records, 64).unwrap();
        let fields = schema.to_arrow_fields();

        assert_eq!(fields.len(), 3);
        let by_name: BTreeMap<_, _> = fields.iter().map(|f| (f.name().as_str(), f)).collect();
        assert_eq!(*by_name["name"].data_type(), DataType::Utf8);
        assert_eq!(*by_name["age"].data_type(), DataType::Int64);
        assert_eq!(*by_name["score"].data_type(), DataType::Float64);
    }

    #[test]
    fn test_config_string_roundtrip() {
        let records: Vec<&[u8]> = vec![
            br#"{"name":"Alice","age":30,"score":9.5,"active":true}"#,
            br#"{"name":"Bob","age":25}"#,
        ];
        let schema = InferredJsonSchema::infer(&records, 64).unwrap();
        let config_str = schema.to_config_string();
        let restored = InferredJsonSchema::from_config_string(&config_str).unwrap();

        assert_eq!(schema.fields.len(), restored.fields.len());
        for (orig, rest) in schema.fields.iter().zip(restored.fields.iter()) {
            assert_eq!(orig.name, rest.name);
            assert_eq!(orig.field_type, rest.field_type);
            assert_eq!(orig.nullable, rest.nullable);
        }
    }

    #[test]
    fn test_from_config_string_empty() {
        assert!(InferredJsonSchema::from_config_string("").is_none());
    }

    #[test]
    fn test_extract_json_field() {
        let value = br#"{"name":"Alice","age":30}"#;
        assert_eq!(
            extract_json_field(value, "name"),
            Some(Value::String("Alice".to_string()))
        );
        assert_eq!(
            extract_json_field(value, "age"),
            Some(Value::Number(30.into()))
        );
        assert_eq!(extract_json_field(value, "missing"), None);
        assert_eq!(extract_json_field(b"not json", "name"), None);
    }

    #[test]
    fn test_null_field_handling() {
        let records: Vec<&[u8]> = vec![
            br#"{"name":"Alice","value":null}"#,
            br#"{"name":"Bob","value":"hello"}"#,
        ];
        let schema = InferredJsonSchema::infer(&records, 64).unwrap();
        let by_name: BTreeMap<_, _> = schema.fields.iter().map(|f| (f.name.as_str(), f)).collect();
        // null says nothing; the other value decides
        assert_eq!(by_name["value"].field_type, JsonFieldType::String);
    }

    fn type_of(records: &[&[u8]], field: &str) -> JsonFieldType {
        let schema = InferredJsonSchema::infer(records, 64).unwrap();
        schema.fields.iter().find(|f| f.name == field).unwrap().field_type.clone()
    }

    /// #218: a metrics `value` that is a number for gauges and an object for
    /// histograms is numeric whichever arrives first.
    #[test]
    fn numbers_and_objects_are_numeric_in_any_order() {
        let gauge: &[u8] = br#"{"name":"cpu","value":42.5}"#;
        let counter: &[u8] = br#"{"name":"req","value":7}"#;
        let histogram: &[u8] = br#"{"name":"lat","value":{"count":3,"sum":1.5,"buckets":[1,2]}}"#;
        let list: &[u8] = br#"{"name":"q","value":[0.5,0.9]}"#;
        for order in [
            vec![histogram, gauge, counter, list],
            vec![gauge, histogram, list, counter],
            vec![list, counter, histogram, gauge],
        ] {
            assert_eq!(type_of(&order, "value"), JsonFieldType::Float64, "{order:?}");
        }
        assert_eq!(type_of(&[histogram, counter], "value"), JsonFieldType::Int64);
        assert_eq!(type_of(&[counter, histogram], "value"), JsonFieldType::Int64);
    }

    /// A null says nothing about the type: it used to make the field text.
    #[test]
    fn a_null_does_not_decide_the_type() {
        let n: &[u8] = br#"{"v":null}"#;
        let one: &[u8] = br#"{"v":1}"#;
        let half: &[u8] = br#"{"v":0.5}"#;
        assert_eq!(type_of(&[n, one], "v"), JsonFieldType::Int64);
        assert_eq!(type_of(&[one, n, half], "v"), JsonFieldType::Float64);
        assert_eq!(type_of(&[n, br#"{"v":true}"#.as_slice()], "v"), JsonFieldType::Boolean);
        assert_eq!(type_of(&[n, n], "v"), JsonFieldType::Null);
    }

    /// Every other mix is text, and the decision is the same in every order.
    #[test]
    fn other_mixes_are_text_in_any_order() {
        let s: &[u8] = br#"{"v":"x"}"#;
        let i: &[u8] = br#"{"v":1}"#;
        let b: &[u8] = br#"{"v":true}"#;
        let o: &[u8] = br#"{"v":{"a":1}}"#;
        let a: &[u8] = br#"{"v":[1]}"#;
        for set in [vec![s, i], vec![b, i], vec![b, o], vec![s, o], vec![s, i, o], vec![b, i, a]] {
            let mut rev = set.clone();
            rev.reverse();
            assert_eq!(type_of(&set, "v"), JsonFieldType::String, "{set:?}");
            assert_eq!(type_of(&rev, "v"), JsonFieldType::String, "{rev:?}");
        }
        assert_eq!(type_of(&[o, a], "v"), JsonFieldType::Object);
        assert_eq!(type_of(&[a, o], "v"), JsonFieldType::Object);
        assert_eq!(type_of(&[a, a], "v"), JsonFieldType::Array);
    }
}

#[cfg(test)]
mod extension_tests {
    use super::*;

    #[test]
    fn a_field_seen_later_is_appended_and_known_ones_keep_their_type() {
        let first = InferredJsonSchema::infer(&[br#"{"a":1,"b":"x"}"#.as_slice()], 64).unwrap();
        let later = InferredJsonSchema::infer(&[br#"{"a":"now text","c":true}"#.as_slice()], 64).unwrap();
        let grown = first.widened_by(&later, 64).unwrap();
        let got: Vec<(String, JsonFieldType, bool)> =
            grown.fields.iter().map(|f| (f.name.clone(), f.field_type.clone(), f.nullable)).collect();
        assert_eq!(got[0], ("a".into(), JsonFieldType::Int64, false));
        assert_eq!(got[2], ("c".into(), JsonFieldType::Boolean, true));
        assert!(grown.widened_by(&later, 64).is_none(), "nothing new the second time");
        assert!(first.widened_by(&later, 2).is_none(), "the cap holds");
    }

    /// #237: records split over any flushes, in any order, are typed as one
    /// flush of them all would be.
    #[test]
    fn joining_schemas_types_a_field_as_all_its_records_together() {
        let values: [&[u8]; 7] = [
            br#"{"v":null}"#, br#"{"v":1}"#, br#"{"v":0.5}"#, br#"{"v":true}"#,
            br#"{"v":"x"}"#, br#"{"v":{"a":1}}"#, br#"{"v":[1]}"#,
        ];
        let infer = |v: &[&[u8]]| InferredJsonSchema::infer(v, 64).unwrap();
        for a in values {
            for b in values {
                for c in values {
                    let whole = infer(&[a, b, c]).fields[0].field_type.clone();
                    let split = infer(&[a]).joined(&infer(&[b]), 64).joined(&infer(&[c]), 64);
                    assert_eq!(split.fields[0].field_type, whole, "{a:?} {b:?} {c:?}");
                }
            }
        }
    }

    #[test]
    fn a_stored_type_widens_but_a_number_never_becomes_text() {
        let widened = |stored: &str, new: &[u8]| {
            let new = InferredJsonSchema::infer(&[new], 64).unwrap();
            InferredJsonSchema::from_config_string(stored).unwrap().widened_by(&new, 64).map(|s| s.to_config_string())
        };
        assert_eq!(widened("v:object", br#"{"v":1.5}"#).as_deref(), Some("v:float64"));
        assert_eq!(widened("v:null?", br#"{"v":true}"#).as_deref(), Some("v:boolean?"));
        assert_eq!(widened("v:int64", br#"{"v":1.5}"#).as_deref(), Some("v:float64"));
        assert_eq!(widened("v:float64", br#"{"v":{"a":1}}"#), None);
        assert_eq!(widened("v:float64", br#"{"v":"n\/a"}"#), None);
        assert_eq!(widened("v:string", br#"{"v":1}"#), None);
        assert_eq!(widened("v:int64", br#"{"v":null}"#), None);
    }
}
