use crate::models::connection::ConnectionConfig;
use crate::models::services::services::{resolve_service, ServiceType};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;

#[derive(Debug, Deserialize, Clone, PartialEq)]
pub struct Endpoint {
    pub service: String, // The service type, e.g., "http", "fhir", etc.
    #[serde(default)]
    pub options: Option<HashMap<String, serde_json::Value>>, // Service-specific options
    pub peer_ref: Option<String>,
    pub connection: Option<ConnectionConfig>,
    /// Authentication reference (DSL v1.9.0+): ID of global authentication definition
    pub authentication: Option<String>,
    /// Largest request body this endpoint accepts, in bytes. Overrides
    /// `proxy.content_limits.max_body_size` for this endpoint only, for
    /// example to let a DICOMweb endpoint take large uploads.
    #[serde(default)]
    pub max_body_size: Option<usize>,
}

impl Endpoint {
    /// Resolves the service type using the centralized service resolver
    pub fn resolve_service(&self) -> Result<Box<dyn ServiceType<ReqBody = Value>>, String> {
        resolve_service(&self.service)
    }

    /// The body size limit for this endpoint: its own `max_body_size`, or
    /// the global limit when it sets none.
    pub fn effective_max_body_size(&self, global_limit: usize) -> usize {
        self.max_body_size.unwrap_or(global_limit)
    }
}
