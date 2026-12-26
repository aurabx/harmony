pub(crate) use self::config::ManagementConfig;
use self::info::handle_info;
use crate::config::config::ConfigError;
use crate::models::envelope::envelope::{RequestEnvelope, ResponseEnvelope};
use crate::models::services::services::{ServiceHandler, ServiceType};
use crate::router::route_config::RouteConfig;
use crate::utils::Error;
use async_trait::async_trait;
use axum::{body::Body, response::Response};
use http::Method;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;

pub mod authorize;
pub mod cloud_poller;
pub mod config;
pub mod config_status;
pub mod info;
pub mod pipelines;
pub mod routes;
pub mod token;
pub mod update;

#[derive(Debug, Deserialize)]
pub struct ManagementEndpoint {}

/// Returns the 403 response for the cloud-only management endpoints
/// (`/authorize` and `/update`) when Runbeam Cloud integration is off.
///
/// Uses `Config::is_cloud_enabled`, the same check startup uses to decide
/// whether to load a machine token and poll. That accepts both the current
/// `[provider.<primary_provider>]` form and the deprecated `[runbeam] enabled`
/// flag, so the endpoints and the poller always agree.
///
/// Returns `None` when the endpoint may proceed. A missing global config is
/// treated as disabled.
fn cloud_integration_disabled_response(
    config: Option<&crate::config::config::Config>,
) -> Option<(Value, u16)> {
    if config.is_some_and(|cfg| cfg.is_cloud_enabled()) {
        return None;
    }

    let primary_provider = config
        .map(|cfg| cfg.proxy.primary_provider.as_str())
        .unwrap_or("runbeam");
    let message = format!(
        "Runbeam Cloud integration is disabled. Configure [provider.{}] with an api URL and a non-zero poll_interval_secs to use this endpoint.",
        primary_provider
    );
    Some((
        serde_json::json!({ "error": "Forbidden", "message": message }),
        403,
    ))
}

#[async_trait]
impl ServiceType for ManagementEndpoint {
    fn validate(&self, options: &HashMap<String, Value>) -> Result<(), ConfigError> {
        // Validate the management configuration if present
        if let Some(config) = options.get("config").and_then(|v| v.as_object()) {
            let config: ManagementConfig = serde_json::from_value(Value::Object(config.clone()))
                .map_err(|_| ConfigError::InvalidEndpoint {
                    name: "management".to_string(),
                    reason: "Invalid management configuration".to_string(),
                })?;
            config
                .validate()
                .map_err(|e| ConfigError::InvalidEndpoint {
                    name: "management".to_string(),
                    reason: e,
                })?;
        }
        Ok(())
    }

    fn build_router(&self, options: &HashMap<String, Value>) -> Vec<RouteConfig> {
        // Get base_path from config or use default
        let base_path = options
            .get("config")
            .and_then(|v| v.as_object())
            .and_then(|c| c.get("base_path"))
            .and_then(|v| v.as_str())
            .unwrap_or("admin");

        vec![
            RouteConfig {
                path: format!("/{}/info", base_path),
                methods: vec![Method::GET],
                description: Some("Get system information".to_string()),
            },
            RouteConfig {
                path: format!("/{}/pipelines", base_path),
                methods: vec![Method::GET],
                description: Some("List all configured pipelines".to_string()),
            },
            RouteConfig {
                path: format!("/{}/routes", base_path),
                methods: vec![Method::GET],
                description: Some("List all configured routes".to_string()),
            },
            RouteConfig {
                path: format!("/{}/authorize", base_path),
                methods: vec![Method::POST],
                description: Some("Authorize gateway with Runbeam Cloud".to_string()),
            },
            RouteConfig {
                path: format!("/{}/config/status", base_path),
                methods: vec![Method::GET],
                description: Some("Get configuration status".to_string()),
            },
            RouteConfig {
                path: format!("/{}/token", base_path),
                methods: vec![Method::POST],
                description: Some("Save machine token from CLI".to_string()),
            },
            RouteConfig {
                path: format!("/{}/update", base_path),
                methods: vec![Method::POST],
                description: Some("Upload current configuration to Runbeam Cloud".to_string()),
            },
        ]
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
            "JmixEndpoint only supports Protocol::Http envelope building",
        ))
    }
}

#[async_trait]
impl ServiceHandler<Value> for ManagementEndpoint {
    type ReqBody = Value;

    async fn endpoint_incoming_request(
        &self,
        envelope: RequestEnvelope<Vec<u8>>,
        _options: &HashMap<String, Value>,
    ) -> Result<RequestEnvelope<Vec<u8>>, Error> {
        // No transformation needed for management endpoints
        Ok(envelope)
    }

    async fn backend_outgoing_request(
        &self,
        envelope: RequestEnvelope<Vec<u8>>,
        options: &HashMap<String, Value>,
    ) -> Result<ResponseEnvelope<Vec<u8>>, Error> {
        // Management endpoints generate responses directly (no backend call)
        // Extract the path from metadata to determine the handler
        let path = envelope
            .request_details
            .metadata
            .get("path")
            .map(|s| s.as_str())
            .unwrap_or("");

        // Get base_path from config to match against
        let base_path = options
            .get("config")
            .and_then(|v| v.as_object())
            .and_then(|c| c.get("base_path"))
            .and_then(|v| v.as_str())
            .unwrap_or("admin");

        // Remove leading slash and match the specific endpoint
        let clean_path = path.trim_start_matches('/');

        let (response_value, status_code) = match clean_path {
            p if p == "info" || p == format!("{}/info", base_path) => {
                let info = handle_info().await;
                let value = serde_json::to_value(info.0)
                    .map_err(|_| Error::from("Failed to serialize info response"))?;
                (value, 200)
            }
            p if p == "pipelines" || p == format!("{}/pipelines", base_path) => {
                // Use global config access to get pipelines
                let config = crate::globals::get_config();
                let pipelines_response = if let Some(config_arc) = config {
                    self::pipelines::get_pipelines_info(&config_arc.pipelines)
                } else {
                    self::pipelines::PipelinesResponse { pipelines: vec![] }
                };
                let value = serde_json::to_value(pipelines_response)
                    .map_err(|_| Error::from("Failed to serialize pipelines response"))?;
                (value, 200)
            }
            p if p == "routes" || p == format!("{}/routes", base_path) => {
                // Use global config access since we need full config for routes analysis
                let config = crate::globals::get_config();
                let routes_response = if let Some(config_arc) = config {
                    self::routes::get_routes_info(&config_arc)
                } else {
                    self::routes::RoutesResponse { routes: vec![] }
                };
                let value = serde_json::to_value(routes_response)
                    .map_err(|_| Error::from("Failed to serialize routes response"))?;
                (value, 200)
            }
            p if p == "authorize" || p == format!("{}/authorize", base_path) => {
                // Handle gateway authorization
                let config = crate::globals::get_config();

                if let Some(forbidden) = cloud_integration_disabled_response(config.as_deref()) {
                    forbidden
                } else {
                    let auth_header = envelope
                        .request_details
                        .headers
                        .get("authorization")
                        .map(|s| s.as_str());

                    // Get configuration parameters from global config
                    let jwks_cache_duration = config
                        .as_ref()
                        .map(|cfg| cfg.proxy.jwks_cache_duration_hours)
                        .unwrap_or(24);
                    // Use primary provider settings for polling
                    let poll_interval = config
                        .as_ref()
                        .and_then(|cfg| cfg.primary_poll_interval())
                        .unwrap_or_else(|| std::time::Duration::from_secs(30));
                    let api_base_url = config
                        .as_ref()
                        .map(|cfg| cfg.primary_api_base_url())
                        .unwrap_or_else(|| "https://api.runbeam.cloud".to_string());

                    // Get adapter registry for cloud polling
                    let registry = crate::globals::get_adapter_registry()
                        .ok_or_else(|| Error::from("Adapter registry not available"))?;

                    match self::authorize::handle_authorize(
                        auth_header,
                        &envelope.original_data,
                        jwks_cache_duration,
                        registry,
                        poll_interval,
                        api_base_url,
                    )
                    .await
                    {
                        Ok(value) => (value, 201),
                        Err((status, message)) => {
                            let error_json = serde_json::json!({
                                "error": http::StatusCode::from_u16(status).unwrap_or(http::StatusCode::INTERNAL_SERVER_ERROR).canonical_reason().unwrap_or("Error"),
                                "message": message
                            });
                            (error_json, status)
                        }
                    }
                }
            }
            p if p == "config/status" || p == format!("{}/config/status", base_path) => {
                // Handle config status
                let registry = crate::globals::get_adapter_registry()
                    .ok_or_else(|| Error::from("Adapter registry not available"))?;
                let config_path = crate::globals::get_config_path()
                    .unwrap_or_else(|| "./config/config.toml".to_string());

                match self::config_status::handle_config_status(config_path, registry).await {
                    Ok(value) => (value, 200),
                    Err((status, message)) => {
                        let error_json = serde_json::json!({
                            "error": http::StatusCode::from_u16(status).unwrap_or(http::StatusCode::INTERNAL_SERVER_ERROR).canonical_reason().unwrap_or("Error"),
                            "message": message
                        });
                        (error_json, status)
                    }
                }
            }
            p if p == "token" || p == format!("{}/token", base_path) => {
                // Handle token save from CLI
                match self::token::handle_token_post(&envelope.original_data).await {
                    Ok(value) => (value, 200),
                    Err((status, message)) => {
                        let error_json = serde_json::json!({
                            "error": http::StatusCode::from_u16(status).unwrap_or(http::StatusCode::INTERNAL_SERVER_ERROR).canonical_reason().unwrap_or("Error"),
                            "message": message
                        });
                        (error_json, status)
                    }
                }
            }
            p if p == "update" || p == format!("{}/update", base_path) => {
                // Handle configuration upload to Runbeam Cloud
                let config = crate::globals::get_config();

                if let Some(forbidden) = cloud_integration_disabled_response(config.as_deref()) {
                    forbidden
                } else {
                    match self::update::handle_update().await {
                        Ok((value, status)) => (value, status),
                        Err((status, message)) => {
                            let error_json = serde_json::json!({
                                "error": http::StatusCode::from_u16(status)
                                    .unwrap_or(http::StatusCode::INTERNAL_SERVER_ERROR)
                                    .canonical_reason()
                                    .unwrap_or("Error"),
                                "message": message
                            });
                            (error_json, status)
                        }
                    }
                }
            }
            _ => (serde_json::json!({"error": "Not found"}), 404),
        };

        let body = serde_json::to_vec(&response_value)
            .map_err(|_| Error::from("Failed to serialize management response"))?;

        let mut headers = HashMap::new();
        headers.insert("content-type".to_string(), "application/json".to_string());

        let mut response_envelope = ResponseEnvelope::from_backend_with_command(
            envelope.request_details.clone(),
            status_code,
            headers,
            body,
            None,
            envelope.command.clone(),
        );

        response_envelope.normalized_data = Some(response_value);

        Ok(response_envelope)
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
            .insert("service".to_string(), "management".to_string());
        Ok(())
    }

    async fn endpoint_outgoing_response(
        &self,
        envelope: ResponseEnvelope<Vec<u8>>,
        _options: &HashMap<String, Value>,
    ) -> Result<Response, Error> {
        // Build response from ResponseEnvelope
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
                .map_err(|_| Error::from("Failed to serialize management response JSON"))?;
            Body::from(body_bytes)
        } else {
            Body::empty()
        };

        builder
            .body(body)
            .map_err(|_| Error::from("Failed to construct management response"))
    }
}

#[cfg(test)]
mod tests {
    use super::cloud_integration_disabled_response;
    use crate::config::config::Config;
    use crate::config::provider_config::ProviderConfig;

    fn config_with_provider(name: &str, api: Option<&str>, poll_interval_secs: u64) -> Config {
        let mut config = Config::default();
        config.provider.insert(
            name.to_string(),
            ProviderConfig {
                api: api.map(str::to_string),
                poll_interval_secs,
            },
        );
        config
    }

    fn assert_forbidden(response: Option<(serde_json::Value, u16)>, provider: &str) {
        let (body, status) = response.expect("expected a 403 response");
        assert_eq!(status, 403);
        assert_eq!(body["error"], "Forbidden");
        let message = body["message"].as_str().expect("message is a string");
        assert!(message.starts_with("Runbeam Cloud integration is disabled"));
        assert!(
            message.contains(&format!("[provider.{}]", provider)),
            "message should name the primary provider: {}",
            message
        );
    }

    #[test]
    fn provider_runbeam_without_legacy_flag_is_allowed() {
        let config = config_with_provider("runbeam", Some("https://api.runbeam.cloud"), 30);
        assert!(!config.runbeam.enabled);

        assert!(cloud_integration_disabled_response(Some(&config)).is_none());
    }

    #[test]
    fn legacy_runbeam_enabled_is_allowed() {
        let mut config = Config::default();
        config.runbeam.enabled = true;

        assert!(cloud_integration_disabled_response(Some(&config)).is_none());
    }

    #[test]
    fn no_cloud_configuration_is_forbidden() {
        let config = Config::default();

        assert_forbidden(
            cloud_integration_disabled_response(Some(&config)),
            "runbeam",
        );
    }

    #[test]
    fn provider_with_polling_disabled_is_forbidden() {
        let config = config_with_provider("runbeam", Some("https://api.runbeam.cloud"), 0);

        assert_forbidden(
            cloud_integration_disabled_response(Some(&config)),
            "runbeam",
        );
    }

    #[test]
    fn local_primary_provider_is_forbidden() {
        let mut config = Config::default();
        config.proxy.primary_provider = "local".to_string();

        assert_forbidden(cloud_integration_disabled_response(Some(&config)), "local");
    }

    #[test]
    fn missing_config_is_forbidden() {
        assert_forbidden(cloud_integration_disabled_response(None), "runbeam");
    }
}
