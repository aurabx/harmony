use crate::config::resolution::escape_control_chars;
use crate::models::envelope::envelope::{RequestEnvelope, ResponseEnvelope};
use crate::models::middleware::middleware::Middleware;
use crate::utils::Error;
use async_trait::async_trait;
use dicom_core::dictionary::{DataDictionary, VirtualVr};
use dicom_core::Tag;
use dicom_dictionary_std::StandardDataDictionary;
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// Which side of the pipeline a DICOM flatten or unflatten middleware runs on.
///
/// `Left` is the request on its way to the backend. `Right` is the response
/// on its way back to the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ApplySide {
    Left,
    Right,
    #[default]
    Both,
}

impl ApplySide {
    pub fn includes_left(self) -> bool {
        matches!(self, ApplySide::Left | ApplySide::Both)
    }

    pub fn includes_right(self) -> bool {
        matches!(self, ApplySide::Right | ApplySide::Both)
    }
}

/// The key `resolve_instance_options` adds to every instance's options.
///
/// It is not a user option, so the unknown-option check lets it through.
/// Only this exact key is allowed, so a typo such as `__apply` is still
/// reported.
const INSTANCE_NAME_OPTION: &str = "__instance_name";

/// The key `resolve_instance_options` adds when an instance names an
/// `authentication`. Its presence means the auth options were merged in too.
const AUTHENTICATION_DEF_OPTION: &str = "authentication_def";

/// Parses the options shared by `dicom_flatten` and `dicom_unflatten`.
///
/// `apply` is the only user option. It must be `"left"`, `"right"` or
/// `"both"` (case-insensitive) and defaults to `"both"`. Any other key, or any
/// other `apply` value, is an error, so a misconfigured instance fails at
/// config load instead of silently running on the wrong side.
pub(crate) fn parse_apply_option(
    middleware_type: &str,
    options: &std::collections::HashMap<String, Value>,
) -> Result<ApplySide, String> {
    // Checked first: the merged auth options would otherwise show up as a
    // confusing list of unknown keys, and an auth key named `apply` would
    // replace the instance's own value.
    if options.contains_key(AUTHENTICATION_DEF_OPTION) {
        return Err(format!(
            "{} does not accept 'authentication'; remove it from the middleware block",
            middleware_type
        ));
    }

    let mut unknown: Vec<&str> = options
        .keys()
        .map(String::as_str)
        .filter(|k| *k != "apply" && *k != INSTANCE_NAME_OPTION)
        .collect();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        return Err(format!(
            "{} does not support option(s) {}; the only supported option is 'apply'",
            middleware_type,
            unknown
                .iter()
                .map(|k| format!("'{}'", escape_control_chars(k)))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    let Some(value) = options.get("apply") else {
        return Ok(ApplySide::default());
    };
    let side = value.as_str().ok_or_else(|| {
        format!(
            "{} option 'apply' must be a string (\"left\", \"right\" or \"both\"), got a {}",
            middleware_type,
            json_type_name(value)
        )
    })?;
    match side.to_ascii_lowercase().as_str() {
        "left" => Ok(ApplySide::Left),
        "right" => Ok(ApplySide::Right),
        "both" => Ok(ApplySide::Both),
        _ => Err(format!(
            "{} option 'apply' must be \"left\", \"right\" or \"both\", got \"{}\"",
            middleware_type,
            escape_control_chars(side)
        )),
    }
}

fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Splits an 8-digit hex tag key (`GGGGEEEE`) into group and element.
///
/// Returns `None` for any other key, so callers never slice a key that is
/// too short or not ASCII. Body keys come from clients and backends.
fn parse_tag_key(tag_hex: &str) -> Option<(u16, u16)> {
    if tag_hex.len() != 8 || !tag_hex.is_ascii() {
        return None;
    }
    let group = u16::from_str_radix(&tag_hex[0..4], 16).ok()?;
    let element = u16::from_str_radix(&tag_hex[4..8], 16).ok()?;
    Some((group, element))
}

/// Configuration for DICOM flatten middleware
#[derive(Debug, Clone, Default)]
pub struct DicomFlattenConfig {
    pub apply: ApplySide,
}

/// Parses middleware configuration from options
pub fn parse_config(
    options: &std::collections::HashMap<String, Value>,
) -> Result<DicomFlattenConfig, String> {
    Ok(DicomFlattenConfig {
        apply: parse_apply_option("dicom_flatten", options)?,
    })
}

/// DICOM JSON flattening middleware
/// Converts standard DICOM JSON format (with vr/Value) to flat key-value pairs
pub struct DicomFlattenMiddleware {
    apply: ApplySide,
}

impl DicomFlattenMiddleware {
    pub fn new(config: DicomFlattenConfig) -> Self {
        Self {
            apply: config.apply,
        }
    }
}

#[async_trait]
impl Middleware for DicomFlattenMiddleware {
    async fn left(
        &self,
        mut envelope: RequestEnvelope<Value>,
    ) -> Result<RequestEnvelope<Value>, Error> {
        if !self.apply.includes_left() {
            return Ok(envelope);
        }
        // Flatten DICOM JSON in requests (e.g., C-STORE dataset)
        if let Some(ref data) = envelope.normalized_data {
            // Store snapshot before transformation if not already present
            if envelope.normalized_snapshot.is_none() {
                envelope.normalized_snapshot = Some(data.clone());
            }

            tracing::debug!(
                "Flatten middleware (left) input: {}",
                crate::logging::json_shape(data)
            );

            // Check for dataset field (C-STORE) or identifier field (C-FIND/etc)
            let dicom_data = data.get("dataset").or_else(|| data.get("identifier"));

            if let Some(dicom_json) = dicom_data {
                match flatten_dicom_json(dicom_json) {
                    Ok(flat) => {
                        // Replace the dataset/identifier with flattened version
                        let mut result = data.clone();
                        if let Some(obj) = result.as_object_mut() {
                            if data.get("dataset").is_some() {
                                obj.insert("dataset".to_string(), flat);
                            } else {
                                obj.insert("identifier".to_string(), flat);
                            }
                        }
                        // The flattened document is the request body the
                        // backend should receive, so it replaces original_data.
                        envelope.original_data = result.clone();
                        envelope.normalized_data = Some(result);
                        tracing::debug!("Applied DICOM flatten on request");
                    }
                    Err(e) => {
                        tracing::warn!("DICOM flatten failed on request: {}", e);
                        // Don't fail - just leave data as-is
                    }
                }
            }
        }

        Ok(envelope)
    }

    async fn right(
        &self,
        mut envelope: ResponseEnvelope<Value>,
    ) -> Result<ResponseEnvelope<Value>, Error> {
        if !self.apply.includes_right() {
            return Ok(envelope);
        }
        if let Some(ref data) = envelope.normalized_data {
            // Store snapshot before transformation if not already present
            if envelope.normalized_snapshot.is_none() {
                envelope.normalized_snapshot = Some(data.clone());
            }

            tracing::debug!(
                "Flatten middleware (right) input: {}",
                crate::logging::json_shape(data)
            );

            // Handle both direct DICOM JSON and wrapped response with matches array
            let flattened = if let Some(matches) = data.get("matches").and_then(|m| m.as_array()) {
                // Flatten each match in the array
                let mut flattened_matches = Vec::new();
                for match_item in matches {
                    match flatten_dicom_json(match_item) {
                        Ok(flat) => flattened_matches.push(flat),
                        Err(e) => {
                            tracing::warn!("Failed to flatten match item: {}", e);
                            flattened_matches.push(match_item.clone());
                        }
                    }
                }

                // Rebuild the response structure with flattened matches
                let mut result = data.clone();
                if let Some(obj) = result.as_object_mut() {
                    obj.insert("matches".to_string(), serde_json::json!(flattened_matches));
                }
                Ok(result)
            } else {
                // Direct DICOM JSON object
                flatten_dicom_json(data)
            };

            match flattened {
                Ok(flat) => {
                    envelope.normalized_data = Some(flat);
                    tracing::debug!("Applied DICOM flatten on response");
                }
                Err(e) => {
                    // Don't fail on non-DICOM JSON responses - just pass through
                    tracing::debug!("Skipping DICOM flatten on response (not DICOM JSON): {}", e);
                }
            }
        }

        Ok(envelope)
    }
}

/// Infer VR from StandardDataDictionary, with fallback to stored metadata or "UN"
fn get_vr_for_tag(tag_hex: &str, vr_map: Option<&BTreeMap<String, String>>) -> String {
    // First try to look up in the standard dictionary
    if let Some((group, element)) = parse_tag_key(tag_hex) {
        if let Some(entry) = StandardDataDictionary.by_tag(Tag(group, element)) {
            if let VirtualVr::Exact(vr) = entry.vr {
                return format!("{:?}", vr);
            }
        }
    }

    // Fallback to stored metadata if available
    if let Some(map) = vr_map {
        if let Some(vr) = map.get(tag_hex) {
            return vr.clone();
        }
    }

    // Final fallback: unknown VR
    "UN".to_string()
}

/// Flattens DICOM JSON to simple key-value pairs
/// Stores VR metadata only for non-standard/unknown tags as a safety net
fn flatten_dicom_json(data: &Value) -> Result<Value, String> {
    let obj = data
        .as_object()
        .ok_or("Expected DICOM JSON to be an object")?;

    let mut flat = BTreeMap::new();
    let mut vr_map: BTreeMap<String, String> = BTreeMap::new();

    for (tag, tag_data) in obj {
        if let Some(tag_obj) = tag_data.as_object() {
            let vr = tag_obj
                .get("vr")
                .and_then(|v| v.as_str())
                .unwrap_or("UN")
                .to_string();

            // Only store non-standard VRs that won't be found in the dictionary
            // Odd group numbers are private
            let is_private_tag = parse_tag_key(tag).is_some_and(|(group, _)| group % 2 == 1);

            if is_private_tag || !can_lookup_in_dict(tag) {
                vr_map.insert(tag.clone(), vr.clone());
            }

            if let Some(value_array) = tag_obj.get("Value").and_then(|v| v.as_array()) {
                if value_array.is_empty() {
                    // Empty array - return key, store empty string
                    flat.insert(tag.clone(), Value::String(String::new()));
                } else if vr == "SQ" {
                    // Sequence - recursively flatten each item
                    let mut flattened_items = Vec::new();
                    for item in value_array {
                        if let Ok(flat_item) = flatten_dicom_json(item) {
                            flattened_items.push(flat_item);
                        }
                    }
                    flat.insert(tag.clone(), Value::Array(flattened_items));
                } else if vr == "PN" && value_array.len() == 1 {
                    // Person Name - extract Alphabetic field if present
                    if let Some(pn_obj) = value_array[0].as_object() {
                        if let Some(alphabetic) = pn_obj.get("Alphabetic").and_then(|v| v.as_str())
                        {
                            flat.insert(tag.clone(), Value::String(alphabetic.to_string()));
                        } else {
                            // Fallback: serialize PN object as string
                            flat.insert(tag.clone(), Value::String(value_array[0].to_string()));
                        }
                    }
                } else if value_array.len() == 1 {
                    // Single value - extract from array
                    flat.insert(tag.clone(), value_array[0].clone());
                } else {
                    // Multiple values - keep as array
                    flat.insert(tag.clone(), Value::Array(value_array.clone()));
                }
            } else {
                // Missing Value field - store null
                flat.insert(tag.clone(), Value::Null);
            }
        }
    }

    // Only include VR metadata if we have non-standard tags
    let mut result = serde_json::to_value(&flat).map_err(|e| e.to_string())?;
    if !vr_map.is_empty() {
        if let Some(obj) = result.as_object_mut() {
            obj.insert(
                "__vr_metadata__".to_string(),
                serde_json::to_value(&vr_map).map_err(|e| e.to_string())?,
            );
        }
    }

    Ok(result)
}

/// Check if a tag can be looked up in the standard dictionary
fn can_lookup_in_dict(tag_hex: &str) -> bool {
    parse_tag_key(tag_hex).is_some_and(|(group, element)| {
        StandardDataDictionary.by_tag(Tag(group, element)).is_some()
    })
}

/// Unflattens DICOM JSON from flat key-value pairs back to standard format
pub fn unflatten_dicom_json(data: &Value) -> Result<Value, String> {
    let obj = data
        .as_object()
        .ok_or("Expected flat DICOM JSON to be an object")?;

    // Extract VR metadata if present (fallback for non-standard tags)
    let vr_map: BTreeMap<String, String> = obj
        .get("__vr_metadata__")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();

    let mut result = BTreeMap::new();

    for (key, value) in obj {
        // Skip metadata fields
        if key.starts_with("__") {
            continue;
        }

        // Try to infer VR from dictionary first, then fall back to stored metadata
        let vr = get_vr_for_tag(
            key,
            if vr_map.is_empty() {
                None
            } else {
                Some(&vr_map)
            },
        );

        if vr == "SQ" {
            // Sequence - reconstruct from array of flattened items
            if let Some(array) = value.as_array() {
                let mut items = Vec::new();
                for item in array {
                    if let Ok(unflat_item) = unflatten_dicom_json(item) {
                        items.push(unflat_item);
                    }
                }
                result.insert(
                    key.clone(),
                    json!({
                        "vr": vr,
                        "Value": items
                    }),
                );
            }
        } else if vr == "PN" && value.is_string() {
            // Person Name - reconstruct with Alphabetic structure
            let pn_value = value.as_str().unwrap_or("");
            result.insert(
                key.clone(),
                json!({
                    "vr": vr,
                    "Value": [{ "Alphabetic": pn_value }]
                }),
            );
        } else if value.is_array() {
            // Multi-valued attribute
            result.insert(
                key.clone(),
                json!({
                    "vr": vr,
                    "Value": value
                }),
            );
        } else if value.is_null() {
            // Empty Value array (return key)
            result.insert(
                key.clone(),
                json!({
                    "vr": vr,
                    "Value": []
                }),
            );
        } else {
            // Single value
            result.insert(
                key.clone(),
                json!({
                    "vr": vr,
                    "Value": [value]
                }),
            );
        }
    }

    Ok(Value::Object(serde_json::Map::from_iter(
        result.into_iter(),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PHI_MARKER: &str = "DOE^JANE-PHI-MARKER";

    fn opts(pairs: &[(&str, Value)]) -> std::collections::HashMap<String, Value> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }

    fn dicom_request() -> RequestEnvelope<Value> {
        use crate::models::envelope::envelope::RequestEnvelopeBuilder;
        let body = json!({ "dataset": { "00100020": { "vr": "LO", "Value": ["PID1"] } } });
        RequestEnvelopeBuilder::new()
            .method("store")
            .uri("dimse://scp/store")
            .original_data(body.clone())
            .normalized_data(Some(body))
            .build()
            .unwrap()
    }

    fn dicom_response() -> ResponseEnvelope<Value> {
        use crate::models::envelope::envelope::{RequestEnvelopeBuilder, ResponseDetails};
        let request = RequestEnvelopeBuilder::new()
            .method("find")
            .uri("dimse://scp/find")
            .original_data(json!({}))
            .build()
            .unwrap();
        let body = json!({ "matches": [{ "00100020": { "vr": "LO", "Value": ["PID1"] } }] });
        ResponseEnvelope {
            request_details: request.request_details.clone(),
            response_details: ResponseDetails {
                status: 200,
                headers: std::collections::HashMap::new(),
                metadata: std::collections::HashMap::new(),
            },
            command: None,
            original_data: body.clone(),
            normalized_data: Some(body),
            normalized_snapshot: None,
            in_process: Default::default(),
        }
    }

    async fn run_both_sides(apply: &str) -> (bool, bool) {
        let cfg = parse_config(&opts(&[("apply", json!(apply))])).unwrap();
        let mw = DicomFlattenMiddleware::new(cfg);
        let left = mw.left(dicom_request()).await.unwrap();
        let right = mw.right(dicom_response()).await.unwrap();
        let left_flat = left.normalized_data == Some(json!({ "dataset": { "00100020": "PID1" } }));
        let right_flat =
            right.normalized_data == Some(json!({ "matches": [{ "00100020": "PID1" }] }));
        (left_flat, right_flat)
    }

    #[tokio::test]
    async fn apply_left_flattens_only_the_request() {
        assert_eq!(run_both_sides("left").await, (true, false));
    }

    #[tokio::test]
    async fn apply_right_flattens_only_the_response() {
        assert_eq!(run_both_sides("right").await, (false, true));
    }

    #[tokio::test]
    async fn apply_both_flattens_request_and_response() {
        assert_eq!(run_both_sides("both").await, (true, true));
    }

    #[tokio::test]
    async fn apply_right_leaves_request_untouched() {
        let cfg = parse_config(&opts(&[("apply", json!("right"))])).unwrap();
        let before = dicom_request();
        let after = DicomFlattenMiddleware::new(cfg)
            .left(before.clone())
            .await
            .unwrap();
        assert_eq!(after.original_data, before.original_data);
        assert_eq!(after.normalized_data, before.normalized_data);
        assert_eq!(after.normalized_snapshot, None);
    }

    #[test]
    fn parse_config_defaults_apply_to_both() {
        assert_eq!(parse_config(&opts(&[])).unwrap().apply, ApplySide::Both);
    }

    #[test]
    fn parse_config_accepts_apply_case_insensitively() {
        let cfg = parse_config(&opts(&[("apply", json!("Right"))])).unwrap();
        assert_eq!(cfg.apply, ApplySide::Right);
    }

    #[test]
    fn parse_config_rejects_unknown_apply_value() {
        let err = parse_config(&opts(&[("apply", json!("response"))])).unwrap_err();
        assert!(err.contains("'apply'") && err.contains("response"), "{err}");
    }

    #[test]
    fn parse_config_rejects_non_string_apply() {
        let err = parse_config(&opts(&[("apply", json!(true))])).unwrap_err();
        assert!(err.contains("must be a string"), "{err}");
    }

    #[test]
    fn parse_config_rejects_unknown_option() {
        let err = parse_config(&opts(&[("aply", json!("left"))])).unwrap_err();
        assert!(err.contains("'aply'"), "{err}");
    }

    #[test]
    fn parse_config_rejects_authentication() {
        let err = parse_config(&opts(&[
            ("authentication_def", json!({ "type": "basic" })),
            ("apply", json!("bogus")),
            ("username", json!("u")),
        ]))
        .unwrap_err();
        assert!(err.contains("does not accept 'authentication'"), "{err}");
        assert!(!err.contains("bogus"), "{err}");
    }

    #[test]
    fn parse_config_rejects_double_underscore_typo() {
        let err = parse_config(&opts(&[("__apply", json!("left"))])).unwrap_err();
        assert!(err.contains("'__apply'"), "{err}");
    }

    #[test]
    fn parse_config_escapes_control_characters_in_errors() {
        let err = parse_config(&opts(&[("apply", json!("left\nFAKE LOG LINE"))])).unwrap_err();
        assert!(!err.contains('\n'), "{err}");
        let err = parse_config(&opts(&[("bad\nkey", json!(1))])).unwrap_err();
        assert!(!err.contains('\n'), "{err}");
    }

    #[test]
    fn flatten_ignores_short_and_non_ascii_keys_without_panicking() {
        let input = json!({
            "id": { "a": 1 },
            "\u{e9}a00": { "vr": "LO", "Value": ["x"] },
            "00100020": { "vr": "LO", "Value": ["PID1"] }
        });
        let flat = flatten_dicom_json(&input).expect("flatten failed");
        assert_eq!(flat.get("00100020"), Some(&json!("PID1")));
    }

    #[test]
    fn unflatten_handles_short_and_non_ascii_keys_without_panicking() {
        let input = json!({ "abc": 1, "0010": 2, "\u{e9}a000000": 3 });
        let out = unflatten_dicom_json(&input).expect("unflatten failed");
        assert_eq!(out["abc"]["vr"], json!("UN"));
        assert_eq!(out["0010"]["vr"], json!("UN"));
    }

    #[test]
    fn parse_config_allows_injected_options() {
        let cfg = parse_config(&opts(&[
            ("__instance_name", json!("flatten")),
            ("apply", json!("left")),
        ]))
        .unwrap();
        assert_eq!(cfg.apply, ApplySide::Left);
    }

    #[tokio::test]
    async fn left_debug_log_does_not_contain_payload_values() {
        use crate::models::envelope::envelope::RequestEnvelopeBuilder;

        let body = json!({
            "dataset": { "00100010": { "vr": "PN", "Value": [{ "Alphabetic": PHI_MARKER }] } }
        });
        let envelope = RequestEnvelopeBuilder::new()
            .method("store")
            .uri("dimse://scp/store")
            .original_data(body.clone())
            .normalized_data(Some(body))
            .build()
            .unwrap();

        let (log, _guard) = crate::logging::test_capture::capture_debug();
        DicomFlattenMiddleware::new(DicomFlattenConfig::default())
            .left(envelope)
            .await
            .unwrap();

        let out = log.contents();
        assert!(
            out.contains("dataset"),
            "shape should still be logged: {out}"
        );
        assert!(!out.contains(PHI_MARKER), "payload leaked into log: {out}");
    }

    #[tokio::test]
    async fn right_debug_log_does_not_contain_payload_values() {
        use crate::models::envelope::envelope::{
            RequestEnvelopeBuilder, ResponseDetails, ResponseEnvelope,
        };

        let request = RequestEnvelopeBuilder::new()
            .method("find")
            .uri("dimse://scp/find")
            .original_data(json!({}))
            .build()
            .unwrap();
        let body = json!({
            "matches": [{ "00100010": { "vr": "PN", "Value": [{ "Alphabetic": PHI_MARKER }] } }]
        });
        let response = ResponseEnvelope {
            request_details: request.request_details.clone(),
            response_details: ResponseDetails {
                status: 200,
                headers: std::collections::HashMap::new(),
                metadata: std::collections::HashMap::new(),
            },
            command: None,
            original_data: body.clone(),
            normalized_data: Some(body),
            normalized_snapshot: None,
            in_process: Default::default(),
        };

        let (log, _guard) = crate::logging::test_capture::capture_debug();
        DicomFlattenMiddleware::new(DicomFlattenConfig::default())
            .right(response)
            .await
            .unwrap();

        let out = log.contents();
        assert!(
            out.contains("matches"),
            "shape should still be logged: {out}"
        );
        assert!(!out.contains(PHI_MARKER), "payload leaked into log: {out}");
    }

    #[tokio::test]
    async fn test_left_writes_flattened_body_to_original_data() {
        use crate::models::envelope::envelope::RequestEnvelopeBuilder;

        let body = json!({
            "command": { "message_id": 1 },
            "dataset": { "00100020": { "vr": "LO", "Value": ["PID1"] } }
        });
        let envelope = RequestEnvelopeBuilder::new()
            .method("store")
            .uri("dimse://scp/store")
            .original_data(body.clone())
            .normalized_data(Some(body))
            .build()
            .unwrap();

        let result = DicomFlattenMiddleware::new(DicomFlattenConfig::default())
            .left(envelope)
            .await
            .unwrap();

        let expected = json!({ "command": { "message_id": 1 }, "dataset": { "00100020": "PID1" } });
        assert_eq!(result.original_data, expected);
        assert_eq!(result.normalized_data, Some(expected));
    }

    #[tokio::test]
    async fn test_left_without_dicom_data_leaves_original_data() {
        use crate::models::envelope::envelope::RequestEnvelopeBuilder;

        let body = json!({ "not": "dicom" });
        let envelope = RequestEnvelopeBuilder::new()
            .method("POST")
            .uri("/x")
            .original_data(body.clone())
            .normalized_data(Some(body.clone()))
            .build()
            .unwrap();

        let result = DicomFlattenMiddleware::new(DicomFlattenConfig::default())
            .left(envelope)
            .await
            .unwrap();

        assert_eq!(result.original_data, body);
    }

    #[test]
    fn test_flatten_simple_scalars() {
        let input = json!({
            "00100020": {
                "vr": "LO",
                "Value": ["PID156695"]
            },
            "0020000D": {
                "vr": "UI",
                "Value": ["1.2.826.0.1.3680043.8.498.123"]
            }
        });

        let result = flatten_dicom_json(&input).expect("flatten failed");
        assert_eq!(
            result.get("00100020"),
            Some(&Value::String("PID156695".to_string()))
        );
        assert_eq!(
            result.get("0020000D"),
            Some(&Value::String("1.2.826.0.1.3680043.8.498.123".to_string()))
        );
    }

    #[test]
    fn test_flatten_person_name() {
        let input = json!({
            "00100010": {
                "vr": "PN",
                "Value": [{"Alphabetic": "Doe^John"}]
            }
        });

        let result = flatten_dicom_json(&input).expect("flatten failed");
        assert_eq!(
            result.get("00100010"),
            Some(&Value::String("Doe^John".to_string()))
        );
    }

    #[test]
    fn test_flatten_sequence() {
        let input = json!({
            "00400275": {
                "vr": "SQ",
                "Value": [
                    {
                        "00100010": {
                            "vr": "PN",
                            "Value": [{"Alphabetic": "Test^Patient"}]
                        }
                    }
                ]
            }
        });

        let result = flatten_dicom_json(&input).expect("flatten failed");
        let seq_value = result.get("00400275").and_then(|v| v.as_array());
        assert!(seq_value.is_some());
        assert_eq!(seq_value.unwrap().len(), 1);
    }

    #[test]
    fn test_flatten_empty_value() {
        let input = json!({
            "00100030": {
                "vr": "DA",
                "Value": []
            }
        });

        let result = flatten_dicom_json(&input).expect("flatten failed");
        assert_eq!(result.get("00100030"), Some(&Value::String(String::new())));
    }

    #[test]
    fn test_unflatten_simple_scalars() {
        let input = json!({
            "00100020": "PID156695",
            "0020000D": "1.2.826.0.1.3680043.8.498.123"
        });

        let result = unflatten_dicom_json(&input).expect("unflatten failed");
        let obj = result.as_object().expect("result not object");

        let tag1 = obj.get("00100020").expect("tag missing");
        assert_eq!(tag1.get("vr").and_then(|v| v.as_str()), Some("LO"));
        assert_eq!(tag1.get("Value"), Some(&json!(["PID156695"])));
    }

    #[test]
    fn test_unflatten_person_name() {
        let input = json!({
            "00100010": "Doe^John",
            "__vr_metadata__": {
                "00100010": "PN"
            }
        });

        let result = unflatten_dicom_json(&input).expect("unflatten failed");
        let obj = result.as_object().expect("result not object");

        let tag = obj.get("00100010").expect("tag missing");
        assert_eq!(tag.get("vr").and_then(|v| v.as_str()), Some("PN"));
        let value = tag.get("Value").and_then(|v| v.as_array());
        assert!(value.is_some());
    }

    #[test]
    fn test_round_trip_consistency() {
        let original = json!({
            "00100020": {
                "vr": "LO",
                "Value": ["PID156695"]
            },
            "00100010": {
                "vr": "PN",
                "Value": [{"Alphabetic": "Doe^John"}]
            },
            "0020000D": {
                "vr": "UI",
                "Value": ["1.2.826.0.1.3680043.8.498.123"]
            }
        });

        let flattened = flatten_dicom_json(&original).expect("flatten failed");
        let unflattened = unflatten_dicom_json(&flattened).expect("unflatten failed");

        // Remove metadata for comparison
        let original_obj = original.as_object().expect("original not object");
        let unflat_obj = unflattened.as_object().expect("unflattened not object");

        for (key, original_value) in original_obj {
            let unflat_value = unflat_obj
                .get(key)
                .expect(&format!("key {} missing in unflattened", key));
            assert_eq!(
                original_value.get("vr"),
                unflat_value.get("vr"),
                "VR mismatch for {}",
                key
            );
        }
    }
}
