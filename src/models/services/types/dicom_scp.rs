use crate::config::config::ConfigError;
use crate::models::connection::ConnectionConfig;
use crate::models::envelope::envelope::{RequestEnvelope, ResponseEnvelope};
use crate::models::services::services::{ServiceHandler, ServiceType};
use async_trait::async_trait;
use axum::{body::Body, response::Response};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;

use crate::router::route_config::RouteConfig;
use crate::utils::Error;

/// DICOM SCP (Service Class Provider) endpoint configuration
///
/// This service handles incoming DICOM DIMSE requests (C-FIND, C-MOVE, C-GET, C-STORE)
/// and routes them through the pipeline system.
#[derive(Debug, Deserialize)]
pub struct DicomScpEndpoint {
    /// Local Application Entity Title for the SCP listener
    pub local_aet: Option<String>,
    /// Bind address for the SCP listener (default: 0.0.0.0)
    pub bind_addr: Option<String>,
    /// Port for the SCP listener (default: 11112)
    pub port: Option<u16>,
    /// Enable C-ECHO operations
    pub enable_echo: Option<bool>,
    /// Enable C-FIND operations
    pub enable_find: Option<bool>,
    /// Enable C-MOVE operations
    pub enable_move: Option<bool>,
    /// Enable C-GET operations
    pub enable_get: Option<bool>,
    /// Enable C-STORE operations
    pub enable_store: Option<bool>,
    /// Storage directory for received DICOM files
    pub storage_dir: Option<String>,
}

/// What one pipeline run of a `dicom_scp` endpoint covers for C-STORE.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreUnit {
    /// Each C-STORE instance runs the pipeline once. This is the default.
    Instance,
    /// The DIMSE adapter collects a study's instances on disk, answers each
    /// C-STORE once its instance is written, and runs the pipeline once per
    /// study.
    Study(StudyCollectionSettings),
}

/// Settings for `store_unit = "study"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StudyCollectionSettings {
    /// How long a study must receive no instance before its pipeline runs.
    pub idle: std::time::Duration,
    /// How many pipeline runs a study gets before it moves to `failed/`.
    pub max_attempts: u32,
    /// The wait after the first failed run. Each later failure doubles it.
    pub retry_base: std::time::Duration,
    /// The most instances one study may hold. A C-STORE past it is refused.
    pub max_instances: usize,
    /// How long after its first instance a study is claimed, even when
    /// instances still arrive.
    pub max_age: std::time::Duration,
}

impl Default for StudyCollectionSettings {
    fn default() -> Self {
        Self {
            idle: std::time::Duration::from_millis(DEFAULT_STUDY_IDLE_MS),
            max_attempts: DEFAULT_STUDY_MAX_ATTEMPTS,
            retry_base: std::time::Duration::from_millis(DEFAULT_STUDY_RETRY_BASE_MS),
            max_instances: DEFAULT_STUDY_MAX_INSTANCES,
            max_age: std::time::Duration::from_millis(DEFAULT_STUDY_MAX_AGE_MS),
        }
    }
}

const DEFAULT_STUDY_IDLE_MS: u64 = 3000;
const DEFAULT_STUDY_MAX_ATTEMPTS: u32 = 5;
const DEFAULT_STUDY_RETRY_BASE_MS: u64 = 1000;
const DEFAULT_STUDY_MAX_INSTANCES: usize = 10_000;
const DEFAULT_STUDY_MAX_AGE_MS: u64 = 3_600_000;

/// The options that only apply when `store_unit = "study"`.
const STUDY_OPTIONS: [&str; 5] = [
    "study_idle_ms",
    "study_max_attempts",
    "study_retry_base_ms",
    "study_max_instances",
    "study_max_age_ms",
];

/// Read `store_unit` and its study settings from `dicom_scp` options.
///
/// The adapter and config validation both use this, so they always agree on
/// the mode. A study setting without `store_unit = "study"` is rejected, so
/// it is never ignored unnoticed.
pub fn parse_store_unit(options: &HashMap<String, Value>) -> Result<StoreUnit, String> {
    let unit = match options.get("store_unit") {
        None => "instance",
        Some(Value::String(unit)) => unit.as_str(),
        Some(other) => {
            return Err(format!(
                "store_unit must be \"instance\" or \"study\", got {}",
                other
            ))
        }
    };
    match unit {
        "instance" => {
            if let Some(option) = STUDY_OPTIONS.iter().find(|o| options.contains_key(**o)) {
                return Err(format!(
                    "{} applies only with store_unit = \"study\"",
                    option
                ));
            }
            Ok(StoreUnit::Instance)
        }
        "study" => {
            let defaults = StudyCollectionSettings::default();
            let idle_ms = positive_option(options, "study_idle_ms")?;
            let max_attempts = positive_option(options, "study_max_attempts")?
                .map(|attempts| {
                    u32::try_from(attempts)
                        .map_err(|_| format!("study_max_attempts is too large, got {}", attempts))
                })
                .transpose()?;
            let retry_base_ms = positive_option(options, "study_retry_base_ms")?;
            let max_instances = positive_option(options, "study_max_instances")?
                .map(|n| {
                    usize::try_from(n)
                        .map_err(|_| format!("study_max_instances is too large, got {}", n))
                })
                .transpose()?;
            let max_age_ms = positive_option(options, "study_max_age_ms")?;
            Ok(StoreUnit::Study(StudyCollectionSettings {
                idle: idle_ms
                    .map(std::time::Duration::from_millis)
                    .unwrap_or(defaults.idle),
                max_attempts: max_attempts.unwrap_or(defaults.max_attempts),
                retry_base: retry_base_ms
                    .map(std::time::Duration::from_millis)
                    .unwrap_or(defaults.retry_base),
                max_instances: max_instances.unwrap_or(defaults.max_instances),
                max_age: max_age_ms
                    .map(std::time::Duration::from_millis)
                    .unwrap_or(defaults.max_age),
            }))
        }
        other => Err(format!(
            "store_unit must be \"instance\" or \"study\", got \"{}\"",
            other
        )),
    }
}

/// A whole number greater than 0 under `name`, if the option is set.
fn positive_option(options: &HashMap<String, Value>, name: &str) -> Result<Option<u64>, String> {
    match options.get(name) {
        None => Ok(None),
        Some(value) => match value.as_u64() {
            Some(n) if n > 0 => Ok(Some(n)),
            _ => Err(format!(
                "{} must be a whole number greater than 0, got {}",
                name, value
            )),
        },
    }
}

impl DicomScpEndpoint {
    /// Get the local AET from options or struct, with default fallback
    fn get_local_aet(&self, options: &HashMap<String, Value>) -> String {
        options
            .get("local_aet")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .or_else(|| self.local_aet.clone())
            .unwrap_or_else(|| "HARMONY_SCP".to_string())
    }

    /// Get the port from options or struct, with default fallback
    fn get_port(&self, options: &HashMap<String, Value>) -> u16 {
        // Check connection config first
        if let Some(conn_json) = options.get("connection") {
            if let Ok(conn) = serde_json::from_value::<ConnectionConfig>(conn_json.clone()) {
                if let Some(p) = conn.port {
                    return p;
                }
            }
        }

        options
            .get("port")
            .and_then(|v| v.as_u64())
            .map(|p| p as u16)
            .or(self.port)
            .unwrap_or(11112) // Standard DICOM port
    }

    /// Get the bind address from options or struct, with default fallback
    fn get_bind_addr(&self, options: &HashMap<String, Value>) -> String {
        // Check connection config first
        if let Some(conn_json) = options.get("connection") {
            if let Ok(conn) = serde_json::from_value::<ConnectionConfig>(conn_json.clone()) {
                if !conn.host.is_empty() {
                    return conn.host;
                }
            }
        }

        options
            .get("bind_addr")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .or_else(|| self.bind_addr.clone())
            .unwrap_or_else(|| "0.0.0.0".to_string())
    }
}

#[async_trait]
impl ServiceType for DicomScpEndpoint {
    fn required_protocol(&self) -> crate::models::protocol::Protocol {
        crate::models::protocol::Protocol::Dimse
    }

    fn validate(&self, options: &HashMap<String, Value>) -> Result<(), ConfigError> {
        // Validate local AET
        let local_aet = self.get_local_aet(options);
        if local_aet.trim().is_empty() || local_aet.len() > 16 {
            return Err(ConfigError::InvalidEndpoint {
                name: "dicom_scp".to_string(),
                reason: "Local AE title must be 1-16 characters".to_string(),
            });
        }

        // Validate port
        let port = self.get_port(options);
        if port == 0 {
            return Err(ConfigError::InvalidEndpoint {
                name: "dicom_scp".to_string(),
                reason: "Port must be non-zero".to_string(),
            });
        }

        // Validate bind address format (basic check)
        let bind_addr = self.get_bind_addr(options);
        if bind_addr.trim().is_empty() {
            return Err(ConfigError::InvalidEndpoint {
                name: "dicom_scp".to_string(),
                reason: "Bind address cannot be empty".to_string(),
            });
        }

        // Validate storage_dir if provided
        if let Some(dir) = options.get("storage_dir").and_then(|v| v.as_str()) {
            if dir.trim().is_empty() {
                return Err(ConfigError::InvalidEndpoint {
                    name: "dicom_scp".to_string(),
                    reason: "Storage directory cannot be empty".to_string(),
                });
            }
        }

        // A limit of zero would refuse every message, and a value of another
        // type would be ignored, which leaves the default in force unnoticed.
        if let Some(limit) = options.get("max_dataset_bytes") {
            if !limit.as_u64().is_some_and(|bytes| bytes > 0) {
                return Err(ConfigError::InvalidEndpoint {
                    name: "dicom_scp".to_string(),
                    reason: format!(
                        "max_dataset_bytes must be a whole number of bytes greater than 0, got {}",
                        limit
                    ),
                });
            }
        }

        // Ensure at least one operation is enabled
        let enable_echo = options
            .get("enable_echo")
            .and_then(|v| v.as_bool())
            .or(self.enable_echo)
            .unwrap_or(true);
        let enable_find = options
            .get("enable_find")
            .and_then(|v| v.as_bool())
            .or(self.enable_find)
            .unwrap_or(false);
        let enable_move = options
            .get("enable_move")
            .and_then(|v| v.as_bool())
            .or(self.enable_move)
            .unwrap_or(false);
        let enable_get = options
            .get("enable_get")
            .and_then(|v| v.as_bool())
            .or(self.enable_get)
            .unwrap_or(false);
        let enable_store = options
            .get("enable_store")
            .and_then(|v| v.as_bool())
            .or(self.enable_store)
            .unwrap_or(false);

        if !enable_echo && !enable_find && !enable_move && !enable_get && !enable_store {
            return Err(ConfigError::InvalidEndpoint {
                name: "dicom_scp".to_string(),
                reason:
                    "At least one DIMSE operation must be enabled (echo, find, move, get, or store)"
                        .to_string(),
            });
        }

        let store_unit =
            parse_store_unit(options).map_err(|reason| ConfigError::InvalidEndpoint {
                name: "dicom_scp".to_string(),
                reason,
            })?;
        // Study collection only ever sees C-STORE instances. Without
        // enable_store the setting would do nothing, so it is a mistake.
        if matches!(store_unit, StoreUnit::Study(_)) && !enable_store {
            return Err(ConfigError::InvalidEndpoint {
                name: "dicom_scp".to_string(),
                reason: "store_unit = \"study\" requires enable_store = true".to_string(),
            });
        }

        Ok(())
    }

    fn build_router(&self, _options: &HashMap<String, Value>) -> Vec<RouteConfig> {
        // DICOM SCP does not register HTTP routes - it uses the DimseAdapter for protocol handling
        vec![]
    }

    async fn build_protocol_envelope(
        &self,
        ctx: crate::models::protocol::ProtocolCtx,
        _options: &HashMap<String, Value>,
    ) -> Result<RequestEnvelope<Vec<u8>>, Error> {
        use crate::models::protocol::Protocol;
        use std::collections::HashMap as Map;

        if ctx.protocol != Protocol::Dimse {
            return Err(Error::from(
                "DicomScpEndpoint only supports Protocol::Dimse",
            ));
        }

        // Derive the DIMSE operation name and URI from the typed Command.
        let command = ctx.command;
        let op = command
            .as_ref()
            .and_then(|c| c.operation.dimse_op())
            .unwrap_or("dimse");
        let uri = format!("dimse://scp/{}", op);
        let metadata: Map<String, String> = ctx.meta.clone();

        // Parse normalized_data from payload if it's JSON
        let normalized: Option<serde_json::Value> = serde_json::from_slice(&ctx.payload).ok();

        RequestEnvelope::builder()
            .method(op)
            .uri(uri)
            .headers(Map::new())
            .cookies(Map::new())
            .query_params(Map::new())
            .cache_status(None)
            .metadata(metadata)
            .command(command)
            .target_details(None)
            .original_data(ctx.payload)
            .normalized_data(normalized)
            .normalized_snapshot(None)
            .build()
    }
}

#[async_trait]
impl ServiceHandler<Value> for DicomScpEndpoint {
    type ReqBody = Value;

    async fn endpoint_incoming_request(
        &self,
        envelope: RequestEnvelope<Vec<u8>>,
        _options: &HashMap<String, Value>,
    ) -> Result<RequestEnvelope<Vec<u8>>, Error> {
        // SCP endpoint processes incoming DIMSE requests
        // The envelope has already been built by build_protocol_envelope
        // Here we can add additional validation or preprocessing if needed

        // Validate that a supported Command was set by build_protocol_envelope
        use crate::models::envelope::command::Operation;
        match envelope.resolve_operation() {
            Some(
                Operation::Query
                | Operation::Retrieve
                | Operation::Move
                | Operation::Store
                | Operation::Ping,
            ) => {}
            Some(op) => {
                return Err(Error::from(format!("Unsupported DICOM operation: {}", op)));
            }
            None => {
                return Err(Error::from("Missing Command on DIMSE request envelope"));
            }
        }

        Ok(envelope)
    }

    async fn backend_outgoing_request(
        &self,
        _envelope: RequestEnvelope<Vec<u8>>,
        _options: &HashMap<String, Value>,
    ) -> Result<ResponseEnvelope<Vec<u8>>, Error> {
        // DicomScpEndpoint is not a backend - this should never be called
        Err(Error::from(
            "DicomScpEndpoint cannot be used as a backend (use dicom_scu instead)",
        ))
    }

    async fn endpoint_outgoing_protocol(
        &self,
        envelope: &mut ResponseEnvelope<Vec<u8>>,
        ctx: &crate::models::protocol::ProtocolCtx,
        _options: &HashMap<String, Value>,
    ) -> Result<(), Error> {
        // Add protocol metadata to the response
        envelope
            .response_details
            .metadata
            .insert("protocol".to_string(), format!("{:?}", ctx.protocol));
        envelope
            .response_details
            .metadata
            .insert("service".to_string(), "dicom_scp".to_string());
        Ok(())
    }

    async fn endpoint_outgoing_response(
        &self,
        envelope: ResponseEnvelope<Vec<u8>>,
        _options: &HashMap<String, Value>,
    ) -> Result<Response, Error> {
        // Build HTTP response from ResponseEnvelope
        // This is primarily for debugging/monitoring, as DIMSE responses go through the protocol adapter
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
                .map_err(|_| Error::from("Failed to serialize DICOM SCP response JSON"))?;
            Body::from(body_bytes)
        } else {
            Body::empty()
        };

        builder
            .body(body)
            .map_err(|_| Error::from("Failed to construct DICOM SCP HTTP response"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_scp_validation_success() {
        let scp = DicomScpEndpoint {
            local_aet: Some("TEST_SCP".to_string()),
            bind_addr: Some("127.0.0.1".to_string()),
            port: Some(11112),
            enable_echo: Some(true),
            enable_find: None,
            enable_move: None,
            enable_get: None,
            enable_store: None,
            storage_dir: None,
        };

        let options = HashMap::new();
        assert!(scp.validate(&options).is_ok());
    }

    #[test]
    fn test_scp_validation_max_dataset_bytes() {
        let scp = DicomScpEndpoint {
            local_aet: Some("TEST_SCP".to_string()),
            bind_addr: Some("127.0.0.1".to_string()),
            port: Some(11112),
            enable_echo: Some(true),
            enable_find: None,
            enable_move: None,
            enable_get: None,
            enable_store: None,
            storage_dir: None,
        };

        let with_limit = |limit: Value| {
            let mut options = HashMap::new();
            options.insert("max_dataset_bytes".to_string(), limit);
            scp.validate(&options)
        };

        assert!(with_limit(serde_json::json!(1)).is_ok());
        assert!(with_limit(serde_json::json!(8_589_934_592u64)).is_ok());
        for invalid in [
            serde_json::json!(0),
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!("4GB"),
        ] {
            let error = with_limit(invalid.clone()).expect_err("an invalid limit must be rejected");
            assert!(
                format!("{:?}", error).contains("max_dataset_bytes"),
                "the error for {} should name the option: {:?}",
                invalid,
                error
            );
        }
    }

    #[test]
    fn test_scp_validation_invalid_aet() {
        let scp = DicomScpEndpoint {
            local_aet: Some("".to_string()),
            bind_addr: Some("127.0.0.1".to_string()),
            port: Some(11112),
            enable_echo: Some(true),
            enable_find: None,
            enable_move: None,
            enable_get: None,
            enable_store: None,
            storage_dir: None,
        };

        let options = HashMap::new();
        assert!(scp.validate(&options).is_err());
    }

    #[test]
    fn test_scp_validation_no_operations_enabled() {
        let scp = DicomScpEndpoint {
            local_aet: Some("TEST_SCP".to_string()),
            bind_addr: Some("127.0.0.1".to_string()),
            port: Some(11112),
            enable_echo: Some(false),
            enable_find: Some(false),
            enable_move: Some(false),
            enable_get: Some(false),
            enable_store: Some(false),
            storage_dir: None,
        };

        let options = HashMap::new();
        assert!(scp.validate(&options).is_err());
    }

    #[test]
    fn test_scp_validation_store_only() {
        let scp = DicomScpEndpoint {
            local_aet: Some("TEST_SCP".to_string()),
            bind_addr: Some("127.0.0.1".to_string()),
            port: Some(11112),
            enable_echo: Some(false),
            enable_find: Some(false),
            enable_move: Some(false),
            enable_get: Some(false),
            enable_store: Some(true),
            storage_dir: None,
        };

        let options = HashMap::new();
        assert!(scp.validate(&options).is_ok());
    }

    #[test]
    fn test_get_local_aet_defaults() {
        let scp = DicomScpEndpoint {
            local_aet: None,
            bind_addr: None,
            port: None,
            enable_echo: None,
            enable_find: None,
            enable_move: None,
            enable_get: None,
            enable_store: None,
            storage_dir: None,
        };

        let options = HashMap::new();
        assert_eq!(scp.get_local_aet(&options), "HARMONY_SCP");
    }

    #[test]
    fn test_get_port_defaults() {
        let scp = DicomScpEndpoint {
            local_aet: None,
            bind_addr: None,
            port: None,
            enable_echo: None,
            enable_find: None,
            enable_move: None,
            enable_get: None,
            enable_store: None,
            storage_dir: None,
        };

        let options = HashMap::new();
        assert_eq!(scp.get_port(&options), 11112);
    }

    fn store_scp() -> DicomScpEndpoint {
        DicomScpEndpoint {
            local_aet: Some("TEST_SCP".to_string()),
            bind_addr: Some("127.0.0.1".to_string()),
            port: Some(11112),
            enable_echo: None,
            enable_find: None,
            enable_move: None,
            enable_get: None,
            enable_store: None,
            storage_dir: None,
        }
    }

    fn options(value: Value) -> HashMap<String, Value> {
        serde_json::from_value(value).expect("options map")
    }

    #[test]
    fn store_unit_defaults_to_instance() {
        assert_eq!(parse_store_unit(&HashMap::new()), Ok(StoreUnit::Instance));
        assert_eq!(
            parse_store_unit(&options(serde_json::json!({"store_unit": "instance"}))),
            Ok(StoreUnit::Instance)
        );
    }

    #[test]
    fn store_unit_study_reads_its_settings_and_defaults() {
        assert_eq!(
            parse_store_unit(&options(serde_json::json!({"store_unit": "study"}))),
            Ok(StoreUnit::Study(StudyCollectionSettings::default()))
        );
        assert_eq!(
            parse_store_unit(&options(serde_json::json!({
                "store_unit": "study",
                "study_idle_ms": 500,
                "study_max_attempts": 2,
                "study_retry_base_ms": 10,
                "study_max_instances": 7,
                "study_max_age_ms": 60000,
            }))),
            Ok(StoreUnit::Study(StudyCollectionSettings {
                idle: std::time::Duration::from_millis(500),
                max_attempts: 2,
                retry_base: std::time::Duration::from_millis(10),
                max_instances: 7,
                max_age: std::time::Duration::from_millis(60000),
            }))
        );
    }

    #[test]
    fn store_unit_rejects_bad_values() {
        for (bad, named) in [
            (serde_json::json!({"store_unit": "series"}), "store_unit"),
            (serde_json::json!({"store_unit": true}), "store_unit"),
            (
                serde_json::json!({"store_unit": "study", "study_idle_ms": 0}),
                "study_idle_ms",
            ),
            (
                serde_json::json!({"store_unit": "study", "study_max_attempts": -1}),
                "study_max_attempts",
            ),
            (
                serde_json::json!({"store_unit": "study", "study_retry_base_ms": "1s"}),
                "study_retry_base_ms",
            ),
            (
                serde_json::json!({"store_unit": "study", "study_max_instances": 0}),
                "study_max_instances",
            ),
            (
                serde_json::json!({"store_unit": "study", "study_max_age_ms": 1.5}),
                "study_max_age_ms",
            ),
            (serde_json::json!({"study_idle_ms": 500}), "study_idle_ms"),
            (
                serde_json::json!({"study_max_age_ms": 500}),
                "study_max_age_ms",
            ),
        ] {
            let error = parse_store_unit(&options(bad.clone())).expect_err("rejected");
            assert!(error.contains(named), "{}: {}", bad, error);
        }
    }

    #[test]
    fn study_mode_requires_enable_store() {
        let scp = store_scp();
        let error = scp
            .validate(&options(serde_json::json!({"store_unit": "study"})))
            .expect_err("study mode without enable_store");
        assert!(
            format!("{:?}", error).contains("enable_store"),
            "{:?}",
            error
        );

        assert!(scp
            .validate(&options(serde_json::json!({
                "store_unit": "study",
                "enable_store": true,
            })))
            .is_ok());
    }
}
