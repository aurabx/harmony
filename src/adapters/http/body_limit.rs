//! Request body size limits shared by the HTTP/1, HTTP/2 and HTTP/3 adapters.
//!
//! Every ingress body is buffered in full before the pipeline runs, so the
//! limit is the only bound on how much memory one request can hold. The
//! limit is `proxy.content_limits.max_body_size`, or the endpoint's own
//! `max_body_size` when it sets one.

use axum::body::Body;
use futures_util::StreamExt;
use http::header::CONTENT_LENGTH;
use http::HeaderMap;

/// Why reading a request body failed.
#[derive(Debug, thiserror::Error)]
pub enum BodyReadError {
    /// The body, or its declared `Content-Length`, is over the limit.
    /// Maps to 413 Payload Too Large.
    #[error("request body exceeds the {limit}-byte limit")]
    TooLarge { limit: usize },
    /// The transport failed while the body was being read.
    #[error("failed to read request body: {0}")]
    Read(String),
}

/// Reject a request whose declared `Content-Length` is over `limit`.
///
/// This lets an oversized request fail before any of its body is read. A
/// missing or unparsable header passes: the running count in
/// [`append_within_limit`] still applies, so it is the authoritative check.
pub fn check_declared_length(headers: &HeaderMap, limit: usize) -> Result<(), BodyReadError> {
    let declared = headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    match declared {
        Some(len) if len > limit as u64 => Err(BodyReadError::TooLarge { limit }),
        _ => Ok(()),
    }
}

/// Append `chunk` to `buf`, or fail if the total would pass `limit`.
///
/// The check runs before the copy, so `buf` never grows past `limit`.
pub fn append_within_limit(
    buf: &mut Vec<u8>,
    chunk: &[u8],
    limit: usize,
) -> Result<(), BodyReadError> {
    if buf.len().saturating_add(chunk.len()) > limit {
        return Err(BodyReadError::TooLarge { limit });
    }
    buf.extend_from_slice(chunk);
    Ok(())
}

/// Read an axum body into memory, stopping as soon as it passes `limit`.
pub async fn read_body_limited(body: Body, limit: usize) -> Result<Vec<u8>, BodyReadError> {
    let mut stream = body.into_data_stream();
    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| BodyReadError::Read(e.to_string()))?;
        append_within_limit(&mut buf, &chunk, limit)?;
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    fn headers_with_length(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_LENGTH, HeaderValue::from_str(value).unwrap());
        headers
    }

    #[test]
    fn declared_length_over_limit_is_rejected() {
        let err = check_declared_length(&headers_with_length("2049"), 2048).unwrap_err();
        assert!(matches!(err, BodyReadError::TooLarge { limit: 2048 }));
    }

    #[test]
    fn declared_length_at_limit_passes() {
        assert!(check_declared_length(&headers_with_length("2048"), 2048).is_ok());
    }

    #[test]
    fn missing_or_unparsable_length_defers_to_the_running_count() {
        assert!(check_declared_length(&HeaderMap::new(), 2048).is_ok());
        assert!(check_declared_length(&headers_with_length("lots"), 2048).is_ok());
    }

    #[test]
    fn append_stops_before_the_buffer_passes_the_limit() {
        let mut buf = vec![0u8; 1000];
        append_within_limit(&mut buf, &[1u8; 24], 1024).unwrap();
        assert_eq!(buf.len(), 1024);
        let err = append_within_limit(&mut buf, &[1u8], 1024).unwrap_err();
        assert!(matches!(err, BodyReadError::TooLarge { limit: 1024 }));
        assert_eq!(buf.len(), 1024);
    }

    #[tokio::test]
    async fn read_body_limited_reads_a_body_at_the_limit() {
        let body = Body::from(vec![7u8; 1024]);
        assert_eq!(read_body_limited(body, 1024).await.unwrap().len(), 1024);
    }

    #[tokio::test]
    async fn read_body_limited_rejects_a_streamed_body_over_the_limit() {
        let chunks: Vec<Result<Vec<u8>, std::io::Error>> =
            vec![Ok(vec![0u8; 600]), Ok(vec![0u8; 600])];
        let body = Body::from_stream(futures_util::stream::iter(chunks));
        let err = read_body_limited(body, 1024).await.unwrap_err();
        assert!(matches!(err, BodyReadError::TooLarge { limit: 1024 }));
    }
}
