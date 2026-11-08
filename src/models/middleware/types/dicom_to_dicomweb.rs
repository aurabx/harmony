use crate::models::envelope::envelope::{RequestEnvelope, ResponseEnvelope};
use crate::models::middleware::middleware::Middleware;
use crate::utils::Error;
use async_trait::async_trait;
use base64::Engine;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::Path;
use tracing::{debug, warn};

/// DICOM status codes for response mapping
#[allow(dead_code)]
mod dicom_status {
    pub const SUCCESS: u16 = 0x0000;
    pub const PENDING: u16 = 0xFF00;
    pub const CANCEL: u16 = 0xFE00;
    pub const FAILURE_UNABLE_TO_PROCESS: u16 = 0xC000;
    pub const FAILURE_OUT_OF_RESOURCES: u16 = 0xA700;
    pub const FAILURE_IDENTIFIER_DOES_NOT_MATCH: u16 = 0xA900;
    pub const WARNING_SUBOPS_COMPLETE_WITH_FAILURES: u16 = 0xB000;
}

/// Middleware that bridges DICOM DIMSE requests to DICOMweb HTTP requests.
///
/// LEFT side: Converts DIMSE operations (C-FIND, C-STORE, C-GET) to DICOMweb requests (QIDO-RS, STOW-RS, WADO-RS)
/// RIGHT side: Converts DICOMweb responses to DIMSE-compatible JSON/Status
#[derive(Default, Debug)]
pub struct DicomToDicomwebMiddleware;

impl DicomToDicomwebMiddleware {
    pub fn new() -> Self {
        Self
    }

    /// Build multipart body for STOW-RS from the Part 10 file at `path`.
    fn build_stow_multipart(path: &Path) -> Result<(String, Vec<u8>), Error> {
        let bytes = std::fs::read(path)
            .map_err(|e| Error::from(format!("Failed to read DICOM file: {}", e)))?;

        let boundary = format!("boundary_{}", uuid::Uuid::new_v4());
        let mut body = Vec::new();

        // Preamble
        body.extend_from_slice(format!("--{}\r\n", boundary).as_bytes());
        body.extend_from_slice(b"Content-Type: application/dicom\r\n\r\n");
        body.extend_from_slice(&bytes);
        body.extend_from_slice(b"\r\n");

        // Terminator
        body.extend_from_slice(format!("--{}--\r\n", boundary).as_bytes());

        Ok((boundary, body))
    }
}

#[async_trait]
impl Middleware for DicomToDicomwebMiddleware {
    async fn left(
        &self,
        mut envelope: RequestEnvelope<Value>,
    ) -> Result<RequestEnvelope<Value>, Error> {
        use crate::models::envelope::command::Operation;

        // Resolve the operation via Command
        let op = match envelope.resolve_operation() {
            Some(Operation::Query) => "find".to_string(),
            Some(Operation::Store) => "store".to_string(),
            Some(Operation::Retrieve) => "get".to_string(),
            Some(Operation::Move) => "move".to_string(),
            Some(Operation::Ping) => return Ok(envelope), // nothing to transform for echo
            Some(_) => return Ok(envelope),               // unsupported operations pass through
            None => {
                // No command -- nothing to transform
                return Ok(envelope);
            }
        };

        // Transform based on operation type
        match op.as_str() {
            "find" => {
                self.transform_cfind_request(&mut envelope)?;
            }
            "store" => {
                self.transform_cstore_request(&mut envelope)?;
            }
            "get" | "move" => {
                self.transform_cget_cmove_request(&mut envelope)?;
            }
            _ => {}
        }

        Ok(envelope)
    }

    async fn right(
        &self,
        mut envelope: ResponseEnvelope<Value>,
    ) -> Result<ResponseEnvelope<Value>, Error> {
        use crate::models::envelope::command::Operation;

        let http_status = envelope.response_details.status;

        // Read the operation from the command carried on the response envelope
        match envelope.resolve_operation() {
            Some(Operation::Query) => {
                debug!(
                    "dicom_to_dicomweb right: operation=query, http_status={}",
                    http_status
                );
                self.transform_cfind_response(&mut envelope)?;
            }
            Some(Operation::Store) => {
                debug!(
                    "dicom_to_dicomweb right: operation=store, http_status={}",
                    http_status
                );
                self.transform_cstore_response(&mut envelope)?;
            }
            Some(Operation::Retrieve | Operation::Move) => {
                debug!(
                    "dicom_to_dicomweb right: operation=retrieve/move, http_status={}",
                    http_status
                );
                self.transform_cget_cmove_response(&mut envelope)?;
            }
            other => {
                debug!(
                    "dicom_to_dicomweb right: no matching operation ({:?}), http_status={}",
                    other, http_status
                );
            }
        }

        Ok(envelope)
    }
}

impl DicomToDicomwebMiddleware {
    /// Transform C-FIND request from DIMSE to QIDO-RS GET
    fn transform_cfind_request(&self, envelope: &mut RequestEnvelope<Value>) -> Result<(), Error> {
        let nd = envelope.normalized_data.clone().unwrap_or(Value::Null);
        let wrapper = nd;
        let identifier = wrapper.get("identifier").and_then(|v| v.as_object());

        if let Some(ident) = identifier {
            let mut query_params = HashMap::new();

            for (tag, value) in ident {
                // Extract value from DICOM JSON model {"vr": "...", "Value": [...]}
                if let Some(vals) = value.get("Value").and_then(|v| v.as_array()) {
                    if !vals.is_empty() {
                        // Use the first value for query
                        // TODO: Handle range matching, wildcards properly if needed
                        // QIDO supports 00100010=Smith^John
                        let v_str = match &vals[0] {
                            Value::String(s) => s.clone(),
                            Value::Object(o) => {
                                // Handle PN: {"Alphabetic": "Name"}
                                if let Some(alpha) = o.get("Alphabetic").and_then(|s| s.as_str()) {
                                    alpha.to_string()
                                } else {
                                    vals[0].to_string()
                                }
                            }
                            _ => vals[0].to_string(),
                        };

                        query_params.insert(tag.clone(), vec![v_str]);
                    }
                }
            }

            // Update envelope for HTTP backend
            envelope.request_details.method = "GET".to_string();
            envelope.request_details.uri = "/studies".to_string();
            envelope.request_details.query_params = query_params;

            // Ensure target_details reflect the rewritten method/uri/params
            envelope.set_target_method("GET");
            envelope.set_target_uri("/studies");
            for (k, v) in envelope.request_details.query_params.clone() {
                envelope.set_target_query_param(k, v);
            }

            // Clear body as GET doesn't have one
            envelope.original_data = Value::Null;
            envelope.normalized_data = None;
        }

        Ok(())
    }

    /// Turn a DIMSE C-STORE into a STOW-RS POST.
    ///
    /// The instance comes from `RequestInProcess::local_instance`, which only
    /// the DIMSE adapter sets. A `file` path in the body is never read. A
    /// Store with no local instance did not come from the DIMSE adapter, so
    /// it passes through unchanged.
    ///
    /// The instance is sent as the adapter received it. A middleware earlier
    /// in the chain that changes `dataset` does not change what is sent.
    fn transform_cstore_request(&self, envelope: &mut RequestEnvelope<Value>) -> Result<(), Error> {
        let nd = envelope.normalized_data.clone().unwrap_or(Value::Null);

        if let Some(local) = envelope.in_process.local_instance.clone() {
            let (boundary, body) = Self::build_stow_multipart(local.path())?;

            envelope.request_details.method = "POST".to_string();
            envelope.request_details.uri = "/studies".to_string();

            let mut headers = HashMap::new();
            let ct_value = format!(
                "multipart/related; type=\"application/dicom\"; boundary={}",
                boundary
            );
            headers.insert("content-type".to_string(), ct_value.clone());
            envelope.request_details.headers = headers;

            // Mirror method/uri/headers into target_details for backend
            envelope.set_target_method("POST");
            envelope.set_target_uri("/studies");
            envelope.set_target_header("content-type", ct_value);

            let b64 = base64::engine::general_purpose::STANDARD.encode(&body);

            // The multipart document is the request body for the backend. The
            // executor decodes a `body_b64` original_data into raw bytes.
            envelope.original_data = serde_json::json!({ "body_b64": b64.clone() });

            // Also keep body_b64 in normalized_data for later middleware.
            let mut new_nd = nd.clone();
            if let Some(obj) = new_nd.as_object_mut() {
                obj.insert("body_b64".to_string(), Value::String(b64));
            } else {
                new_nd = serde_json::json!({
                    "body_b64": b64
                });
            }
            envelope.normalized_data = Some(new_nd);
        } else {
            debug!("dicom_to_dicomweb: Store has no DIMSE adapter instance; passing through");
        }

        Ok(())
    }

    /// Transform C-GET/C-MOVE request from DIMSE to WADO-RS GET
    fn transform_cget_cmove_request(
        &self,
        envelope: &mut RequestEnvelope<Value>,
    ) -> Result<(), Error> {
        let nd = envelope.normalized_data.clone().unwrap_or(Value::Null);
        let wrapper = nd;
        let identifier = wrapper.get("identifier").and_then(|v| v.as_object());

        if let Some(ident) = identifier {
            // Extract UIDs
            let study_uid = path_safe_uid(ident, "0020000D")?;
            let series_uid = path_safe_uid(ident, "0020000E")?;
            let instance_uid = path_safe_uid(ident, "00080018")?;

            let uri = if !instance_uid.is_empty() && !series_uid.is_empty() && !study_uid.is_empty()
            {
                format!(
                    "/studies/{}/series/{}/instances/{}",
                    study_uid, series_uid, instance_uid
                )
            } else if !series_uid.is_empty() && !study_uid.is_empty() {
                format!("/studies/{}/series/{}", study_uid, series_uid)
            } else if !study_uid.is_empty() {
                format!("/studies/{}", study_uid)
            } else {
                "/studies".to_string()
            };

            envelope.request_details.method = "GET".to_string();
            envelope.request_details.uri = uri.clone();

            let mut headers = HashMap::new();
            // Request multipart/related for instances
            let accept_value = "multipart/related; type=\"application/dicom\"".to_string();
            headers.insert("accept".to_string(), accept_value.clone());
            envelope.request_details.headers = headers;

            // Mirror method/uri/headers into target_details for backend
            envelope.set_target_method("GET");
            envelope.set_target_uri(uri);
            envelope.set_target_header("accept", accept_value);

            envelope.original_data = Value::Null;
            envelope.normalized_data = None;
        }

        Ok(())
    }

    /// True when the response envelope holds a body that was not parsed as JSON:
    /// text kept as a string, or bytes kept under `body_b64`.
    fn is_non_json_body(data: &Value) -> bool {
        data.is_string() || data.get("body_b64").is_some_and(Value::is_string)
    }

    /// Transform C-FIND response from QIDO-RS JSON to DIMSE format
    fn transform_cfind_response(
        &self,
        envelope: &mut ResponseEnvelope<Value>,
    ) -> Result<(), Error> {
        let http_status = envelope.response_details.status;

        // Check for HTTP errors
        if http_status >= 400 {
            let dicom_status = Self::http_to_dicom_status(http_status, "C-FIND");
            warn!(
                "C-FIND backend returned HTTP {}, mapping to DICOM status 0x{:04X}",
                http_status, dicom_status
            );
            envelope.response_details.metadata.insert(
                "dicom_status".to_string(),
                format!("0x{:04X}", dicom_status),
            );
            return Ok(());
        }

        // QIDO-RS returns JSON array in normalized_data (auto-parsed by HTTP backend)
        // or in original_data if it's already a Value
        let results = envelope
            .normalized_data
            .as_ref()
            .or(Some(&envelope.original_data))
            .cloned();

        if let Some(data) = results {
            // A string or a `body_b64` wrapper means the body was not JSON (an
            // HTML login page, a proxy error page). It is not a match.
            if Self::is_non_json_body(&data) {
                let dicom_status = dicom_status::FAILURE_UNABLE_TO_PROCESS;
                warn!(
                    "C-FIND QIDO-RS response with HTTP {} is not JSON (content-type {:?}), mapping to DICOM status 0x{:04X}",
                    http_status,
                    envelope.response_details.headers.get("content-type"),
                    dicom_status
                );
                envelope.response_details.metadata.insert(
                    "dicom_status".to_string(),
                    format!("0x{:04X}", dicom_status),
                );
                return Ok(());
            }

            // Validate it's an array
            if data.is_array() {
                let count = data.as_array().map(|a| a.len()).unwrap_or(0);
                debug!("C-FIND QIDO-RS response contains {} results", count);

                // Store result count in metadata for PipelineQueryProvider
                envelope
                    .response_details
                    .metadata
                    .insert("result_count".to_string(), count.to_string());

                // Mark as successful DICOM status
                envelope.response_details.metadata.insert(
                    "dicom_status".to_string(),
                    format!("0x{:04X}", dicom_status::SUCCESS),
                );
            } else if data.is_null() {
                // Empty response = no matches
                debug!("C-FIND QIDO-RS response is null, treating as empty result set");
                envelope
                    .response_details
                    .metadata
                    .insert("result_count".to_string(), "0".to_string());
                envelope.response_details.metadata.insert(
                    "dicom_status".to_string(),
                    format!("0x{:04X}", dicom_status::SUCCESS),
                );
                // Set normalized_data to empty array
                envelope.normalized_data = Some(serde_json::json!([]));
            } else {
                // Single object response (some servers return this for single match)
                debug!("C-FIND QIDO-RS response is single object, wrapping in array");
                envelope
                    .response_details
                    .metadata
                    .insert("result_count".to_string(), "1".to_string());
                envelope.response_details.metadata.insert(
                    "dicom_status".to_string(),
                    format!("0x{:04X}", dicom_status::SUCCESS),
                );
                // Wrap single object in array for consistent handling
                envelope.normalized_data = Some(serde_json::json!([data.clone()]));
            }
        } else {
            // No data at all
            debug!("C-FIND response has no data");
            envelope
                .response_details
                .metadata
                .insert("result_count".to_string(), "0".to_string());
            envelope.normalized_data = Some(serde_json::json!([]));
        }

        Ok(())
    }

    /// Transform C-STORE response from STOW-RS to DIMSE format
    fn transform_cstore_response(
        &self,
        envelope: &mut ResponseEnvelope<Value>,
    ) -> Result<(), Error> {
        let http_status = envelope.response_details.status;

        // Map HTTP status to DICOM status
        let dicom_status = Self::http_to_dicom_status(http_status, "C-STORE");

        if http_status >= 200 && http_status < 300 {
            debug!(
                "C-STORE STOW-RS succeeded with HTTP {}, DICOM status 0x{:04X}",
                http_status, dicom_status
            );

            // Parse STOW-RS response for stored instance UIDs
            if let Some(ref data) = envelope.normalized_data {
                // STOW-RS returns stored instances info
                if data.get("00081199").is_some() {
                    // ReferencedSOPSequence is present
                    debug!("STOW-RS response contains ReferencedSOPSequence");
                }
                if let Some(failed) = data.get("00081198") {
                    // FailedSOPSequence
                    if let Some(arr) = failed.get("Value").and_then(|v| v.as_array()) {
                        if !arr.is_empty() {
                            warn!("STOW-RS reported {} failed instances", arr.len());
                            // Still return success if some instances were stored
                        }
                    }
                }
            }
        } else {
            warn!(
                "C-STORE STOW-RS failed with HTTP {}, DICOM status 0x{:04X}",
                http_status, dicom_status
            );
        }

        // Store DICOM status in metadata
        envelope.response_details.metadata.insert(
            "dicom_status".to_string(),
            format!("0x{:04X}", dicom_status),
        );

        Ok(())
    }

    /// Transform C-GET/C-MOVE response from WADO-RS to DIMSE format
    fn transform_cget_cmove_response(
        &self,
        envelope: &mut ResponseEnvelope<Value>,
    ) -> Result<(), Error> {
        let http_status = envelope.response_details.status;

        // Map the Command operation to a DIMSE operation name for status mapping
        use crate::models::envelope::command::Operation;
        let op = match envelope.resolve_operation() {
            Some(Operation::Query) => "C-FIND",
            Some(Operation::Retrieve) => "C-GET",
            Some(Operation::Move) => "C-MOVE",
            Some(Operation::Store) => "C-STORE",
            Some(Operation::Ping) => "C-ECHO",
            _ => "C-GET",
        };

        // Check for HTTP errors
        if http_status >= 400 {
            let dicom_status = Self::http_to_dicom_status(http_status, op);
            warn!(
                "{} backend returned HTTP {}, mapping to DICOM status 0x{:04X}",
                op, http_status, dicom_status
            );
            envelope.response_details.metadata.insert(
                "dicom_status".to_string(),
                format!("0x{:04X}", dicom_status),
            );
            return Ok(());
        }

        // Check content-type for multipart handling
        let content_type = envelope
            .response_details
            .headers
            .get("content-type")
            .or_else(|| envelope.response_details.headers.get("Content-Type"))
            .cloned()
            .unwrap_or_default();

        debug!("C-GET/C-MOVE response content-type: {}", content_type);

        if content_type.contains("multipart/related") {
            // Multipart WADO-RS response containing DICOM instances
            // Parse and extract DICOM parts
            self.parse_multipart_wado_response(envelope, &content_type)?;
        } else if content_type.contains("application/dicom") {
            // Single DICOM instance response
            debug!("C-GET/C-MOVE received single DICOM instance");
            envelope
                .response_details
                .metadata
                .insert("dataset_count".to_string(), "1".to_string());
            envelope.response_details.metadata.insert(
                "dicom_status".to_string(),
                format!("0x{:04X}", dicom_status::SUCCESS),
            );
        } else if content_type.contains("application/dicom+json") {
            // JSON metadata response (WADO-RS metadata endpoint)
            debug!("C-GET/C-MOVE received DICOM JSON metadata");
            envelope.response_details.metadata.insert(
                "dicom_status".to_string(),
                format!("0x{:04X}", dicom_status::SUCCESS),
            );
        } else if content_type.starts_with("image/") {
            // Image response from rendered/thumbnail DICOMweb endpoints.
            // The backend (a DICOMweb server) already performed server-side rendering
            // and returned a ready-to-serve image (e.g., image/jpeg, image/png).
            // Pass through as-is — the content-type and body are preserved on the
            // envelope for the DICOMweb endpoint to return directly in the HTTP response.
            debug!(
                "C-GET/C-MOVE received image response (rendered/thumbnail passthrough): {}",
                content_type
            );
            envelope.response_details.metadata.insert(
                "dicom_status".to_string(),
                format!("0x{:04X}", dicom_status::SUCCESS),
            );
            // Mark as image passthrough so downstream handlers know not to transform
            envelope.response_details.metadata.insert(
                "response_format".to_string(),
                "image_passthrough".to_string(),
            );
        } else {
            warn!(
                "C-GET/C-MOVE received unexpected content-type: {}",
                content_type
            );
            envelope.response_details.metadata.insert(
                "dicom_status".to_string(),
                format!("0x{:04X}", dicom_status::FAILURE_UNABLE_TO_PROCESS),
            );
        }

        Ok(())
    }

    /// Parse multipart/related WADO-RS response and extract DICOM instances
    fn parse_multipart_wado_response(
        &self,
        envelope: &mut ResponseEnvelope<Value>,
        content_type: &str,
    ) -> Result<(), Error> {
        // Extract boundary from content-type
        let boundary = content_type
            .split(';')
            .find_map(|part| {
                let part = part.trim();
                if part.starts_with("boundary=") {
                    Some(part.trim_start_matches("boundary=").trim_matches('"'))
                } else {
                    None
                }
            })
            .unwrap_or("");

        if boundary.is_empty() {
            warn!("Multipart response missing boundary");
            envelope.response_details.metadata.insert(
                "dicom_status".to_string(),
                format!("0x{:04X}", dicom_status::FAILURE_UNABLE_TO_PROCESS),
            );
            return Ok(());
        }

        debug!(
            "Parsing multipart WADO-RS response with boundary: {}",
            boundary
        );

        // Store boundary in metadata for downstream consumers
        envelope
            .response_details
            .metadata
            .insert("multipart_boundary".to_string(), boundary.to_string());
        envelope
            .response_details
            .metadata
            .insert("response_format".to_string(), "multipart/dicom".to_string());

        // Try to extract body_b64 from normalized_data (set by to_json() for binary content)
        let body_bytes = if let Some(ref nd) = envelope.normalized_data {
            if let Some(b64) = nd.get("body_b64").and_then(|v| v.as_str()) {
                use base64::Engine;
                base64::engine::general_purpose::STANDARD.decode(b64).ok()
            } else {
                None
            }
        } else if let Some(b64) = envelope
            .original_data
            .get("body_b64")
            .and_then(|v| v.as_str())
        {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.decode(b64).ok()
        } else {
            None
        };

        if let Some(bytes) = body_bytes {
            // Parse multipart body into individual DICOM datasets
            let parts = Self::parse_multipart_binary(&bytes, boundary);
            let dataset_count = parts.len();

            debug!(
                "Parsed {} DICOM datasets from multipart response",
                dataset_count
            );

            // Store parts as base64-encoded array for downstream consumption
            use base64::Engine;
            let parts_b64: Vec<Value> = parts
                .iter()
                .map(|p| {
                    let b64 = base64::engine::general_purpose::STANDARD.encode(p);
                    serde_json::json!({ "data_b64": b64, "size": p.len() })
                })
                .collect();

            envelope.normalized_data = Some(serde_json::json!({
                "datasets": parts_b64,
                "dataset_count": dataset_count
            }));

            envelope
                .response_details
                .metadata
                .insert("dataset_count".to_string(), dataset_count.to_string());
        } else {
            debug!("No body_b64 found in response, multipart parsing skipped");
        }

        // Mark as successful
        envelope.response_details.metadata.insert(
            "dicom_status".to_string(),
            format!("0x{:04X}", dicom_status::SUCCESS),
        );

        Ok(())
    }

    /// Parse multipart body into individual parts (binary-safe)
    fn parse_multipart_binary(body: &[u8], boundary: &str) -> Vec<Vec<u8>> {
        let delimiter = format!("--{}", boundary);
        let delimiter_bytes = delimiter.as_bytes();

        let mut parts = Vec::new();
        let mut start = 0;

        // Find first delimiter
        while let Some(pos) = Self::find_subsequence(&body[start..], delimiter_bytes) {
            let abs_pos = start + pos;
            // Skip past delimiter
            let content_start = abs_pos + delimiter_bytes.len();

            // Check for terminator (--boundary--)
            if body.get(content_start..content_start + 2) == Some(b"--") {
                break;
            }

            // Skip CRLF after delimiter
            let content_start = if body.get(content_start..content_start + 2) == Some(b"\r\n") {
                content_start + 2
            } else {
                content_start
            };

            // Find next delimiter
            if let Some(next_pos) = Self::find_subsequence(&body[content_start..], delimiter_bytes)
            {
                let part_bytes = &body[content_start..content_start + next_pos];

                // Find end of headers (double CRLF)
                if let Some(body_start) = Self::find_subsequence(part_bytes, b"\r\n\r\n") {
                    let actual_body = &part_bytes[body_start + 4..];
                    // Trim trailing CRLF before next boundary
                    let trimmed = actual_body.strip_suffix(b"\r\n").unwrap_or(actual_body);
                    if !trimmed.is_empty() {
                        parts.push(trimmed.to_vec());
                    }
                }
                start = content_start + next_pos;
            } else {
                break;
            }
        }

        parts
    }

    /// Find subsequence in byte slice
    fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        if needle.is_empty() {
            return Some(0);
        }
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    /// Map HTTP status code to DICOM status code
    /// `operation` should be one of: "C-FIND", "C-STORE", "C-GET", "C-MOVE"
    fn http_to_dicom_status(http_status: u16, operation: &str) -> u16 {
        match http_status {
            200..=299 => dicom_status::SUCCESS,
            400 => dicom_status::FAILURE_IDENTIFIER_DOES_NOT_MATCH, // Bad Request
            404 => {
                // For C-FIND, 404 means no matches (success with zero results)
                // For other operations, 404 is a failure (resource not found)
                if operation == "C-FIND" {
                    dicom_status::SUCCESS
                } else {
                    dicom_status::FAILURE_UNABLE_TO_PROCESS
                }
            }
            409 => dicom_status::WARNING_SUBOPS_COMPLETE_WITH_FAILURES, // Conflict
            413 => dicom_status::FAILURE_OUT_OF_RESOURCES,              // Payload Too Large
            500..=599 => dicom_status::FAILURE_UNABLE_TO_PROCESS,
            _ => dicom_status::FAILURE_UNABLE_TO_PROCESS,
        }
    }
}

/// Read a UID from a C-GET or C-MOVE identifier for use in a WADO-RS path.
///
/// Returns an empty string when the UID is absent. A present value must follow
/// the PS3.5 UID syntax of dot-separated digit groups. The value comes from the
/// client and goes into the backend's URL, so a value such as `../admin` could
/// otherwise leave `/studies` with Harmony's credential. The error omits the
/// value, because identifiers can hold patient data.
fn path_safe_uid<'a>(identifier: &'a Map<String, Value>, tag: &str) -> Result<&'a str, Error> {
    let uid = identifier
        .get(tag)
        .and_then(|v| v.get("Value"))
        .and_then(|a| a.get(0))
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .trim_end_matches(['\0', ' ']);
    let valid = uid.is_empty()
        || uid
            .split('.')
            .all(|group| !group.is_empty() && group.bytes().all(|byte| byte.is_ascii_digit()));
    if valid {
        Ok(uid)
    } else {
        Err(Error::from(format!(
            "DICOM identifier tag {} does not hold a valid UID",
            tag
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::envelope::command::{Command, Operation};
    use crate::models::envelope::envelope::RequestDetails;

    /// Runs a backend response through the same conversions the executor
    /// applies, then through the middleware's response side.
    #[test]
    fn path_safe_uid_accepts_uids_and_absent_values() {
        let identifier = serde_json::json!({
            "0020000D": { "Value": ["1.2.840.10008 \0"] },
        });
        let identifier = identifier.as_object().unwrap();
        assert_eq!(
            path_safe_uid(identifier, "0020000D").unwrap(),
            "1.2.840.10008"
        );
        assert_eq!(path_safe_uid(identifier, "0020000E").unwrap(), "");
    }

    #[test]
    fn path_safe_uid_rejects_path_syntax() {
        for value in [
            "..",
            "../../admin",
            "%2e%2e",
            "1.2/../3",
            "1..2",
            ".1",
            "1.",
            "1.2?x=1",
        ] {
            let identifier = serde_json::json!({ "0020000D": { "Value": [value] } });
            assert!(
                path_safe_uid(identifier.as_object().unwrap(), "0020000D").is_err(),
                "{}",
                value
            );
        }
    }

    async fn qido_response_after_right(
        status: u16,
        content_type: &str,
        body: &[u8],
    ) -> ResponseEnvelope<Value> {
        let headers = HashMap::from([("content-type".to_string(), content_type.to_string())]);
        let backend_response = ResponseEnvelope::from_backend_with_command(
            RequestDetails::default(),
            status,
            headers,
            body.to_vec(),
            None,
            Some(Command::new(Operation::Query)),
        );
        let json_envelope = backend_response.to_json().expect("to_json failed");
        DicomToDicomwebMiddleware::new()
            .right(json_envelope)
            .await
            .expect("right failed")
    }

    fn metadata<'a>(envelope: &'a ResponseEnvelope<Value>, key: &str) -> Option<&'a str> {
        envelope
            .response_details
            .metadata
            .get(key)
            .map(String::as_str)
    }

    #[tokio::test]
    async fn cfind_counts_the_results_in_a_json_array() {
        let envelope = qido_response_after_right(
            200,
            "application/dicom+json",
            br#"[{"0020000D":{"vr":"UI","Value":["1.2.3"]}},{"0020000D":{"vr":"UI","Value":["1.2.4"]}}]"#,
        )
        .await;
        assert_eq!(metadata(&envelope, "result_count"), Some("2"));
        assert_eq!(metadata(&envelope, "dicom_status"), Some("0x0000"));
    }

    #[tokio::test]
    async fn cfind_treats_an_empty_json_response_as_no_matches() {
        let envelope = qido_response_after_right(200, "application/dicom+json", b"").await;
        assert_eq!(metadata(&envelope, "result_count"), Some("0"));
        assert_eq!(metadata(&envelope, "dicom_status"), Some("0x0000"));
    }

    #[tokio::test]
    async fn cfind_fails_when_a_200_response_is_html() {
        let envelope = qido_response_after_right(
            200,
            "text/html",
            b"<html><body>Please sign in</body></html>",
        )
        .await;
        assert_eq!(metadata(&envelope, "dicom_status"), Some("0xC000"));
        assert_ne!(
            metadata(&envelope, "result_count"),
            Some("1"),
            "an HTML page is not a match"
        );
    }

    #[tokio::test]
    async fn cfind_fails_when_a_200_response_is_labelled_json_but_is_not() {
        let envelope = qido_response_after_right(
            200,
            "application/dicom+json",
            b"<html>502 Bad Gateway</html>",
        )
        .await;
        assert_eq!(metadata(&envelope, "dicom_status"), Some("0xC000"));
        assert_ne!(metadata(&envelope, "result_count"), Some("1"));
    }

    #[tokio::test]
    async fn cfind_maps_a_404_to_no_matches() {
        let envelope = qido_response_after_right(404, "text/html", b"<h1>Not found</h1>").await;
        assert_eq!(metadata(&envelope, "dicom_status"), Some("0x0000"));
    }

    fn cstore_request(body: Value) -> RequestEnvelope<Value> {
        crate::models::envelope::envelope::RequestEnvelopeBuilder::new()
            .method("POST")
            .uri("dimse://scp/store")
            .command(Some(Command::new(Operation::Store)))
            .original_data(body.clone())
            .normalized_data(Some(body))
            .build()
            .expect("build envelope")
    }

    fn sent_body(envelope: &RequestEnvelope<Value>) -> Vec<u8> {
        let b64 = envelope.original_data["body_b64"]
            .as_str()
            .expect("a STOW-RS body");
        base64::engine::general_purpose::STANDARD
            .decode(b64)
            .expect("valid base64")
    }

    #[tokio::test]
    async fn cstore_sends_the_local_instance_as_stow_rs() {
        let dir = tempfile::tempdir().expect("temp dir");
        let instance = dir.path().join("instance.dcm");
        std::fs::write(&instance, b"LOCAL_INSTANCE_BYTES").expect("write instance");
        let mut envelope = cstore_request(serde_json::json!({ "dataset": {} }));
        envelope.in_process.local_instance = Some(
            crate::models::envelope::envelope::LocalInstanceFile::new(instance),
        );

        let out = DicomToDicomwebMiddleware::new()
            .left(envelope)
            .await
            .expect("middleware left");

        assert_eq!(out.request_details.uri, "/studies");
        let sent = String::from_utf8_lossy(&sent_body(&out)).to_string();
        assert!(sent.contains("LOCAL_INSTANCE_BYTES"), "{sent}");
    }

    /// A request from an HTTP endpoint can carry a `Store` command and any
    /// JSON body. A `file` path in that body must never be read.
    #[tokio::test]
    async fn cstore_never_reads_a_file_named_in_the_body() {
        let dir = tempfile::tempdir().expect("temp dir");
        let secret = dir.path().join("secret.txt");
        std::fs::write(&secret, b"HOST_SECRET_MARKER").expect("write secret");
        let body = serde_json::json!({ "file": secret.to_string_lossy() });

        let out = DicomToDicomwebMiddleware::new()
            .left(cstore_request(body.clone()))
            .await
            .expect("middleware left");

        assert_eq!(out.original_data, body, "the request passes through");
        assert_eq!(out.normalized_data, Some(body));
        assert!(out.original_data.get("body_b64").is_none());
    }
}
