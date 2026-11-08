use crate::config::config::ConfigError;
use crate::models::connection::ConnectionConfig;
use crate::models::envelope::envelope::{RequestEnvelope, ResponseEnvelope};
use crate::models::services::services::{ServiceHandler, ServiceType};
use crate::models::services::types::http::HttpEndpoint;
use crate::router::route_config::RouteConfig;
use crate::utils::Error;
use async_trait::async_trait;
use axum::{body::Body, response::Response};
use base64::Engine;
use http::Method;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;

#[derive(Debug, Deserialize)]
pub struct DicomwebEndpoint {}

impl DicomwebEndpoint {
    /// Handle DICOMweb-specific response types with appropriate HTTP semantics
    async fn handle_dicomweb_response(
        &self,
        response_type: &str,
        nd: &Value,
    ) -> Result<Response, Error> {
        let data = nd.get("dicomweb_data");
        let metadata = nd.get("dicomweb_metadata").and_then(|v| v.as_object());

        match response_type {
            "qido_json" => {
                // QIDO-RS responses: application/dicom+json
                // According to DICOMweb spec, return 204 No Content for successful queries with no results
                let json_data = data.cloned().unwrap_or(Value::Array(vec![]));

                // Check metadata to determine if results were found
                let has_results = metadata
                    .and_then(|m| m.get("has_results"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or({
                        // Fallback: check data content if metadata is missing
                        match &json_data {
                            Value::Array(arr) => !arr.is_empty(),
                            _ => true,
                        }
                    });

                let status = if has_results {
                    http::StatusCode::OK
                } else {
                    http::StatusCode::NO_CONTENT
                };

                let body_str = serde_json::to_string(&json_data)
                    .map_err(|_| Error::from("Failed to serialize QIDO JSON"))?;

                Response::builder()
                    .status(status)
                    .header("content-type", "application/dicom+json")
                    .body(Body::from(body_str))
                    .map_err(|_| Error::from("Failed to construct QIDO response"))
            }
            "wado_metadata" => {
                // WADO-RS metadata responses: application/dicom+json
                let json_data = data.cloned().unwrap_or(Value::Array(vec![]));

                // Determine status based on whether we have data
                let has_data = match &json_data {
                    Value::Array(arr) => !arr.is_empty(),
                    Value::Object(_) => true, // Single object is considered data
                    _ => false,
                };

                let status = if has_data {
                    http::StatusCode::OK
                } else {
                    http::StatusCode::NO_CONTENT
                };

                let body_str = serde_json::to_string(&json_data)
                    .map_err(|_| Error::from("Failed to serialize WADO metadata JSON"))?;

                Response::builder()
                    .status(status)
                    .header("content-type", "application/dicom+json")
                    .body(Body::from(body_str))
                    .map_err(|_| Error::from("Failed to construct WADO metadata response"))
            }
            "wado_instance" => {
                // WADO-RS instance responses: multipart/related; type="application/dicom"
                if let Some(meta) = metadata {
                    if let (Some(boundary), Some(body_b64)) = (
                        meta.get("boundary").and_then(|v| v.as_str()),
                        meta.get("body_b64").and_then(|v| v.as_str()),
                    ) {
                        let bytes = base64::engine::general_purpose::STANDARD
                            .decode(body_b64)
                            .map_err(|_| Error::from("Failed to decode WADO instance body_b64"))?;

                        let content_type = format!(
                            "multipart/related; type=\"application/dicom\"; boundary={}",
                            boundary
                        );

                        return Response::builder()
                            .status(http::StatusCode::OK)
                            .header("content-type", content_type)
                            .body(Body::from(bytes))
                            .map_err(|_| {
                                Error::from("Failed to construct WADO instance response")
                            });
                    }
                }
                // Fallback to error if metadata is missing
                Response::builder()
                    .status(http::StatusCode::INTERNAL_SERVER_ERROR)
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"error":"Missing instance data"}"#))
                    .map_err(|_| Error::from("Failed to construct error response"))
            }
            "wado_frames" => {
                // WADO-RS frame responses: image/jpeg, image/png, or multipart
                if let Some(meta) = metadata {
                    let content_type = meta
                        .get("content_type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("image/jpeg");
                    let is_single_frame = meta
                        .get("is_single_frame")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true);

                    if let Some(body_b64) = meta.get("body_b64").and_then(|v| v.as_str()) {
                        let bytes = base64::engine::general_purpose::STANDARD
                            .decode(body_b64)
                            .map_err(|_| Error::from("Failed to decode frames body_b64"))?;

                        let final_content_type = if is_single_frame {
                            content_type.to_string()
                        } else if let Some(boundary) = meta.get("boundary").and_then(|v| v.as_str())
                        {
                            format!(
                                "multipart/related; type=\"{}\"; boundary={}",
                                content_type, boundary
                            )
                        } else {
                            content_type.to_string()
                        };

                        return Response::builder()
                            .status(http::StatusCode::OK)
                            .header("content-type", final_content_type)
                            .body(Body::from(bytes))
                            .map_err(|_| Error::from("Failed to construct frames response"));
                    }
                }
                // Fallback to error if metadata is missing
                Response::builder()
                    .status(http::StatusCode::INTERNAL_SERVER_ERROR)
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"error":"Missing frame data"}"#))
                    .map_err(|_| Error::from("Failed to construct error response"))
            }
            "stow_json" => {
                // STOW-RS Store Instances Response (PS3.18 10.5.3). The status
                // carries the outcome and PS3.18 allows only 200, 202 or 409.
                // Anything else is a defect upstream. It is never defaulted.
                let raw_status = metadata.and_then(|m| m.get("status"));
                let status = raw_status
                    .and_then(|v| v.as_u64())
                    .and_then(|s| match s {
                        200 => Some(http::StatusCode::OK),
                        202 => Some(http::StatusCode::ACCEPTED),
                        409 => Some(http::StatusCode::CONFLICT),
                        _ => None,
                    })
                    .ok_or_else(|| {
                        let msg = format!(
                            "STOW-RS response has no valid dicomweb_metadata.status (got {:?})",
                            raw_status
                        );
                        // The HTTP adapter drops the error text when it maps
                        // this to a 500, so log it here.
                        tracing::error!("{}", msg);
                        Error::from(msg)
                    })?;
                let json_data = data.ok_or_else(|| {
                    let msg = "STOW-RS response has no dicomweb_data";
                    tracing::error!("{}", msg);
                    Error::from(msg)
                })?;
                let body_str = serde_json::to_string(json_data)
                    .map_err(|_| Error::from("Failed to serialize STOW-RS response JSON"))?;

                Response::builder()
                    .status(status)
                    .header("content-type", "application/dicom+json")
                    .body(Body::from(body_str))
                    .map_err(|_| Error::from("Failed to construct STOW-RS response"))
            }
            "capabilities" => {
                // Capabilities response: return the services JSON directly
                let json_data = data.cloned().unwrap_or(serde_json::json!({}));
                let body_str = serde_json::to_string(&json_data)
                    .map_err(|_| Error::from("Failed to serialize capabilities JSON"))?;

                Response::builder()
                    .status(http::StatusCode::OK)
                    .header("content-type", "application/json")
                    .body(Body::from(body_str))
                    .map_err(|_| Error::from("Failed to construct capabilities response"))
            }
            "wado_rendered" | "wado_thumbnail" => {
                // WADO-RS rendered/thumbnail responses: image/jpeg, image/png, or similar.
                // The image data is base64-encoded in metadata.body_b64 with the content-type
                // in metadata.content_type. This path is used when a middleware explicitly
                // packages a rendered image (e.g., from server-side DICOM pixel decoding).
                if let Some(meta) = metadata {
                    let content_type = meta
                        .get("content_type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("image/jpeg");

                    if let Some(body_b64) = meta.get("body_b64").and_then(|v| v.as_str()) {
                        let bytes = base64::engine::general_purpose::STANDARD
                            .decode(body_b64)
                            .map_err(|_| Error::from("Failed to decode rendered body_b64"))?;

                        return Response::builder()
                            .status(http::StatusCode::OK)
                            .header("content-type", content_type)
                            .body(Body::from(bytes))
                            .map_err(|_| Error::from("Failed to construct rendered response"));
                    }
                }
                // Fallback to error if metadata is missing
                Response::builder()
                    .status(http::StatusCode::INTERNAL_SERVER_ERROR)
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"error":"Missing rendered image data"}"#))
                    .map_err(|_| Error::from("Failed to construct error response"))
            }
            "wado_frames_error" => {
                // Handle frame decoding errors
                let error_msg = metadata
                    .and_then(|m| m.get("message"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("Unable to decode frames for requested instance");

                let error_response = serde_json::json!({
                    "error": "UnsupportedTransferSyntax",
                    "message": error_msg,
                });

                let body_str = serde_json::to_string(&error_response)
                    .map_err(|_| Error::from("Failed to serialize error response"))?;

                Response::builder()
                    .status(http::StatusCode::NOT_ACCEPTABLE)
                    .header("content-type", "application/json")
                    .body(Body::from(body_str))
                    .map_err(|_| Error::from("Failed to construct error response"))
            }
            _ => {
                // Unknown response type - serialize as JSON
                let body_str = serde_json::to_string(nd)
                    .map_err(|_| Error::from("Failed to serialize unknown response type"))?;

                Response::builder()
                    .status(http::StatusCode::OK)
                    .header("content-type", "application/json")
                    .body(Body::from(body_str))
                    .map_err(|_| Error::from("Failed to construct response"))
            }
        }
    }
}

#[async_trait]
impl ServiceType for DicomwebEndpoint {
    fn validate(&self, _options: &HashMap<String, Value>) -> Result<(), ConfigError> {
        // All path configuration options are optional per the DSL schema:
        // - options.path_prefix (optional)
        // - connection.base_path (optional)
        // If none are provided, the service will use an empty prefix in build_router()
        Ok(())
    }

    fn build_router(&self, options: &HashMap<String, Value>) -> Vec<RouteConfig> {
        // DICOMweb exposes specific QIDO-RS and WADO-RS routes
        let mut path_prefix = options
            .get("path_prefix")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        if path_prefix.is_empty() {
            if let Some(conn_json) = options.get("connection") {
                if let Ok(conn) = serde_json::from_value::<ConnectionConfig>(conn_json.clone()) {
                    path_prefix = conn.base_path.unwrap_or_default();
                }
            }
        }

        let base = path_prefix.trim_end_matches('/');

        let routes = vec![
            // === QIDO-RS: Search ===
            RouteConfig {
                path: format!("{}/studies", base),
                methods: vec![Method::GET, Method::POST],
                description: Some("QIDO-RS: Search studies; STOW-RS: Store instances".to_string()),
            },
            RouteConfig {
                path: format!("{}/studies/{{study_uid}}", base),
                methods: vec![Method::GET, Method::POST, Method::DELETE],
                description: Some("QIDO-RS: Query study; STOW-RS: Store to study; DELETE: Delete study".to_string()),
            },
            RouteConfig {
                path: format!("{}/series", base),
                methods: vec![Method::GET],
                description: Some("QIDO-RS: Search all series".to_string()),
            },
            RouteConfig {
                path: format!("{}/studies/{{study_uid}}/series", base),
                methods: vec![Method::GET],
                description: Some("QIDO-RS: Search series in study".to_string()),
            },
            RouteConfig {
                path: format!("{}/studies/{{study_uid}}/series/{{series_uid}}", base),
                methods: vec![Method::GET, Method::DELETE],
                description: Some("QIDO-RS: Query series; DELETE: Delete series".to_string()),
            },
            RouteConfig {
                path: format!("{}/instances", base),
                methods: vec![Method::GET],
                description: Some("QIDO-RS: Search all instances".to_string()),
            },
            RouteConfig {
                path: format!("{}/studies/{{study_uid}}/series/{{series_uid}}/instances", base),
                methods: vec![Method::GET],
                description: Some("QIDO-RS: Search instances in series".to_string()),
            },
            RouteConfig {
                path: format!("{}/studies/{{study_uid}}/series/{{series_uid}}/instances/{{instance_uid}}", base),
                methods: vec![Method::GET, Method::DELETE],
                description: Some("WADO-RS: Retrieve instance; DELETE: Delete instance".to_string()),
            },
            // === WADO-RS: Metadata ===
            RouteConfig {
                path: format!("{}/studies/{{study_uid}}/metadata", base),
                methods: vec![Method::GET],
                description: Some("WADO-RS: Retrieve study metadata".to_string()),
            },
            RouteConfig {
                path: format!("{}/studies/{{study_uid}}/series/{{series_uid}}/metadata", base),
                methods: vec![Method::GET],
                description: Some("WADO-RS: Retrieve series metadata".to_string()),
            },
            RouteConfig {
                path: format!("{}/studies/{{study_uid}}/series/{{series_uid}}/instances/{{instance_uid}}/metadata", base),
                methods: vec![Method::GET],
                description: Some("WADO-RS: Retrieve instance metadata".to_string()),
            },
            // === WADO-RS: Frames ===
            RouteConfig {
                path: format!("{}/studies/{{study_uid}}/series/{{series_uid}}/instances/{{instance_uid}}/frames/{{frame_numbers}}", base),
                methods: vec![Method::GET],
                description: Some("WADO-RS: Retrieve pixel data frames".to_string()),
            },
            // === WADO-RS: Rendered / Thumbnail ===
            RouteConfig {
                path: format!("{}/studies/{{study_uid}}/rendered", base),
                methods: vec![Method::GET],
                description: Some("WADO-RS: Rendered study".to_string()),
            },
            RouteConfig {
                path: format!("{}/studies/{{study_uid}}/series/{{series_uid}}/rendered", base),
                methods: vec![Method::GET],
                description: Some("WADO-RS: Rendered series".to_string()),
            },
            RouteConfig {
                path: format!("{}/studies/{{study_uid}}/series/{{series_uid}}/instances/{{instance_uid}}/rendered", base),
                methods: vec![Method::GET],
                description: Some("WADO-RS: Rendered instance".to_string()),
            },
            RouteConfig {
                path: format!("{}/studies/{{study_uid}}/thumbnail", base),
                methods: vec![Method::GET],
                description: Some("WADO-RS: Study thumbnail".to_string()),
            },
            RouteConfig {
                path: format!("{}/studies/{{study_uid}}/series/{{series_uid}}/thumbnail", base),
                methods: vec![Method::GET],
                description: Some("WADO-RS: Series thumbnail".to_string()),
            },
            RouteConfig {
                path: format!("{}/studies/{{study_uid}}/series/{{series_uid}}/instances/{{instance_uid}}/thumbnail", base),
                methods: vec![Method::GET],
                description: Some("WADO-RS: Instance thumbnail".to_string()),
            },
            // === WADO-RS: Bulk data ===
            RouteConfig {
                path: format!("{}/bulkdata/{{*bulk_data_uri}}", base),
                methods: vec![Method::GET],
                description: Some("WADO-RS: Bulk data retrieval".to_string()),
            },
            // === Capabilities ===
            RouteConfig {
                path: format!("{}/capabilities", base),
                methods: vec![Method::GET],
                description: Some("DICOMweb: Service capabilities".to_string()),
            },
        ];

        // Add OPTIONS for CORS support on all routes
        routes
            .into_iter()
            .map(|mut rc| {
                if !rc.methods.contains(&http::Method::OPTIONS) {
                    rc.methods.push(http::Method::OPTIONS);
                }
                rc
            })
            .collect()
    }

    async fn build_protocol_envelope(
        &self,
        ctx: crate::models::protocol::ProtocolCtx,
        options: &HashMap<String, Value>,
    ) -> Result<crate::models::envelope::envelope::RequestEnvelope<Vec<u8>>, crate::utils::Error>
    {
        // For HTTP protocol, delegate to HttpEndpoint for consistent HTTP parsing
        if ctx.protocol == crate::models::protocol::Protocol::Http {
            let http = crate::models::services::types::http::HttpEndpoint {};
            return http.build_protocol_envelope(ctx, options).await;
        }
        Err(crate::utils::Error::from(
            "DicomwebEndpoint only supports Protocol::Http envelope building",
        ))
    }
}

#[async_trait]
impl ServiceHandler<Value> for DicomwebEndpoint {
    type ReqBody = Value;

    async fn endpoint_incoming_request(
        &self,
        mut envelope: RequestEnvelope<Vec<u8>>,
        _options: &HashMap<String, Value>,
    ) -> Result<RequestEnvelope<Vec<u8>>, Error> {
        let method = envelope.request_details.method.to_uppercase();
        let subpath = envelope
            .request_details
            .metadata
            .get("path")
            .cloned()
            .unwrap_or_default();

        // Helper: set response meta into normalized_data
        let mut set_response =
            |status: http::StatusCode,
             hdrs: HashMap<String, String>,
             body_str: Option<String>,
             json_obj: Option<serde_json::Value>| {
                let mut resp = serde_json::Map::new();
                resp.insert("status".to_string(), serde_json::json!(status.as_u16()));
                if !hdrs.is_empty() {
                    resp.insert("headers".to_string(), serde_json::json!(hdrs));
                }
                if let Some(s) = body_str {
                    resp.insert("body".to_string(), serde_json::json!(s));
                }
                if let Some(j) = json_obj {
                    resp.insert("json".to_string(), j);
                }
                envelope.normalized_data = Some(serde_json::json!({
                    "response": serde_json::Value::Object(resp)
                }));
            };

        // Handle OPTIONS requests for CORS
        if method == "OPTIONS" {
            let mut hdrs = HashMap::new();
            hdrs.insert("access-control-allow-origin".to_string(), "*".to_string());
            hdrs.insert(
                "access-control-allow-methods".to_string(),
                "GET, POST, DELETE, OPTIONS".to_string(),
            );
            hdrs.insert(
                "access-control-allow-headers".to_string(),
                "accept, content-type".to_string(),
            );
            set_response(http::StatusCode::OK, hdrs, None, None);
            // Skip backends for OPTIONS requests
            envelope
                .request_details
                .metadata
                .insert("skip_backends".to_string(), "true".to_string());
            return Ok(envelope);
        }

        // Classify the DICOMweb route and set the appropriate Command
        let parts: Vec<&str> = subpath.split('/').filter(|s| !s.is_empty()).collect();

        // Handle GET /capabilities locally — no backend needed
        if method == "GET" && parts.as_slice() == ["capabilities"] {
            envelope.normalized_data = Some(serde_json::json!({
                "dicomweb_response_type": "capabilities",
                "dicomweb_data": {
                    "dicomweb_services": [
                        {
                            "service": "QIDO-RS",
                            "description": "Query based on ID for DICOM Objects",
                            "resources": ["/studies", "/series", "/instances",
                                          "/studies/{study}/series",
                                          "/studies/{study}/series/{series}/instances"]
                        },
                        {
                            "service": "WADO-RS",
                            "description": "Web Access to DICOM Objects",
                            "resources": ["/studies/{study}",
                                          "/studies/{study}/metadata",
                                          "/studies/{study}/series/{series}",
                                          "/studies/{study}/series/{series}/metadata",
                                          "/studies/{study}/series/{series}/instances/{instance}",
                                          "/studies/{study}/series/{series}/instances/{instance}/metadata",
                                          "/studies/{study}/series/{series}/instances/{instance}/frames/{frames}",
                                          "/studies/{study}/rendered",
                                          "/studies/{study}/series/{series}/rendered",
                                          "/studies/{study}/series/{series}/instances/{instance}/rendered",
                                          "/studies/{study}/thumbnail",
                                          "/studies/{study}/series/{series}/thumbnail",
                                          "/studies/{study}/series/{series}/instances/{instance}/thumbnail",
                                          "/bulkdata/{uri}"]
                        },
                        {
                            "service": "STOW-RS",
                            "description": "Store over the Web",
                            "resources": ["/studies", "/studies/{study}"]
                        },
                        {
                            "service": "DELETE",
                            "description": "Delete DICOM resources",
                            "resources": ["/studies/{study}",
                                          "/studies/{study}/series/{series}",
                                          "/studies/{study}/series/{series}/instances/{instance}"]
                        }
                    ]
                }
            }));
            envelope
                .request_details
                .metadata
                .insert("skip_backends".to_string(), "true".to_string());
            return Ok(envelope);
        }

        use crate::models::envelope::command::{Command, Operation};

        // STOW-RS: extract each application/dicom part from the multipart wrapper
        // before dispatching downstream. The DIMSE store handler expects a single
        // DICOM object (Part 10 or bare dataset); passing the raw multipart body
        // through would cause the DICM magic-byte check and dataset parser to fail.
        if method == "POST" && matches!(parts.as_slice(), ["studies"] | ["studies", _]) {
            let content_type = envelope
                .request_details
                .headers
                .get("content-type")
                .or_else(|| envelope.request_details.headers.get("Content-Type"))
                .cloned()
                .unwrap_or_default();

            if content_type
                .to_ascii_lowercase()
                .contains("multipart/related")
            {
                match crate::models::middleware::types::dicomweb_to_dicom::extract_multipart_dicom_parts(
                    &envelope.original_data,
                    &content_type,
                )
                .await
                {
                    Ok(parts_bytes) => {
                        let count = parts_bytes.len();
                        let parts_b64: Vec<Value> = parts_bytes
                            .iter()
                            .map(|p| {
                                Value::String(
                                    base64::engine::general_purpose::STANDARD.encode(p),
                                )
                            })
                            .collect();

                        // Merge into normalized_data without discarding existing keys.
                        let mut nd_map = envelope
                            .normalized_data
                            .take()
                            .and_then(|v| v.as_object().cloned())
                            .unwrap_or_default();
                        nd_map.insert(
                            "dicom_store_parts".to_string(),
                            Value::Array(parts_b64),
                        );
                        nd_map.insert(
                            "dicom_store_parts_count".to_string(),
                            Value::Number(serde_json::Number::from(count)),
                        );
                        envelope.normalized_data = Some(Value::Object(nd_map));

                        // Set the Store command so downstream middleware and backend
                        // route this correctly, then let normal flow continue.
                        envelope.command =
                            Some(Command::new(Operation::Store).with_source("dicomweb_endpoint"));
                        tracing::debug!(
                            "STOW-RS: extracted {} application/dicom part(s) from multipart body",
                            count
                        );
                        return Ok(envelope);
                    }
                    Err(e) => {
                        tracing::warn!("STOW-RS multipart extraction failed: {}", e);
                        let mut hdrs = HashMap::new();
                        hdrs.insert(
                            "content-type".to_string(),
                            "application/json".to_string(),
                        );
                        let body = serde_json::json!({
                            "error": "Bad Request",
                            "message": format!("STOW-RS multipart parsing failed: {}", e)
                        });
                        set_response(http::StatusCode::BAD_REQUEST, hdrs, None, Some(body));
                        envelope
                            .request_details
                            .metadata
                            .insert("skip_backends".to_string(), "true".to_string());
                        return Ok(envelope);
                    }
                }
            }
        }

        let operation = match (method.as_str(), parts.as_slice()) {
            // === STOW-RS: Store ===
            ("POST", ["studies"]) => Some(Operation::Store),
            ("POST", ["studies", _]) => Some(Operation::Store),

            // === DELETE ===
            ("DELETE", ["studies", _]) => Some(Operation::Delete),
            ("DELETE", ["studies", _, "series", _]) => Some(Operation::Delete),
            ("DELETE", ["studies", _, "series", _, "instances", _]) => Some(Operation::Delete),

            // === QIDO-RS: Search (collection endpoints) ===
            ("GET", ["studies"]) => Some(Operation::Query),
            ("GET", ["series"]) => Some(Operation::Query),
            ("GET", ["instances"]) => Some(Operation::Query),
            ("GET", ["studies", _, "series"]) => Some(Operation::Query),
            ("GET", ["studies", _, "series", _, "instances"]) => Some(Operation::Query),

            // === WADO-RS: Retrieve (specific resources) ===
            ("GET", ["studies", _]) => Some(Operation::Retrieve),
            ("GET", ["studies", _, "series", _]) => Some(Operation::Retrieve),
            ("GET", ["studies", _, "series", _, "instances", _]) => Some(Operation::Retrieve),
            // Metadata
            ("GET", ["studies", _, "metadata"]) => Some(Operation::Retrieve),
            ("GET", ["studies", _, "series", _, "metadata"]) => Some(Operation::Retrieve),
            ("GET", ["studies", _, "series", _, "instances", _, "metadata"]) => {
                Some(Operation::Retrieve)
            }
            // Frames
            ("GET", ["studies", _, "series", _, "instances", _, "frames", _]) => {
                Some(Operation::Retrieve)
            }
            // Rendered
            ("GET", ["studies", _, "rendered"]) => Some(Operation::Retrieve),
            ("GET", ["studies", _, "series", _, "rendered"]) => Some(Operation::Retrieve),
            ("GET", ["studies", _, "series", _, "instances", _, "rendered"]) => {
                Some(Operation::Retrieve)
            }
            // Thumbnail
            ("GET", ["studies", _, "thumbnail"]) => Some(Operation::Retrieve),
            ("GET", ["studies", _, "series", _, "thumbnail"]) => Some(Operation::Retrieve),
            ("GET", ["studies", _, "series", _, "instances", _, "thumbnail"]) => {
                Some(Operation::Retrieve)
            }
            // Bulk data
            ("GET", ["bulkdata", ..]) => Some(Operation::Retrieve),

            _ => None,
        };

        if let Some(op) = operation {
            envelope.command = Some(Command::new(op).with_source("dicomweb_endpoint"));
            return Ok(envelope);
        }

        // Only truly unimplemented endpoints return 501 Not Implemented
        let mut hdrs = HashMap::new();
        hdrs.insert("content-type".to_string(), "application/json".to_string());

        let error_response = serde_json::json!({
            "error": "Not implemented",
            "message": format!("DICOMweb endpoint {} {} is not yet implemented", method, subpath),
            "path": subpath,
            "method": method
        });

        set_response(
            http::StatusCode::NOT_IMPLEMENTED,
            hdrs,
            None,
            Some(error_response),
        );

        // Skip backends for WADO endpoints that are not yet implemented
        envelope
            .request_details
            .metadata
            .insert("skip_backends".to_string(), "true".to_string());

        Ok(envelope)
    }

    async fn backend_outgoing_request(
        &self,
        envelope: RequestEnvelope<Vec<u8>>,
        options: &HashMap<String, Value>,
    ) -> Result<ResponseEnvelope<Vec<u8>>, Error> {
        // Delegate to HttpEndpoint for generic HTTP backend behavior to support STOW-RS and other outbound requests
        let http_endpoint = HttpEndpoint {};
        http_endpoint
            .backend_outgoing_request(envelope, options)
            .await
    }

    async fn endpoint_outgoing_protocol(
        &self,
        envelope: &mut ResponseEnvelope<Vec<u8>>,
        ctx: &crate::models::protocol::ProtocolCtx,
        _options: &HashMap<String, Value>,
    ) -> Result<(), Error> {
        envelope
            .response_details
            .metadata
            .insert("protocol".to_string(), format!("{:?}", ctx.protocol));
        envelope
            .response_details
            .metadata
            .insert("service".to_string(), "dicomweb".to_string());

        // Ensure DICOMweb content-type for HTTP
        if ctx.protocol == crate::models::protocol::Protocol::Http {
            envelope
                .response_details
                .headers
                .entry("content-type".to_string())
                .or_insert_with(|| "application/dicom+json".to_string());
        }
        Ok(())
    }

    async fn endpoint_outgoing_response(
        &self,
        envelope: ResponseEnvelope<Vec<u8>>,
        _options: &HashMap<String, Value>,
    ) -> Result<Response, Error> {
        // Always check normalized_data first for DICOMweb-specific response types from middleware
        let nd = envelope
            .normalized_data
            .clone()
            .unwrap_or(serde_json::Value::Null);

        tracing::debug!(
            "DICOMweb endpoint_outgoing_response - normalized_data keys: {:?}",
            nd.as_object().map(|o| o.keys().collect::<Vec<_>>())
        );

        if let Some(response_type) = nd.get("dicomweb_response_type").and_then(|v| v.as_str()) {
            tracing::debug!("Found dicomweb_response_type: {}", response_type);
            return self.handle_dicomweb_response(response_type, &nd).await;
        }

        tracing::debug!("No dicomweb_response_type found, using standard handling");

        // Standard ResponseEnvelope handling
        let status = http::StatusCode::from_u16(envelope.response_details.status)
            .unwrap_or(http::StatusCode::OK);

        let mut builder = Response::builder().status(status);

        // Add headers from response_details
        for (k, v) in &envelope.response_details.headers {
            builder = builder.header(k.as_str(), v.as_str());
        }

        // Use original_data if available, otherwise serialize normalized_data
        let body = if !envelope.original_data.is_empty() {
            Body::from(envelope.original_data)
        } else if let Some(normalized) = envelope.normalized_data {
            let body_bytes = serde_json::to_vec(&normalized)
                .map_err(|_| Error::from("Failed to serialize DICOMweb response JSON"))?;
            Body::from(body_bytes)
        } else {
            Body::empty()
        };

        builder
            .body(body)
            .map_err(|_| Error::from("Failed to construct DICOMweb HTTP response"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::envelope::envelope::{RequestDetails, ResponseDetails, ResponseEnvelope};
    use axum::body::to_bytes;
    use std::collections::HashMap;

    #[tokio::test]
    async fn test_qido_response_with_results() {
        let endpoint = DicomwebEndpoint {};

        // Create mock normalized data for QIDO response with results
        let qido_data = serde_json::json!([
            {
                "00100020": {"vr": "LO", "Value": ["12345"]},
                "00100010": {"vr": "PN", "Value": ["Doe^John"]}
            }
        ]);

        let mut metadata = serde_json::Map::new();
        metadata.insert("has_results".to_string(), Value::Bool(true));

        let normalized_data = serde_json::json!({
            "dicomweb_response_type": "qido_json",
            "dicomweb_data": qido_data,
            "dicomweb_metadata": metadata
        });
        let request_details = RequestDetails {
            method: "GET".to_string(),
            uri: "/dicomweb/studies".to_string(),
            headers: HashMap::new(),
            cookies: HashMap::new(),
            query_params: HashMap::new(),
            cache_status: None,
            metadata: HashMap::new(),
            content_metadata: None,
        };

        let envelope = ResponseEnvelope {
            request_details,
            response_details: ResponseDetails {
                status: 200,
                headers: HashMap::new(),
                metadata: HashMap::new(),
            },
            command: None,
            original_data: vec![],
            normalized_data: Some(normalized_data),
            normalized_snapshot: None,
            in_process: Default::default(),
        };

        let response = endpoint
            .endpoint_outgoing_response(envelope, &HashMap::new())
            .await;
        assert!(response.is_ok());

        let resp = response.unwrap();

        // Verify status code is 200 OK
        assert_eq!(resp.status(), http::StatusCode::OK);

        // Verify content-type header
        let content_type = resp.headers().get("content-type");
        assert!(content_type.is_some());
        assert_eq!(content_type.unwrap(), "application/dicom+json");
    }

    #[tokio::test]
    async fn test_qido_response_empty_results() {
        let endpoint = DicomwebEndpoint {};

        let mut metadata = serde_json::Map::new();
        metadata.insert("has_results".to_string(), Value::Bool(false));

        let normalized_data = serde_json::json!({
            "dicomweb_response_type": "qido_json",
            "dicomweb_data": [],
            "dicomweb_metadata": metadata
        });
        let request_details = RequestDetails {
            method: "GET".to_string(),
            uri: "/dicomweb/studies".to_string(),
            headers: HashMap::new(),
            cookies: HashMap::new(),
            query_params: HashMap::new(),
            cache_status: None,
            metadata: HashMap::new(),
            content_metadata: None,
        };

        let envelope = ResponseEnvelope {
            request_details,
            response_details: ResponseDetails {
                status: 200,
                headers: HashMap::new(),
                metadata: HashMap::new(),
            },
            command: None,
            original_data: vec![],
            normalized_data: Some(normalized_data),
            normalized_snapshot: None,
            in_process: Default::default(),
        };

        let response = endpoint
            .endpoint_outgoing_response(envelope, &HashMap::new())
            .await;
        assert!(response.is_ok());

        let resp = response.unwrap();

        // Verify status code is 204 No Content
        assert_eq!(resp.status(), http::StatusCode::NO_CONTENT);

        // Verify content-type header
        let content_type = resp.headers().get("content-type");
        assert!(content_type.is_some());
        assert_eq!(content_type.unwrap(), "application/dicom+json");
    }

    #[tokio::test]
    async fn test_wado_frames_single_image() {
        let endpoint = DicomwebEndpoint {};

        let mut metadata = serde_json::Map::new();
        metadata.insert(
            "content_type".to_string(),
            Value::String("image/jpeg".to_string()),
        );
        metadata.insert(
            "body_b64".to_string(),
            Value::String("SGVsbG8gV29ybGQ=".to_string()),
        ); // "Hello World" in base64
        metadata.insert("is_single_frame".to_string(), Value::Bool(true));

        let normalized_data = serde_json::json!({
            "dicomweb_response_type": "wado_frames",
            "dicomweb_data": serde_json::Value::Null,
            "dicomweb_metadata": metadata
        });

        let request_details = RequestDetails {
            method: "GET".to_string(),
            uri: "/dicomweb/studies/1.2.3/series/4.5.6/instances/7.8.9/frames/1".to_string(),
            headers: HashMap::new(),
            cookies: HashMap::new(),
            query_params: HashMap::new(),
            cache_status: None,
            metadata: HashMap::new(),
            content_metadata: None,
        };

        let envelope = ResponseEnvelope {
            request_details,
            response_details: ResponseDetails {
                status: 200,
                headers: HashMap::new(),
                metadata: HashMap::new(),
            },
            command: None,
            original_data: vec![],
            normalized_data: Some(normalized_data),
            normalized_snapshot: None,
            in_process: Default::default(),
        };

        let response = endpoint
            .endpoint_outgoing_response(envelope, &HashMap::new())
            .await;
        assert!(response.is_ok());

        let resp = response.unwrap();

        // Verify status code is 200 OK
        assert_eq!(resp.status(), http::StatusCode::OK);

        // Verify content-type header is image/jpeg
        let content_type = resp.headers().get("content-type");
        assert!(content_type.is_some());
        assert_eq!(content_type.unwrap(), "image/jpeg");

        // Verify body contains decoded base64 data
        let body_bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert_eq!(body_bytes.as_ref(), b"Hello World");
    }

    #[tokio::test]
    async fn test_wado_frames_error() {
        let endpoint = DicomwebEndpoint {};

        let mut metadata = serde_json::Map::new();
        metadata.insert(
            "error".to_string(),
            Value::String("UnsupportedTransferSyntax".to_string()),
        );
        metadata.insert(
            "message".to_string(),
            Value::String("Unable to decode frames for requested instance".to_string()),
        );

        let normalized_data = serde_json::json!({
            "dicomweb_response_type": "wado_frames_error",
            "dicomweb_data": serde_json::Value::Null,
            "dicomweb_metadata": metadata
        });

        let request_details = RequestDetails {
            method: "GET".to_string(),
            uri: "/dicomweb/studies/1.2.3/series/4.5.6/instances/7.8.9/frames/1".to_string(),
            headers: HashMap::new(),
            cookies: HashMap::new(),
            query_params: HashMap::new(),
            cache_status: None,
            metadata: HashMap::new(),
            content_metadata: None,
        };

        let envelope = ResponseEnvelope {
            request_details,
            response_details: ResponseDetails {
                status: 200,
                headers: HashMap::new(),
                metadata: HashMap::new(),
            },
            command: None,
            original_data: vec![],
            normalized_data: Some(normalized_data),
            normalized_snapshot: None,
            in_process: Default::default(),
        };

        let response = endpoint
            .endpoint_outgoing_response(envelope, &HashMap::new())
            .await;
        assert!(response.is_ok());

        let resp = response.unwrap();

        // Verify status code is 406 Not Acceptable
        assert_eq!(resp.status(), http::StatusCode::NOT_ACCEPTABLE);

        // Verify content-type header is application/json
        let content_type = resp.headers().get("content-type");
        assert!(content_type.is_some());
        assert_eq!(content_type.unwrap(), "application/json");

        // Verify error response body
        let body_bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let body_str = String::from_utf8(body_bytes.to_vec()).unwrap();
        let json: serde_json::Value = serde_json::from_str(&body_str).unwrap();
        assert_eq!(json["error"], "UnsupportedTransferSyntax");
        assert_eq!(
            json["message"],
            "Unable to decode frames for requested instance"
        );
    }

    #[tokio::test]
    async fn test_wado_rendered_image_response() {
        let endpoint = DicomwebEndpoint {};

        let mut metadata = serde_json::Map::new();
        metadata.insert(
            "content_type".to_string(),
            Value::String("image/jpeg".to_string()),
        );
        // "FAKE_JPEG_DATA" base64-encoded
        metadata.insert(
            "body_b64".to_string(),
            Value::String("RkFLRV9KUEVHX0RBVEE=".to_string()),
        );

        let normalized_data = serde_json::json!({
            "dicomweb_response_type": "wado_rendered",
            "dicomweb_data": serde_json::Value::Null,
            "dicomweb_metadata": metadata
        });

        let request_details = RequestDetails {
            method: "GET".to_string(),
            uri: "/dicomweb/studies/1.2.3/rendered".to_string(),
            headers: HashMap::new(),
            cookies: HashMap::new(),
            query_params: HashMap::new(),
            cache_status: None,
            metadata: HashMap::new(),
            content_metadata: None,
        };

        let envelope = ResponseEnvelope {
            request_details,
            response_details: ResponseDetails {
                status: 200,
                headers: HashMap::new(),
                metadata: HashMap::new(),
            },
            command: None,
            original_data: vec![],
            normalized_data: Some(normalized_data),
            normalized_snapshot: None,
            in_process: Default::default(),
        };

        let response = endpoint
            .endpoint_outgoing_response(envelope, &HashMap::new())
            .await;
        assert!(response.is_ok());

        let resp = response.unwrap();

        // Verify status code is 200 OK
        assert_eq!(resp.status(), http::StatusCode::OK);

        // Verify content-type is image/jpeg
        let content_type = resp.headers().get("content-type");
        assert!(content_type.is_some());
        assert_eq!(content_type.unwrap(), "image/jpeg");

        // Verify body contains the decoded image data
        let body_bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert_eq!(body_bytes.as_ref(), b"FAKE_JPEG_DATA");
    }

    #[tokio::test]
    async fn test_wado_thumbnail_png_response() {
        let endpoint = DicomwebEndpoint {};

        let mut metadata = serde_json::Map::new();
        metadata.insert(
            "content_type".to_string(),
            Value::String("image/png".to_string()),
        );
        metadata.insert(
            "body_b64".to_string(),
            Value::String("UE5HX0RBVEE=".to_string()), // "PNG_DATA" base64
        );

        let normalized_data = serde_json::json!({
            "dicomweb_response_type": "wado_thumbnail",
            "dicomweb_data": serde_json::Value::Null,
            "dicomweb_metadata": metadata
        });

        let request_details = RequestDetails {
            method: "GET".to_string(),
            uri: "/dicomweb/studies/1.2.3/thumbnail".to_string(),
            headers: HashMap::new(),
            cookies: HashMap::new(),
            query_params: HashMap::new(),
            cache_status: None,
            metadata: HashMap::new(),
            content_metadata: None,
        };

        let envelope = ResponseEnvelope {
            request_details,
            response_details: ResponseDetails {
                status: 200,
                headers: HashMap::new(),
                metadata: HashMap::new(),
            },
            command: None,
            original_data: vec![],
            normalized_data: Some(normalized_data),
            normalized_snapshot: None,
            in_process: Default::default(),
        };

        let response = endpoint
            .endpoint_outgoing_response(envelope, &HashMap::new())
            .await;
        assert!(response.is_ok());

        let resp = response.unwrap();
        assert_eq!(resp.status(), http::StatusCode::OK);

        let content_type = resp.headers().get("content-type");
        assert!(content_type.is_some());
        assert_eq!(content_type.unwrap(), "image/png");

        let body_bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert_eq!(body_bytes.as_ref(), b"PNG_DATA");
    }

    #[test]
    fn test_validate_with_path_prefix() {
        let endpoint = DicomwebEndpoint {};
        let mut options = HashMap::new();
        options.insert("path_prefix".to_string(), serde_json::json!("/dicomweb"));
        assert!(endpoint.validate(&options).is_ok());
    }

    #[test]
    fn test_validate_with_connection_base_path() {
        let endpoint = DicomwebEndpoint {};
        let mut options = HashMap::new();
        let connection = ConnectionConfig {
            base_path: Some("/dicomweb".to_string()),
            ..Default::default()
        };
        options.insert(
            "connection".to_string(),
            serde_json::to_value(connection).unwrap(),
        );
        assert!(endpoint.validate(&options).is_ok());
    }

    #[test]
    fn test_validate_missing_both() {
        // path_prefix and connection.base_path are OPTIONAL per DSL schema
        // Services should default to a reasonable path if not provided
        let endpoint = DicomwebEndpoint {};
        let options = HashMap::new();
        assert!(endpoint.validate(&options).is_ok());
    }

    #[test]
    fn test_build_router_priority() {
        let endpoint = DicomwebEndpoint {};
        let mut options = HashMap::new();
        options.insert("path_prefix".to_string(), serde_json::json!("/primary"));
        let connection = ConnectionConfig {
            base_path: Some("/secondary".to_string()),
            ..Default::default()
        };
        options.insert(
            "connection".to_string(),
            serde_json::to_value(connection).unwrap(),
        );

        let routes = endpoint.build_router(&options);
        // Should be non-empty as it registers many routes
        assert!(!routes.is_empty());
        // Check first route path
        assert!(routes[0].path.starts_with("/primary"));
    }

    #[test]
    fn test_build_router_fallback() {
        let endpoint = DicomwebEndpoint {};
        let mut options = HashMap::new();
        let connection = ConnectionConfig {
            base_path: Some("/fallback".to_string()),
            ..Default::default()
        };
        options.insert(
            "connection".to_string(),
            serde_json::to_value(connection).unwrap(),
        );

        let routes = endpoint.build_router(&options);
        assert!(!routes.is_empty());
        assert!(routes[0].path.starts_with("/fallback"));
    }

    fn stow_envelope(normalized_data: Value) -> ResponseEnvelope<Vec<u8>> {
        ResponseEnvelope {
            request_details: RequestDetails {
                method: "POST".to_string(),
                uri: "/dicomweb/studies".to_string(),
                headers: HashMap::new(),
                cookies: HashMap::new(),
                query_params: HashMap::new(),
                cache_status: None,
                metadata: HashMap::new(),
                content_metadata: None,
            },
            response_details: ResponseDetails {
                status: 200,
                headers: HashMap::new(),
                metadata: HashMap::new(),
            },
            command: None,
            original_data: vec![],
            normalized_data: Some(normalized_data),
            normalized_snapshot: None,
            in_process: Default::default(),
        }
    }

    #[tokio::test]
    async fn test_stow_response_uses_status_and_dicom_json() {
        let endpoint = DicomwebEndpoint {};
        let dataset = serde_json::json!({
            "00081190": {"vr": "UR"},
            "00081198": {"vr": "SQ", "Value": [{
                "00081150": {"vr": "UI", "Value": ["1.2.840.10008.5.1.4.1.1.2"]},
                "00081155": {"vr": "UI", "Value": ["1.2.3.4"]},
                "00081197": {"vr": "US", "Value": [272]}
            }]}
        });
        let envelope = stow_envelope(serde_json::json!({
            "dicomweb_response_type": "stow_json",
            "dicomweb_data": dataset,
            "dicomweb_metadata": {"status": 409}
        }));

        let resp = endpoint
            .endpoint_outgoing_response(envelope, &HashMap::new())
            .await
            .expect("STOW-RS response");

        assert_eq!(resp.status(), http::StatusCode::CONFLICT);
        assert_eq!(
            resp.headers().get("content-type").unwrap(),
            "application/dicom+json"
        );
        let body_bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&body_bytes).unwrap();
        assert_eq!(body, dataset);
    }

    #[tokio::test]
    async fn test_stow_response_without_an_allowed_status_is_an_error() {
        let endpoint = DicomwebEndpoint {};
        for metadata in [
            serde_json::json!({}),
            serde_json::json!({"status": "200"}),
            serde_json::json!({"status": 70000}),
            // Valid HTTP codes that PS3.18 does not allow for STOW-RS.
            serde_json::json!({"status": 500}),
            serde_json::json!({"status": 204}),
            serde_json::json!({"status": 302}),
        ] {
            let envelope = stow_envelope(serde_json::json!({
                "dicomweb_response_type": "stow_json",
                "dicomweb_data": {"00081190": {"vr": "UR"}},
                "dicomweb_metadata": metadata
            }));

            let result = endpoint
                .endpoint_outgoing_response(envelope, &HashMap::new())
                .await;

            match result {
                Ok(resp) => panic!("expected an error for {}, got {}", metadata, resp.status()),
                Err(e) => assert!(e.to_string().contains("status"), "unexpected error: {}", e),
            }
        }
    }

    #[tokio::test]
    async fn test_stow_response_accepts_each_allowed_status() {
        let endpoint = DicomwebEndpoint {};
        for (status, expected) in [
            (200, http::StatusCode::OK),
            (202, http::StatusCode::ACCEPTED),
            (409, http::StatusCode::CONFLICT),
        ] {
            let envelope = stow_envelope(serde_json::json!({
                "dicomweb_response_type": "stow_json",
                "dicomweb_data": {"00081190": {"vr": "UR"}},
                "dicomweb_metadata": {"status": status}
            }));

            let resp = endpoint
                .endpoint_outgoing_response(envelope, &HashMap::new())
                .await
                .expect("STOW-RS response");

            assert_eq!(resp.status(), expected);
        }
    }
}
