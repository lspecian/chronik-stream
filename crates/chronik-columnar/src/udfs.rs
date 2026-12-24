//! User-defined functions (UDFs) for SQL queries.
//!
//! Provides JSON extraction, binary decoding, and other utility functions.

use anyhow::Result;
use datafusion::arrow::array::{Array, ArrayRef, BinaryArray, BinaryViewArray, LargeBinaryArray, LargeStringArray, StringArray, StringViewArray};
use datafusion::arrow::datatypes::DataType;
use datafusion::logical_expr::{ColumnarValue, ScalarUDF, ScalarFunctionArgs, ScalarUDFImpl, Signature, TypeSignature, Volatility};
use datafusion::prelude::SessionContext;
use std::sync::Arc;

/// The bytes of any binary or text array at `idx`: a message value, or a
/// JSON text column (#244). `None` for NULL and for any other type.
fn get_binary_value(arr: &dyn Array, idx: usize) -> Option<&[u8]> {
    if arr.is_null(idx) {
        return None;
    }
    let any = arr.as_any();
    None.or_else(|| any.downcast_ref::<BinaryArray>().map(|a| a.value(idx)))
        .or_else(|| any.downcast_ref::<BinaryViewArray>().map(|a| a.value(idx)))
        .or_else(|| any.downcast_ref::<LargeBinaryArray>().map(|a| a.value(idx)))
        .or_else(|| any.downcast_ref::<StringViewArray>().map(|a| a.value(idx).as_bytes()))
        .or_else(|| any.downcast_ref::<StringArray>().map(|a| a.value(idx).as_bytes()))
        .or_else(|| any.downcast_ref::<LargeStringArray>().map(|a| a.value(idx).as_bytes()))
}

/// The length of an array [`get_binary_value`] reads, or an error naming the
/// type of one it does not. An untyped NULL column reads as NULLs.
fn get_binary_len(arr: &dyn Array) -> datafusion::error::Result<usize> {
    match arr.data_type() {
        DataType::Binary
        | DataType::BinaryView
        | DataType::LargeBinary
        | DataType::Utf8
        | DataType::Utf8View
        | DataType::LargeUtf8
        | DataType::Null => Ok(arr.len()),
        other => Err(datafusion::error::DataFusionError::Execution(format!("expected binary or text, got {other}"))),
    }
}

/// A text argument, whichever encoding it arrives in.
fn text_arg(arr: &ArrayRef) -> datafusion::error::Result<StringArray> {
    let text = datafusion::arrow::compute::cast(arr, &DataType::Utf8)?;
    text.as_any()
        .downcast_ref::<StringArray>()
        .cloned()
        .ok_or_else(|| datafusion::error::DataFusionError::Execution(format!("expected text, got {}", arr.data_type())))
}

/// Charge the running task for having parsed `rows` JSON messages.
///
/// A query's task gives its thread back, and ends if the query was cancelled,
/// once its tokio budget is spent, and DataFusion spends one unit of 128 per
/// batch. A batch whose messages are parsed for ten declared columns takes a
/// tenth of a second or more, so such a query went on for many seconds after
/// its client had left (#248). Parsing 512 messages counts as a unit here.
/// Does nothing outside a task.
fn charge_parsing(rows: usize) {
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    for _ in 0..rows.div_ceil(512) {
        match tokio::task::coop::poll_proceed(&mut cx) {
            std::task::Poll::Ready(unit) => unit.made_progress(),
            std::task::Poll::Pending => return, // spent: the task yields at its next batch
        }
    }
}

/// Register all custom UDFs with a SessionContext.
pub fn register_udfs(ctx: &SessionContext) -> Result<()> {
    ctx.register_udf(ScalarUDF::from(JsonExtractUdf::new()));
    ctx.register_udf(ScalarUDF::from(JsonExtractStringUdf::new()));
    ctx.register_udf(ScalarUDF::from(JsonExtractIntUdf::new()));
    ctx.register_udf(ScalarUDF::from(JsonExtractFloatUdf::new()));
    ctx.register_udf(ScalarUDF::from(DecodeUtf8Udf::new()));
    ctx.register_udf(ScalarUDF::from(DecodeBase64Udf::new()));
    ctx.register_udf(ScalarUDF::from(VectorDistanceUdf::new()));
    ctx.register_udf(ScalarUDF::from(RegexpMatchesUdf::new()));
    crate::partial_agg::register_partial_aggregates(ctx);
    for udf in json_project_udfs() {
        ctx.register_udf(ScalarUDF::from(udf));
    }
    Ok(())
}

/// Every match of a pattern, where DataFusion's `regexp_match` gives the
/// first (#240). `regexp_matches(text, pattern [, flags])` is a list of text:
/// per match, its capture groups in order (NULL for one that took no part),
/// or the whole match when the pattern has no group; empty when nothing
/// matches. Flags as `regexp_match`'s (`i`, `m`, `s`, `x`), and `g`, which
/// changes nothing here.
#[derive(Debug, PartialEq, Eq, Hash)]
struct RegexpMatchesUdf {
    signature: Signature,
}

impl RegexpMatchesUdf {
    fn new() -> Self {
        Self {
            signature: Signature::one_of(vec![TypeSignature::String(2), TypeSignature::String(3)], Volatility::Immutable),
        }
    }
}

impl ScalarUDFImpl for RegexpMatchesUdf {
    fn name(&self) -> &str {
        "regexp_matches"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> datafusion::error::Result<DataType> {
        Ok(DataType::new_list(DataType::Utf8, true))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> datafusion::error::Result<ColumnarValue> {
        use datafusion::arrow::array::{ListBuilder, StringBuilder};
        let scalar = args.args.iter().all(|a| matches!(a, ColumnarValue::Scalar(_)));
        let columns = args
            .args
            .iter()
            .map(|a| {
                let array = a.clone().into_array(if scalar { 1 } else { args.number_rows })?;
                Ok(datafusion::arrow::compute::cast(&array, &DataType::Utf8)?)
            })
            .collect::<datafusion::error::Result<Vec<ArrayRef>>>()?;
        let columns: Vec<&StringArray> = columns.iter().filter_map(|c| c.as_any().downcast_ref()).collect();
        let (text, pattern, flags) = (columns[0], columns[1], columns.get(2));
        // The pattern is a constant in most queries: compiled when it changes.
        let mut compiled: Option<(String, regex::Regex)> = None;
        let mut out = ListBuilder::new(StringBuilder::new());
        for i in 0..text.len() {
            if text.is_null(i) || pattern.is_null(i) || flags.is_some_and(|f| f.is_null(i)) {
                out.append_null();
                continue;
            }
            let flags = flags.map_or(String::new(), |f| f.value(i).replace('g', ""));
            let source = if flags.is_empty() { pattern.value(i).to_string() } else { format!("(?{flags}){}", pattern.value(i)) };
            if compiled.as_ref().is_none_or(|(s, _)| *s != source) {
                let re = regex::Regex::new(&source)
                    .map_err(|e| datafusion::error::DataFusionError::Execution(format!("regexp_matches: {e}")))?;
                compiled = Some((source, re));
            }
            let Some((_, re)) = &compiled else { continue };
            for found in re.captures_iter(text.value(i)) {
                let first = usize::from(re.captures_len() > 1);
                for group in found.iter().skip(first) {
                    out.values().append_option(group.map(|m| m.as_str()));
                }
            }
            out.append(true);
        }
        let array: ArrayRef = Arc::new(out.finish());
        if scalar {
            return Ok(ColumnarValue::Scalar(datafusion::common::ScalarValue::try_from_array(&array, 0)?));
        }
        Ok(ColumnarValue::Array(array))
    }
}

/// Generic JSON extract UDF - returns raw JSON value as string.
/// Usage: json_extract(column, '$.field.path') -> string (JSON)
#[derive(Debug, PartialEq, Eq, Hash)]
struct JsonExtractUdf {
    signature: Signature,
}

impl JsonExtractUdf {
    fn new() -> Self {
        Self {
            signature: Signature::new(
                TypeSignature::Any(2),
                Volatility::Immutable,
            ),
        }
    }
}

impl ScalarUDFImpl for JsonExtractUdf {
    fn name(&self) -> &str {
        "json_extract"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> datafusion::error::Result<DataType> {
        Ok(DataType::Utf8)
    }

    fn invoke_with_args(
        &self,
        func_args: ScalarFunctionArgs,
    ) -> datafusion::error::Result<ColumnarValue> {
        let args = func_args.args.as_slice();
        let args = ColumnarValue::values_to_arrays(args)?;

        let bin_arr = args[0].as_ref();
        let len = get_binary_len(bin_arr)?;
        charge_parsing(len);
        let path_array = text_arg(&args[1])?;

        let mut builder = datafusion::arrow::array::StringBuilder::new();

        for i in 0..len {
            if path_array.is_null(i) {
                builder.append_null();
                continue;
            }

            match get_binary_value(bin_arr, i) {
                Some(json_bytes) => {
                    let path = path_array.value(i);
                    match extract_json_value(json_bytes, path) {
                        Some(value) => builder.append_value(&value),
                        None => builder.append_null(),
                    }
                }
                None => builder.append_null(),
            }
        }

        Ok(ColumnarValue::Array(Arc::new(builder.finish()) as ArrayRef))
    }
}

/// JSON extract string UDF implementation.
#[derive(Debug, PartialEq, Eq, Hash)]
struct JsonExtractStringUdf {
    signature: Signature,
}

impl JsonExtractStringUdf {
    fn new() -> Self {
        Self {
            signature: Signature::new(
                TypeSignature::Any(2),
                Volatility::Immutable,
            ),
        }
    }
}

impl ScalarUDFImpl for JsonExtractStringUdf {
    fn name(&self) -> &str {
        "json_extract_string"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> datafusion::error::Result<DataType> {
        Ok(DataType::Utf8)
    }

    fn invoke_with_args(
        &self,
        func_args: ScalarFunctionArgs,
    ) -> datafusion::error::Result<ColumnarValue> {
        let args = func_args.args.as_slice();
        let args = ColumnarValue::values_to_arrays(args)?;

        let bin_arr = args[0].as_ref();
        let len = get_binary_len(bin_arr)?;
        charge_parsing(len);
        let path_array = text_arg(&args[1])?;

        let mut builder = datafusion::arrow::array::StringBuilder::new();

        for i in 0..len {
            if path_array.is_null(i) {
                builder.append_null();
                continue;
            }

            match get_binary_value(bin_arr, i) {
                Some(json_bytes) => {
                    let path = path_array.value(i);
                    match extract_json_string(json_bytes, path) {
                        Some(value) => builder.append_value(&value),
                        None => builder.append_null(),
                    }
                }
                None => builder.append_null(),
            }
        }

        Ok(ColumnarValue::Array(Arc::new(builder.finish()) as ArrayRef))
    }
}

/// JSON extract int UDF implementation.
#[derive(Debug, PartialEq, Eq, Hash)]
struct JsonExtractIntUdf {
    signature: Signature,
}

impl JsonExtractIntUdf {
    fn new() -> Self {
        Self {
            signature: Signature::new(
                TypeSignature::Any(2),
                Volatility::Immutable,
            ),
        }
    }
}

impl ScalarUDFImpl for JsonExtractIntUdf {
    fn name(&self) -> &str {
        "json_extract_int"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> datafusion::error::Result<DataType> {
        Ok(DataType::Int64)
    }

    fn invoke_with_args(
        &self,
        func_args: ScalarFunctionArgs,
    ) -> datafusion::error::Result<ColumnarValue> {
        let args = func_args.args.as_slice();
        let args = ColumnarValue::values_to_arrays(args)?;

        let bin_arr = args[0].as_ref();
        let len = get_binary_len(bin_arr)?;
        charge_parsing(len);
        let path_array = text_arg(&args[1])?;

        let mut builder = datafusion::arrow::array::Int64Builder::new();

        for i in 0..len {
            if path_array.is_null(i) {
                builder.append_null();
                continue;
            }

            match get_binary_value(bin_arr, i) {
                Some(json_bytes) => {
                    let path = path_array.value(i);
                    match extract_json_int(json_bytes, path) {
                        Some(value) => builder.append_value(value),
                        None => builder.append_null(),
                    }
                }
                None => builder.append_null(),
            }
        }

        Ok(ColumnarValue::Array(Arc::new(builder.finish()) as ArrayRef))
    }
}

/// JSON extract float UDF implementation.
#[derive(Debug, PartialEq, Eq, Hash)]
struct JsonExtractFloatUdf {
    signature: Signature,
}

impl JsonExtractFloatUdf {
    fn new() -> Self {
        Self {
            signature: Signature::new(
                TypeSignature::Any(2),
                Volatility::Immutable,
            ),
        }
    }
}

impl ScalarUDFImpl for JsonExtractFloatUdf {
    fn name(&self) -> &str {
        "json_extract_float"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> datafusion::error::Result<DataType> {
        Ok(DataType::Float64)
    }

    fn invoke_with_args(
        &self,
        func_args: ScalarFunctionArgs,
    ) -> datafusion::error::Result<ColumnarValue> {
        let args = func_args.args.as_slice();
        let args = ColumnarValue::values_to_arrays(args)?;

        let bin_arr = args[0].as_ref();
        let len = get_binary_len(bin_arr)?;
        charge_parsing(len);
        let path_array = text_arg(&args[1])?;

        let mut builder = datafusion::arrow::array::Float64Builder::new();

        for i in 0..len {
            if path_array.is_null(i) {
                builder.append_null();
                continue;
            }

            match get_binary_value(bin_arr, i) {
                Some(json_bytes) => {
                    let path = path_array.value(i);
                    match extract_json_float(json_bytes, path) {
                        Some(value) => builder.append_value(value),
                        None => builder.append_null(),
                    }
                }
                None => builder.append_null(),
            }
        }

        Ok(ColumnarValue::Array(Arc::new(builder.finish()) as ArrayRef))
    }
}

/// Decode UTF-8 UDF implementation.
#[derive(Debug, PartialEq, Eq, Hash)]
struct DecodeUtf8Udf {
    signature: Signature,
}

impl DecodeUtf8Udf {
    fn new() -> Self {
        Self {
            signature: Signature::new(
                TypeSignature::Any(1),
                Volatility::Immutable,
            ),
        }
    }
}

impl ScalarUDFImpl for DecodeUtf8Udf {
    fn name(&self) -> &str {
        "decode_utf8"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> datafusion::error::Result<DataType> {
        Ok(DataType::Utf8)
    }

    fn invoke_with_args(
        &self,
        func_args: ScalarFunctionArgs,
    ) -> datafusion::error::Result<ColumnarValue> {
        let args = func_args.args.as_slice();
        let args = ColumnarValue::values_to_arrays(args)?;

        let bin_arr = args[0].as_ref();
        let len = get_binary_len(bin_arr)?;

        let mut builder = datafusion::arrow::array::StringBuilder::new();

        for i in 0..len {
            match get_binary_value(bin_arr, i) {
                Some(bytes) => {
                    match std::str::from_utf8(bytes) {
                        Ok(s) => builder.append_value(s),
                        Err(_) => builder.append_null(),
                    }
                }
                None => builder.append_null(),
            }
        }

        Ok(ColumnarValue::Array(Arc::new(builder.finish()) as ArrayRef))
    }
}

/// Decode base64 UDF implementation.
#[derive(Debug, PartialEq, Eq, Hash)]
struct DecodeBase64Udf {
    signature: Signature,
}

impl DecodeBase64Udf {
    fn new() -> Self {
        Self {
            signature: Signature::new(
                TypeSignature::Exact(vec![DataType::Utf8]),
                Volatility::Immutable,
            ),
        }
    }
}

impl ScalarUDFImpl for DecodeBase64Udf {
    fn name(&self) -> &str {
        "decode_base64"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> datafusion::error::Result<DataType> {
        Ok(DataType::Binary)
    }

    fn invoke_with_args(
        &self,
        func_args: ScalarFunctionArgs,
    ) -> datafusion::error::Result<ColumnarValue> {
        let args = func_args.args.as_slice();
        use base64::Engine;

        let args = ColumnarValue::values_to_arrays(args)?;

        let string_array = args[0]
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or_else(|| datafusion::error::DataFusionError::Internal("Expected string array".to_string()))?;

        let mut builder = datafusion::arrow::array::BinaryBuilder::new();

        for i in 0..string_array.len() {
            if string_array.is_null(i) {
                builder.append_null();
                continue;
            }

            let s = string_array.value(i);
            match base64::engine::general_purpose::STANDARD.decode(s) {
                Ok(bytes) => builder.append_value(&bytes),
                Err(_) => builder.append_null(),
            }
        }

        Ok(ColumnarValue::Array(Arc::new(builder.finish()) as ArrayRef))
    }
}

/// Vector distance UDF - calculates distance between two embedding vectors.
/// Usage: vector_distance(vec1, vec2, 'cosine') -> float
/// Supported metrics: 'cosine', 'euclidean', 'dot'
#[derive(Debug, PartialEq, Eq, Hash)]
struct VectorDistanceUdf {
    signature: Signature,
}

impl VectorDistanceUdf {
    fn new() -> Self {
        Self {
            signature: Signature::new(
                // Two FixedSizeList<Float32> arrays and a metric string
                TypeSignature::Any(3),
                Volatility::Immutable,
            ),
        }
    }
}

impl ScalarUDFImpl for VectorDistanceUdf {
    fn name(&self) -> &str {
        "vector_distance"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> datafusion::error::Result<DataType> {
        Ok(DataType::Float64)
    }

    fn invoke_with_args(
        &self,
        func_args: ScalarFunctionArgs,
    ) -> datafusion::error::Result<ColumnarValue> {
        let args = func_args.args.as_slice();
        use datafusion::arrow::array::{Float32Array, Float64Builder, FixedSizeListArray};

        let args = ColumnarValue::values_to_arrays(args)?;

        // Get the first vector array
        let vec1_array = args[0]
            .as_any()
            .downcast_ref::<FixedSizeListArray>()
            .ok_or_else(|| datafusion::error::DataFusionError::Internal(
                "Expected FixedSizeList<Float32> for first argument".to_string()
            ))?;

        // Get the second vector array
        let vec2_array = args[1]
            .as_any()
            .downcast_ref::<FixedSizeListArray>()
            .ok_or_else(|| datafusion::error::DataFusionError::Internal(
                "Expected FixedSizeList<Float32> for second argument".to_string()
            ))?;

        // Get the metric string
        let metric_array = args[2]
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or_else(|| datafusion::error::DataFusionError::Internal(
                "Expected string for metric argument".to_string()
            ))?;

        let mut builder = Float64Builder::new();

        for i in 0..vec1_array.len() {
            if vec1_array.is_null(i) || vec2_array.is_null(i) || metric_array.is_null(i) {
                builder.append_null();
                continue;
            }

            // Extract float arrays from FixedSizeList
            let vec1_values = vec1_array.value(i);
            let vec2_values = vec2_array.value(i);

            let vec1 = vec1_values
                .as_any()
                .downcast_ref::<Float32Array>()
                .ok_or_else(|| datafusion::error::DataFusionError::Internal(
                    "Expected Float32Array in FixedSizeList".to_string()
                ))?;

            let vec2 = vec2_values
                .as_any()
                .downcast_ref::<Float32Array>()
                .ok_or_else(|| datafusion::error::DataFusionError::Internal(
                    "Expected Float32Array in FixedSizeList".to_string()
                ))?;

            let metric = metric_array.value(i);

            // Convert to Vec<f32> for distance calculation
            let v1: Vec<f32> = (0..vec1.len()).map(|j| vec1.value(j)).collect();
            let v2: Vec<f32> = (0..vec2.len()).map(|j| vec2.value(j)).collect();

            let distance = match metric {
                "cosine" => cosine_distance(&v1, &v2),
                "euclidean" => euclidean_distance(&v1, &v2),
                "dot" => dot_product(&v1, &v2),
                _ => {
                    builder.append_null();
                    continue;
                }
            };

            builder.append_value(distance);
        }

        Ok(ColumnarValue::Array(Arc::new(builder.finish()) as ArrayRef))
    }
}

// Helper functions for vector distance calculations

/// Calculate cosine distance between two vectors (1 - cosine_similarity).
fn cosine_distance(v1: &[f32], v2: &[f32]) -> f64 {
    if v1.len() != v2.len() || v1.is_empty() {
        return f64::NAN;
    }

    let dot: f64 = v1.iter().zip(v2.iter()).map(|(a, b)| (*a as f64) * (*b as f64)).sum();
    let norm1: f64 = v1.iter().map(|x| (*x as f64).powi(2)).sum::<f64>().sqrt();
    let norm2: f64 = v2.iter().map(|x| (*x as f64).powi(2)).sum::<f64>().sqrt();

    if norm1 == 0.0 || norm2 == 0.0 {
        return f64::NAN;
    }

    1.0 - (dot / (norm1 * norm2))
}

/// Calculate Euclidean distance between two vectors.
fn euclidean_distance(v1: &[f32], v2: &[f32]) -> f64 {
    if v1.len() != v2.len() {
        return f64::NAN;
    }

    v1.iter()
        .zip(v2.iter())
        .map(|(a, b)| ((*a as f64) - (*b as f64)).powi(2))
        .sum::<f64>()
        .sqrt()
}

/// Calculate dot product between two vectors.
fn dot_product(v1: &[f32], v2: &[f32]) -> f64 {
    if v1.len() != v2.len() {
        return f64::NAN;
    }

    v1.iter()
        .zip(v2.iter())
        .map(|(a, b)| (*a as f64) * (*b as f64))
        .sum()
}

// Helper functions for JSON extraction

/// Extract any JSON value and return it as a JSON string.
fn extract_json_value(json_bytes: &[u8], path: &str) -> Option<String> {
    let json: serde_json::Value = serde_json::from_slice(json_bytes).ok()?;
    let value = json_path_get(&json, path)?;
    // Return the raw JSON representation
    Some(value.to_string())
}

fn extract_json_string(json_bytes: &[u8], path: &str) -> Option<String> {
    let json: serde_json::Value = serde_json::from_slice(json_bytes).ok()?;
    let value = json_path_get(&json, path)?;
    value.as_str().map(|s| s.to_string())
}

fn extract_json_int(json_bytes: &[u8], path: &str) -> Option<i64> {
    let json: serde_json::Value = serde_json::from_slice(json_bytes).ok()?;
    let value = json_path_get(&json, path)?;
    value.as_i64()
}

fn extract_json_float(json_bytes: &[u8], path: &str) -> Option<f64> {
    let json: serde_json::Value = serde_json::from_slice(json_bytes).ok()?;
    let value = json_path_get(&json, path)?;
    value.as_f64()
}

/// The value at `path`: `$`, then `.key`, `["key"]` or `['key']` (for a key
/// holding a dot or a bracket, as `http.method`) and `[0]`, in any order.
/// `None` when nothing is there or the path is malformed.
fn json_path_get<'a>(json: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    let mut rest = path.strip_prefix('$')?;
    let mut current = json;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix('.') {
            let end = after.find(['.', '[']).unwrap_or(after.len());
            current = current.get(&after[..end])?;
            rest = &after[end..];
        } else {
            let after = rest.strip_prefix('[')?;
            if let Some(quote) = after.chars().next().filter(|c| matches!(c, '"' | '\'')) {
                let (key, tail) = after[1..].split_once(quote)?;
                current = current.get(key)?;
                rest = tail.strip_prefix(']')?;
            } else {
                let (index, tail) = after.split_once(']')?;
                current = current.get(index.parse::<usize>().ok()?)?;
                rest = tail;
            }
        }
    }
    Some(current)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #248: a task that parses gives its thread back after a few batches,
    /// where one that only counts batches would go on for 128.
    #[tokio::test]
    async fn parsing_spends_the_tasks_budget() {
        let columns_parsed = tokio::spawn(async {
            let values = BinaryArray::from_iter_values(vec![br#"{"a":1}"#; 8192]);
            let spec = crate::projection::ColumnSpec::new("a", crate::projection::ColumnType::Int64, &["/a"]);
            let mut n = 0;
            while tokio::task::coop::has_budget_remaining() && n < 128 {
                project_binary_array(&values, &spec).unwrap();
                n += 1;
            }
            n
        });
        assert_eq!(columns_parsed.await.unwrap(), 8);
        charge_parsing(1_000_000); // outside a task's budget: no effect, no panic
    }

    #[test]
    fn json_paths_reach_dotted_keys_and_never_panic() {
        let json = serde_json::json!({"http.method": "GET", "a": {"b.c": [1, {"d]": 2}]}, "l": [[5]]});
        for (path, want) in [
            (r#"$["http.method"]"#, Some(serde_json::json!("GET"))),
            ("$['http.method']", Some(serde_json::json!("GET"))),
            (r#"$.a["b.c"][1]["d]"]"#, Some(serde_json::json!(2))),
            ("$.l[0][0]", Some(serde_json::json!(5))),
            ("$", Some(json.clone())),
            ("$.http.method", None),
            ("$.l[", None),
            ("$.l[x]", None),
            ("$.l[é", None),
            (r#"$["http.method"#, None),
            (r#"$[""#, None),
            ("l", None),
            ("", None),
        ] {
            assert_eq!(json_path_get(&json, path).cloned(), want, "{path}");
        }
    }

    /// #244: the JSON functions read text columns, in every encoding, as they
    /// read the binary message value.
    #[tokio::test]
    async fn json_functions_read_text_columns() {
        let engine = crate::ColumnarQueryEngine::new();
        let json = r#"{"cpu":"c0","http.status":500,"load":0.5}"#;
        for ty in ["Utf8", "Utf8View", "LargeUtf8", "Binary", "BinaryView"] {
            let column = format!("arrow_cast('{json}', '{ty}')");
            let sql = format!(
                "SELECT CAST(json_extract_string(c, '$.cpu') = 'c0' \
                    AND json_extract(c, '$.cpu') = '\"c0\"' \
                    AND json_extract_int(c, '$[\"http.status\"]') = 500 \
                    AND json_extract_float(c, '$.load') = 0.5 \
                    AND json_project_string(c, '/cpu') = 'c0' \
                    AND json_extract_string(c, '$.none') IS NULL AS VARCHAR) AS ok FROM (SELECT {column} AS c)"
            );
            let batches = engine.execute_sql(&sql).await.unwrap_or_else(|e| panic!("{ty}: {e}"));
            assert_eq!(text_arg(batches[0].column(0)).unwrap().value(0), "true", "{ty}");
        }
        let nulls = engine.execute_sql("SELECT json_extract_string(NULL, '$.a') AS v").await.unwrap();
        assert!(nulls[0].column(0).is_null(0));
        assert!(engine.execute_sql("SELECT json_extract_string(1, '$.a') AS v").await.is_err());
    }

    #[test]
    fn test_json_path_simple() {
        let json: serde_json::Value =
            serde_json::from_str(r#"{"name": "test", "value": 42}"#).unwrap();

        assert_eq!(
            json_path_get(&json, "$.name"),
            Some(&serde_json::Value::String("test".to_string()))
        );
        assert_eq!(
            json_path_get(&json, "$.value"),
            Some(&serde_json::json!(42))
        );
    }

    #[test]
    fn test_json_path_nested() {
        let json: serde_json::Value =
            serde_json::from_str(r#"{"user": {"name": "alice", "age": 30}}"#).unwrap();

        assert_eq!(
            json_path_get(&json, "$.user.name"),
            Some(&serde_json::Value::String("alice".to_string()))
        );
        assert_eq!(
            json_path_get(&json, "$.user.age"),
            Some(&serde_json::json!(30))
        );
    }

    #[test]
    fn test_json_path_array() {
        let json: serde_json::Value =
            serde_json::from_str(r#"{"items": [{"id": 1}, {"id": 2}]}"#).unwrap();

        assert_eq!(
            json_path_get(&json, "$.items[0].id"),
            Some(&serde_json::json!(1))
        );
        assert_eq!(
            json_path_get(&json, "$.items[1].id"),
            Some(&serde_json::json!(2))
        );
    }

    #[test]
    fn test_json_path_missing() {
        let json: serde_json::Value = serde_json::from_str(r#"{"name": "test"}"#).unwrap();

        assert_eq!(json_path_get(&json, "$.missing"), None);
        assert_eq!(json_path_get(&json, "$.name.nested"), None);
    }

    #[test]
    fn test_extract_json_string() {
        let json = r#"{"message": "hello world"}"#.as_bytes();
        assert_eq!(
            extract_json_string(json, "$.message"),
            Some("hello world".to_string())
        );
    }

    #[test]
    fn test_extract_json_int() {
        let json = r#"{"count": 42}"#.as_bytes();
        assert_eq!(extract_json_int(json, "$.count"), Some(42));
    }

    #[test]
    fn test_extract_json_float() {
        let json = r#"{"price": 19.99}"#.as_bytes();
        assert_eq!(extract_json_float(json, "$.price"), Some(19.99));
    }

    #[test]
    fn test_extract_json_value_string() {
        let json = r#"{"message": "hello world"}"#.as_bytes();
        // json_extract returns the raw JSON representation
        assert_eq!(
            extract_json_value(json, "$.message"),
            Some("\"hello world\"".to_string())
        );
    }

    #[test]
    fn test_extract_json_value_object() {
        let json = r#"{"user": {"name": "alice", "age": 30}}"#.as_bytes();
        let result = extract_json_value(json, "$.user");
        assert!(result.is_some());
        let parsed: serde_json::Value = serde_json::from_str(&result.unwrap()).unwrap();
        assert_eq!(parsed["name"], "alice");
        assert_eq!(parsed["age"], 30);
    }

    #[test]
    fn test_extract_json_value_array() {
        let json = r#"{"items": [1, 2, 3]}"#.as_bytes();
        assert_eq!(
            extract_json_value(json, "$.items"),
            Some("[1,2,3]".to_string())
        );
    }

    #[test]
    fn test_extract_json_value_number() {
        let json = r#"{"count": 42}"#.as_bytes();
        assert_eq!(
            extract_json_value(json, "$.count"),
            Some("42".to_string())
        );
    }

    #[test]
    fn test_cosine_distance_identical() {
        let v = vec![1.0, 0.0, 0.0];
        let distance = cosine_distance(&v, &v);
        assert!((distance - 0.0).abs() < 1e-10);
    }

    #[test]
    fn test_cosine_distance_orthogonal() {
        let v1 = vec![1.0, 0.0, 0.0];
        let v2 = vec![0.0, 1.0, 0.0];
        let distance = cosine_distance(&v1, &v2);
        assert!((distance - 1.0).abs() < 1e-10);
    }

    #[test]
    fn test_cosine_distance_opposite() {
        let v1 = vec![1.0, 0.0, 0.0];
        let v2 = vec![-1.0, 0.0, 0.0];
        let distance = cosine_distance(&v1, &v2);
        assert!((distance - 2.0).abs() < 1e-10);
    }

    #[test]
    fn test_euclidean_distance() {
        let v1 = vec![0.0, 0.0, 0.0];
        let v2 = vec![3.0, 4.0, 0.0];
        let distance = euclidean_distance(&v1, &v2);
        assert!((distance - 5.0).abs() < 1e-10);
    }

    #[test]
    fn test_dot_product() {
        let v1 = vec![1.0, 2.0, 3.0];
        let v2 = vec![4.0, 5.0, 6.0];
        let result = dot_product(&v1, &v2);
        // 1*4 + 2*5 + 3*6 = 4 + 10 + 18 = 32
        assert!((result - 32.0).abs() < 1e-10);
    }

    #[test]
    fn test_vector_distance_mismatched_lengths() {
        let v1 = vec![1.0, 2.0];
        let v2 = vec![1.0, 2.0, 3.0];
        let distance = cosine_distance(&v1, &v2);
        assert!(distance.is_nan());
    }

    #[test]
    fn test_vector_distance_empty() {
        let v1: Vec<f32> = vec![];
        let v2: Vec<f32> = vec![];
        let distance = cosine_distance(&v1, &v2);
        assert!(distance.is_nan());
    }
}

/// `json_project_<type>(value, paths)`: the value a projected column (issue
/// #73) has for a message, computed exactly as the Parquet writer computes it
/// (`ColumnSpec::extract`). The unified SQL view uses these on the hot side,
/// where records are not yet in Parquet, so a column reads the same whichever
/// tier holds the record. `paths` is the column's pointer list, `/a/b|/c`.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) struct JsonProjectUdf {
    name: &'static str,
    ty: crate::projection::ColumnType,
    signature: Signature,
}

impl JsonProjectUdf {
    fn new(name: &'static str, ty: crate::projection::ColumnType) -> Self {
        Self { name, ty, signature: Signature::new(TypeSignature::Any(2), Volatility::Immutable) }
    }

    /// The column a call with this second argument projects.
    pub(crate) fn spec(&self, paths: &datafusion::common::ScalarValue) -> datafusion::error::Result<crate::projection::ColumnSpec> {
        use datafusion::common::ScalarValue::{LargeUtf8, Utf8, Utf8View};
        let (Utf8(Some(paths)) | Utf8View(Some(paths)) | LargeUtf8(Some(paths))) = paths else {
            return Err(self.paths_not_literal());
        };
        crate::projection::ColumnSpec::parse(&format!("c:{}:{}", self.ty.as_str(), paths))
            .map_err(datafusion::error::DataFusionError::Plan)
    }

    fn paths_not_literal(&self) -> datafusion::error::DataFusionError {
        datafusion::error::DataFusionError::Plan(format!(
            "{}: the second argument must be a string literal of JSON pointers",
            self.name
        ))
    }
}

/// The name of the projection UDF for a column type.
pub fn json_project_udf_name(ty: crate::projection::ColumnType) -> &'static str {
    use crate::projection::ColumnType::*;
    match ty {
        String => "json_project_string",
        Int64 => "json_project_int",
        Float64 => "json_project_float",
        Boolean => "json_project_bool",
        Timestamp => "json_project_timestamp",
        Json => "json_project_json",
    }
}

fn json_project_udfs() -> Vec<JsonProjectUdf> {
    use crate::projection::ColumnType::*;
    [String, Int64, Float64, Boolean, Timestamp, Json]
        .into_iter()
        .map(|ty| JsonProjectUdf::new(json_project_udf_name(ty), ty))
        .collect()
}

impl ScalarUDFImpl for JsonProjectUdf {
    fn name(&self) -> &str {
        self.name
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> datafusion::error::Result<DataType> {
        Ok(self.ty.sql_arrow_type())
    }

    fn invoke_with_args(
        &self,
        func_args: ScalarFunctionArgs,
    ) -> datafusion::error::Result<ColumnarValue> {
        let args = func_args.args.as_slice();
        let ColumnarValue::Scalar(paths) = &args[1] else {
            return Err(self.paths_not_literal());
        };
        let spec = self.spec(paths)?;
        let values = args[0].clone().into_array(1)?;
        let array = project_binary_array(values.as_ref(), &spec).ok_or_else(|| {
            datafusion::error::DataFusionError::Internal(format!(
                "{}: expected a binary column, got {}",
                self.name,
                values.data_type()
            ))
        })?;
        Ok(ColumnarValue::Array(array))
    }
}


/// The column `spec` computed from a binary column of message values, in the
/// column's SQL type: NULL where a value is not JSON or does not convert.
/// `None` when `values` is not binary.
pub fn project_binary_array(values: &dyn Array, spec: &crate::projection::ColumnSpec) -> Option<ArrayRef> {
    project_binary_columns(values, std::slice::from_ref(spec))?.pop()
}

/// [`project_binary_array`] for several columns, parsing each message once.
/// Shared by the `json_project_*` UDFs and the columns derived at query time
/// ([`crate::derived`]), so all compute exactly what the writer does.
pub(crate) fn project_binary_columns(values: &dyn Array, specs: &[crate::projection::ColumnSpec]) -> Option<Vec<ArrayRef>> {
    use crate::projection::{ColumnType, Projected};
    use datafusion::arrow::array::{BooleanBuilder, Float64Builder, Int64Builder, StringBuilder, TimestampNanosecondBuilder};

    enum Column {
        Text(StringBuilder),
        Int(Int64Builder),
        Float(Float64Builder),
        Bool(BooleanBuilder),
        Time(TimestampNanosecondBuilder),
    }

    let len = get_binary_len(values).ok()?;
    charge_parsing(len);
    let mut columns: Vec<Column> = specs
        .iter()
        .map(|spec| match spec.ty {
            ColumnType::String | ColumnType::Json => Column::Text(StringBuilder::new()),
            ColumnType::Int64 => Column::Int(Int64Builder::with_capacity(len)),
            ColumnType::Float64 => Column::Float(Float64Builder::with_capacity(len)),
            ColumnType::Boolean => Column::Bool(BooleanBuilder::with_capacity(len)),
            ColumnType::Timestamp => Column::Time(
                TimestampNanosecondBuilder::with_capacity(len).with_timezone(crate::projection::TIMESTAMP_TZ),
            ),
        })
        .collect();
    for i in 0..len {
        let message = get_binary_value(values, i).and_then(|bytes| serde_json::from_slice::<serde_json::Value>(bytes).ok());
        for (spec, column) in specs.iter().zip(&mut columns) {
            let value = message.as_ref().and_then(|m| spec.extract(m));
            match (column, value) {
                (Column::Text(b), Some(Projected::Str(s))) => b.append_value(s),
                (Column::Text(b), _) => b.append_null(),
                (Column::Int(b), Some(Projected::Int(x))) => b.append_value(x),
                (Column::Int(b), _) => b.append_null(),
                (Column::Float(b), Some(Projected::Float(x))) => b.append_value(x),
                (Column::Float(b), _) => b.append_null(),
                (Column::Bool(b), Some(Projected::Bool(x))) => b.append_value(x),
                (Column::Bool(b), _) => b.append_null(),
                (Column::Time(b), Some(Projected::TimestampNanos(x))) => b.append_value(x),
                (Column::Time(b), _) => b.append_null(),
            }
        }
    }
    Some(
        columns
            .into_iter()
            .map(|column| match column {
                Column::Text(mut b) => Arc::new(b.finish()) as ArrayRef,
                Column::Int(mut b) => Arc::new(b.finish()),
                Column::Float(mut b) => Arc::new(b.finish()),
                Column::Bool(mut b) => Arc::new(b.finish()),
                Column::Time(mut b) => Arc::new(b.finish()),
            })
            .collect(),
    )
}

#[cfg(test)]
mod json_project_tests {
    use super::*;

    #[tokio::test]
    async fn the_hot_side_projects_exactly_like_the_writer() {
        let ctx = SessionContext::new();
        register_udfs(&ctx).unwrap();
        let df = ctx
            .sql(
                r#"SELECT json_project_string(v, '/resource/service.name') AS svc,
                          json_project_int(v, '/n|/m') AS n,
                          json_project_timestamp(v, '/ts') AS ts
                   FROM (VALUES (CAST('{"resource":{"service.name":"api"},"m":"7","ts":"2026-07-07T03:09:27.978+00:00"}' AS BYTEA)),
                                (CAST('not json' AS BYTEA))) AS t(v)"#,
            )
            .await
            .unwrap();
        let batches = df.collect().await.unwrap();
        let out = datafusion::arrow::util::pretty::pretty_format_batches(&batches).unwrap().to_string();
        assert!(out.contains("| api | 7 | 2026-07-07T03:09:27.978Z |"), "{out}");
        assert_eq!(batches[0].schema().field(2).data_type(), &crate::projection::ColumnType::Timestamp.sql_arrow_type());
        assert_eq!(batches.iter().map(|b| b.num_rows()).sum::<usize>(), 2);
    }
}
