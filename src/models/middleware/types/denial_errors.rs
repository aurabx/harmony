use thiserror::Error;

/// Path not found / path filter denial error type for middleware
///
/// Returns HTTP 404 Not Found when a path is denied by path filter rules.
#[derive(Debug, Error)]
#[error("Path not found: {0}")]
pub struct PathDenied(pub String);

/// Method not allowed error type for middleware
///
/// Returns HTTP 405 Method Not Allowed when a request uses a disallowed HTTP method.
///
/// Only the `policies` middleware should raise this. On a DIMSE study run
/// (`store_unit = "study"`) it moves the study to `failed/` without a retry
/// (ADR 0002).
#[derive(Debug, Error)]
#[error("Method not allowed: {0}")]
pub struct MethodDenied(pub String);

/// Unsupported media type error for middleware
///
/// Returns HTTP 415 Unsupported Media Type when content-type is not allowed.
///
/// Only the `policies` middleware should raise this. On a DIMSE study run
/// (`store_unit = "study"`) it moves the study to `failed/` without a retry
/// (ADR 0002).
#[derive(Debug, Error)]
#[error("Unsupported media type: {0}")]
pub struct ContentTypeDenied(pub String);

/// Rate limit exceeded error for middleware
///
/// Returns HTTP 429 Too Many Requests when rate limit is exceeded.
///
/// Only the `policies` middleware should raise this. On a DIMSE study run
/// (`store_unit = "study"`) it moves the study to `failed/` without a retry
/// (ADR 0002).
#[derive(Debug, Error)]
#[error("Rate limit exceeded: {0}")]
pub struct RateLimitExceeded(pub String);

/// Access forbidden error for middleware and backends
///
/// Returns HTTP 403 Forbidden. `policies` raises it for the IP allow and
/// deny rules, for any deny rule other than `rate_limit`, `method` and
/// `content_type`, and when no allow rule matches. The `dicom_scu` and
/// `dicom_scu_streaming` backends raise it for an operation their
/// `allowed_operations` option does not list.
///
/// Only those raise this, because each refusal is fixed by configuration
/// and a retry cannot succeed. On a DIMSE study run
/// (`store_unit = "study"`) it moves the study to `failed/` without a retry
/// (ADR 0002).
#[derive(Debug, Error)]
#[error("Access forbidden: {0}")]
pub struct AccessDenied(pub String);

/// Upstream failure error for middleware
///
/// A backend reported that the requested operation failed, for example a
/// DIMSE C-FIND, C-GET or C-MOVE that could not reach the remote PACS.
/// The HTTP adapters answer with 502 Bad Gateway.
/// `status_mapper::pipeline_error_to_dimse` maps it to 0xA701. The DIMSE
/// adapter sends that to a C-GET or C-MOVE client, and 0xA700 to a C-FIND
/// client, because PS3.4 defines 0xA701 only for C-GET and C-MOVE.
///
/// The message names the operation and carries the raw backend error, which
/// often includes hosts, ports and AE titles. It is for server logs only.
/// Adapters must never send it to clients.
#[derive(Debug, Error)]
#[error("Upstream {operation} failed: {detail}")]
pub struct UpstreamFailure {
    pub operation: String,
    pub detail: String,
}

/// DICOM object not found error for middleware
///
/// A retrieve succeeded but matched no instances, for example a C-GET for a
/// study the PACS does not hold. The HTTP adapters answer with 404 Not Found.
/// `status_mapper::pipeline_error_to_dimse` maps it to 0xA801.
///
/// The message is for server logs only. Adapters must never send it to
/// clients.
#[derive(Debug, Error)]
#[error("No DICOM object found: {0}")]
pub struct DicomObjectNotFound(pub String);

/// Transform timeout error for middleware
///
/// A JOLT transform did not get a free slot, or did not finish, within its
/// `timeout_ms`. The proxy is shedding load, so the HTTP adapters answer
/// with 503 Service Unavailable. The request always fails, whatever
/// `fail_on_error` says.
#[derive(Debug, Error)]
#[error("Transform timed out: {0}")]
pub struct TransformTimeout(pub String);
