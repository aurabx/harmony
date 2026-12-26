//! DIMSE Status Code Mapping
//!
//! This module provides utilities to convert between HTTP status codes, pipeline errors,
//! and DICOM DIMSE status codes as defined in DICOM PS3.4.
//!
//! # Status Code Mapping
//!
//! DIMSE status codes follow these conventions:
//! - `0x0000`: Success
//! - `0x0124`: Not authorized
//! - `0xA801`: No such object instance (404-like)
//! - `0xA700-0xA702`: Resource limitations
//! - `0xC000`: Cannot understand (400-like)
//! - `0x0110`: Processing failure (500-like)
//! - `0xFE00`: Cancel
//! - `0xFF00`: Pending (C-FIND, C-MOVE)
//!
//! # Usage
//!
//! ```text
//! use crate::adapters::dimse::status_mapper;
//! use dimse::types::DimseStatus;
//!
//! // Convert HTTP status
//! let status = status_mapper::http_status_to_dimse(404);
//! assert_eq!(status, DimseStatus::Failure(0xA801));
//!
//! // Convert pipeline error
//! let error = PipelineError::ServiceError("Not found".to_string());
//! let status = status_mapper::pipeline_error_to_dimse(&error);
//! assert_eq!(status, DimseStatus::Failure(0xA801));
//!
//! // Check if status is retriable
//! if status_mapper::is_retriable_status(&status) {
//!     // Retry logic
//! }
//! ```

use crate::models::middleware::{
    AccessDenied, DicomObjectNotFound, RateLimitExceeded, TransformTimeout, UpstreamFailure,
};
use crate::pipeline::executor::PipelineError;
use dimse::types::DimseStatus;

/// Maps HTTP status codes to DIMSE status codes
///
/// DICOM status codes follow PS3.4 conventions:
/// - 0x0000 = Success
/// - 0xFE00 = Cancel
/// - 0xFF00 = Pending (C-FIND, C-MOVE)
/// - 0xA700 = Out of Resources
/// - 0xA900 = Dataset does not match SOP Class
/// - 0xC000 = Cannot understand
/// - 0xC100-C1FF = Warning
/// - 0xFE00 = Processing failure
pub fn http_status_to_dimse(http_status: u16) -> DimseStatus {
    match http_status {
        // 2xx Success
        200..=299 => DimseStatus::Success,

        // 4xx Client Errors
        400 => DimseStatus::Failure(0xC000), // Cannot understand
        401 | 403 => DimseStatus::Failure(0x0124), // Not authorized
        404 => DimseStatus::Failure(0xA801), // No such object instance
        // 405 and 409 have no DIMSE meaning for query or retrieve.
        405 | 409 => DimseStatus::Failure(0x0110), // Processing failure
        408 => DimseStatus::Failure(0xA701),       // Unable to process (timeout)
        410 => DimseStatus::Failure(0xA801),       // No such object instance (gone)
        413 => DimseStatus::Failure(0xA700),       // Out of resources
        415 => DimseStatus::Failure(0xA900),       // Dataset does not match SOP class
        429 => DimseStatus::Failure(0xA702),       // Resource limitation

        // 5xx Server Errors
        500 => DimseStatus::Failure(0x0110), // Processing failure
        501 => DimseStatus::Failure(0x0110), // Processing failure
        502..=504 => DimseStatus::Failure(0xA701), // Out of resources/unable to process
        507 => DimseStatus::Failure(0xA700), // Out of resources

        // Default for unknown status codes
        _ if (400..500).contains(&http_status) => DimseStatus::Failure(0xC000),
        _ => DimseStatus::Failure(0x0110), // Processing failure
    }
}

/// Maps PipelineError to DIMSE status codes
pub fn pipeline_error_to_dimse(error: &PipelineError) -> DimseStatus {
    match error {
        PipelineError::ServiceError(msg) => {
            // Try to infer status from error message
            let msg_lower = msg.to_lowercase();
            if msg_lower.contains("not found") || msg_lower.contains("no such") {
                DimseStatus::Failure(0xA801) // No such object instance
            } else if msg_lower.contains("unauthorized") || msg_lower.contains("forbidden") {
                DimseStatus::Failure(0x0124) // Not authorized
            } else if msg_lower.contains("timeout") {
                DimseStatus::Failure(0xA701) // Unable to process (timeout)
            } else {
                DimseStatus::Failure(0x0110) // Processing failure
            }
        }

        PipelineError::MiddlewareError(e) => {
            if e.downcast_ref::<UpstreamFailure>().is_some() {
                DimseStatus::Failure(0xA701) // Out of resources: unable to process
            } else if e.downcast_ref::<DicomObjectNotFound>().is_some() {
                DimseStatus::Failure(0xA801) // No such object instance
            } else if e.downcast_ref::<AccessDenied>().is_some() {
                DimseStatus::Failure(0x0124) // Refused: Not authorized
            } else if e.downcast_ref::<RateLimitExceeded>().is_some() {
                DimseStatus::Failure(0xA702) // Resource limitation, as HTTP 429
            } else if e.downcast_ref::<TransformTimeout>().is_some() {
                DimseStatus::Failure(0xA701) // Unable to process, as HTTP 503
            } else {
                DimseStatus::Failure(0x0110) // Processing failure
            }
        }

        PipelineError::BackendError(msg) => {
            let msg_lower = msg.to_lowercase();
            if msg_lower.contains("not found") || msg_lower.contains("404") {
                DimseStatus::Failure(0xA801) // No such object instance
            } else if msg_lower.contains("timeout") {
                DimseStatus::Failure(0xA701) // Unable to process
            } else if msg_lower.contains("connection") || msg_lower.contains("network") {
                DimseStatus::Failure(0xA701) // Unable to process
            } else {
                DimseStatus::Failure(0x0110) // Processing failure
            }
        }

        PipelineError::ConfigError(_) => {
            DimseStatus::Failure(0x0110) // Processing failure
        }
    }
}

/// Maps common error scenarios to DIMSE status with context
#[allow(dead_code)]
pub fn error_context_to_dimse(
    http_status: Option<u16>,
    error: Option<&PipelineError>,
) -> DimseStatus {
    // Prefer pipeline error mapping if available (more specific)
    if let Some(err) = error {
        return pipeline_error_to_dimse(err);
    }

    // Fall back to HTTP status mapping
    if let Some(status) = http_status {
        return http_status_to_dimse(status);
    }

    // Default to generic processing failure
    DimseStatus::Failure(0x0110)
}

/// Check if a status indicates success (including warnings)
#[allow(dead_code)]
pub fn is_successful_status(status: &DimseStatus) -> bool {
    matches!(status, DimseStatus::Success | DimseStatus::Warning(_))
}

/// Check if a status indicates a retriable error
#[allow(dead_code)]
pub fn is_retriable_status(status: &DimseStatus) -> bool {
    match status {
        DimseStatus::Failure(code) => {
            matches!(
                *code,
                0xA701 | // Unable to process (temporary)
                0xA702 | // Resource limitation
                0xA700 // Out of resources
            )
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_http_status_2xx_success() {
        assert_eq!(http_status_to_dimse(200), DimseStatus::Success);
        assert_eq!(http_status_to_dimse(201), DimseStatus::Success);
        assert_eq!(http_status_to_dimse(204), DimseStatus::Success);
    }

    #[test]
    fn test_http_status_404_not_found() {
        assert_eq!(http_status_to_dimse(404), DimseStatus::Failure(0xA801));
    }

    #[test]
    fn test_http_status_401_unauthorized() {
        assert_eq!(http_status_to_dimse(401), DimseStatus::Failure(0x0124));
    }

    #[test]
    fn test_http_status_500_server_error() {
        assert_eq!(http_status_to_dimse(500), DimseStatus::Failure(0x0110));
    }

    #[test]
    fn test_http_statuses_with_no_dimse_meaning_map_to_processing_failure() {
        for status in [405, 409, 501] {
            assert_eq!(http_status_to_dimse(status), DimseStatus::Failure(0x0110));
        }
    }

    #[test]
    fn test_timeouts_map_to_unable_to_process() {
        assert_eq!(http_status_to_dimse(408), DimseStatus::Failure(0xA701));
        let error = PipelineError::ServiceError("request timeout".to_string());
        assert_eq!(
            pipeline_error_to_dimse(&error),
            DimseStatus::Failure(0xA701)
        );
    }

    #[test]
    fn test_http_status_503_service_unavailable() {
        assert_eq!(http_status_to_dimse(503), DimseStatus::Failure(0xA701));
    }

    #[test]
    fn test_pipeline_error_not_found() {
        let error = PipelineError::ServiceError("Resource not found".to_string());
        assert_eq!(
            pipeline_error_to_dimse(&error),
            DimseStatus::Failure(0xA801)
        );
    }

    #[test]
    fn test_pipeline_error_unauthorized() {
        let error = PipelineError::ServiceError("Unauthorized access".to_string());
        assert_eq!(
            pipeline_error_to_dimse(&error),
            DimseStatus::Failure(0x0124)
        );
    }

    #[test]
    fn test_pipeline_error_generic() {
        let error = PipelineError::ServiceError("Something went wrong".to_string());
        assert_eq!(
            pipeline_error_to_dimse(&error),
            DimseStatus::Failure(0x0110)
        );
    }

    #[test]
    fn test_middleware_upstream_failure_maps_to_a701() {
        let error = PipelineError::MiddlewareError(Box::new(UpstreamFailure {
            operation: "find".to_string(),
            detail: "connection refused to 10.0.0.5:104".to_string(),
        }));
        assert_eq!(
            pipeline_error_to_dimse(&error),
            DimseStatus::Failure(0xA701)
        );
    }

    #[test]
    fn test_middleware_dicom_object_not_found_maps_to_a801() {
        let error = PipelineError::MiddlewareError(Box::new(DicomObjectNotFound(
            "C-GET matched no instances".to_string(),
        )));
        assert_eq!(
            pipeline_error_to_dimse(&error),
            DimseStatus::Failure(0xA801)
        );
    }

    #[test]
    fn test_middleware_access_denied_maps_to_0124() {
        let error = PipelineError::MiddlewareError(Box::new(AccessDenied(
            "Client IP is not in the IP allowlist".to_string(),
        )));
        assert_eq!(
            pipeline_error_to_dimse(&error),
            DimseStatus::Failure(0x0124)
        );
    }

    #[test]
    fn test_middleware_rate_limit_maps_to_a702() {
        let error =
            PipelineError::MiddlewareError(Box::new(RateLimitExceeded("per_ip".to_string())));
        assert_eq!(
            pipeline_error_to_dimse(&error),
            DimseStatus::Failure(0xA702)
        );
    }

    #[test]
    fn test_middleware_transform_timeout_maps_to_a701() {
        let error = PipelineError::MiddlewareError(Box::new(TransformTimeout(
            "JOLT transform on left side: timed out".to_string(),
        )));
        assert_eq!(
            pipeline_error_to_dimse(&error),
            DimseStatus::Failure(0xA701)
        );
    }

    #[test]
    fn test_generic_middleware_error_maps_to_0110() {
        let error = PipelineError::MiddlewareError(Box::new(std::io::Error::new(
            std::io::ErrorKind::Other,
            "generic",
        )));
        assert_eq!(
            pipeline_error_to_dimse(&error),
            DimseStatus::Failure(0x0110)
        );
    }

    #[test]
    fn test_backend_error_404() {
        let error = PipelineError::BackendError("Backend returned 404".to_string());
        assert_eq!(
            pipeline_error_to_dimse(&error),
            DimseStatus::Failure(0xA801)
        );
    }

    #[test]
    fn test_error_context_prefers_pipeline_error() {
        let error = PipelineError::ServiceError("Not found".to_string());
        let status = error_context_to_dimse(Some(500), Some(&error));
        // Should use pipeline error mapping (0xA801) not HTTP status mapping (0x0110)
        assert_eq!(status, DimseStatus::Failure(0xA801));
    }

    #[test]
    fn test_error_context_falls_back_to_http() {
        let status = error_context_to_dimse(Some(404), None);
        assert_eq!(status, DimseStatus::Failure(0xA801));
    }

    #[test]
    fn test_error_context_default() {
        let status = error_context_to_dimse(None, None);
        assert_eq!(status, DimseStatus::Failure(0x0110));
    }

    #[test]
    fn test_is_successful_status() {
        assert!(is_successful_status(&DimseStatus::Success));
        assert!(is_successful_status(&DimseStatus::Warning(0xB000)));
        assert!(!is_successful_status(&DimseStatus::Failure(0x0110)));
        assert!(!is_successful_status(&DimseStatus::Pending));
    }

    #[test]
    fn test_is_retriable_status() {
        assert!(is_retriable_status(&DimseStatus::Failure(0xA701)));
        assert!(is_retriable_status(&DimseStatus::Failure(0xA702)));
        assert!(is_retriable_status(&DimseStatus::Failure(0xA700)));
        assert!(!is_retriable_status(&DimseStatus::Failure(0x0110)));
        assert!(!is_retriable_status(&DimseStatus::Success));
    }
}
