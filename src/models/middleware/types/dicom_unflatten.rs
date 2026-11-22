use super::dicom_flatten::{parse_apply_option, ApplySide};
use crate::models::envelope::envelope::{RequestEnvelope, ResponseEnvelope};
use crate::models::middleware::middleware::Middleware;
use crate::utils::Error;
use async_trait::async_trait;
use serde_json::Value;

/// Configuration for DICOM unflatten middleware
#[derive(Debug, Clone, Default)]
pub struct DicomUnflattenConfig {
    pub apply: ApplySide,
}

/// Parses middleware configuration from options.
///
/// Unflatten only rewrites requests, so `apply = "right"` would turn the
/// instance into a no-op. That is rejected rather than accepted silently.
pub fn parse_config(
    options: &std::collections::HashMap<String, Value>,
) -> Result<DicomUnflattenConfig, String> {
    let apply = parse_apply_option("dicom_unflatten", options)?;
    if apply == ApplySide::Right {
        return Err("dicom_unflatten only acts on requests; option 'apply' must be \"left\" or \"both\", got \"right\"".to_string());
    }
    Ok(DicomUnflattenConfig { apply })
}

/// DICOM JSON unflattening middleware
/// Converts flat key-value pairs back to standard DICOM JSON format (with vr/Value)
pub struct DicomUnflattenMiddleware {
    apply: ApplySide,
}

impl DicomUnflattenMiddleware {
    pub fn new(config: DicomUnflattenConfig) -> Self {
        Self {
            apply: config.apply,
        }
    }
}

#[async_trait]
impl Middleware for DicomUnflattenMiddleware {
    async fn left(
        &self,
        mut envelope: RequestEnvelope<Value>,
    ) -> Result<RequestEnvelope<Value>, Error> {
        if !self.apply.includes_left() {
            return Ok(envelope);
        }
        if let Some(ref data) = envelope.normalized_data {
            // Store snapshot before transformation if not already present
            if envelope.normalized_snapshot.is_none() {
                envelope.normalized_snapshot = Some(data.clone());
            }

            match super::dicom_flatten::unflatten_dicom_json(data) {
                Ok(unflattened) => {
                    // The unflattened document is the request body the backend
                    // should receive. Writing it here also undoes a body set by
                    // an earlier dicom_flatten in the same chain.
                    envelope.original_data = unflattened.clone();
                    envelope.normalized_data = Some(unflattened);
                    tracing::debug!("Applied DICOM unflatten on request");
                }
                Err(e) => {
                    tracing::error!("DICOM unflatten failed: {}", e);
                    return Err(Error::from(format!("DICOM unflatten failed: {}", e)));
                }
            }
        }

        Ok(envelope)
    }

    async fn right(
        &self,
        envelope: ResponseEnvelope<Value>,
    ) -> Result<ResponseEnvelope<Value>, Error> {
        // Unflatten is typically used on requests, not responses
        Ok(envelope)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::envelope::envelope::RequestEnvelopeBuilder;
    use serde_json::json;

    fn opts(pairs: &[(&str, Value)]) -> std::collections::HashMap<String, Value> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }

    #[test]
    fn parse_config_defaults_apply_to_both() {
        assert_eq!(parse_config(&opts(&[])).unwrap().apply, ApplySide::Both);
    }

    #[test]
    fn parse_config_rejects_apply_right() {
        let err = parse_config(&opts(&[("apply", json!("right"))])).unwrap_err();
        assert!(err.contains("only acts on requests"), "{err}");
    }

    #[test]
    fn parse_config_rejects_apply_right_in_any_case() {
        let err = parse_config(&opts(&[("apply", json!("RIGHT"))])).unwrap_err();
        assert!(err.contains("only acts on requests"), "{err}");
    }

    #[test]
    fn parse_config_rejects_unknown_option() {
        let err = parse_config(&opts(&[("mode", json!("x"))])).unwrap_err();
        assert!(
            err.contains("dicom_unflatten") && err.contains("'mode'"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn apply_left_unflattens_the_request() {
        let cfg = parse_config(&opts(&[("apply", json!("left"))])).unwrap();
        let flat = json!({ "00100020": "PID1" });
        let envelope = RequestEnvelopeBuilder::new()
            .method("POST")
            .uri("/x")
            .original_data(flat.clone())
            .normalized_data(Some(flat))
            .build()
            .unwrap();
        let result = DicomUnflattenMiddleware::new(cfg)
            .left(envelope)
            .await
            .unwrap();
        assert_eq!(
            result.normalized_data,
            Some(json!({ "00100020": { "vr": "LO", "Value": ["PID1"] } }))
        );
    }

    #[tokio::test]
    async fn test_left_writes_unflattened_body_to_original_data() {
        let flat = json!({ "00100020": "PID1" });
        let envelope = RequestEnvelopeBuilder::new()
            .method("POST")
            .uri("/x")
            .original_data(flat.clone())
            .normalized_data(Some(flat))
            .build()
            .unwrap();

        let result = DicomUnflattenMiddleware::new(DicomUnflattenConfig::default())
            .left(envelope)
            .await
            .unwrap();

        let expected = json!({ "00100020": { "vr": "LO", "Value": ["PID1"] } });
        assert_eq!(result.original_data, expected);
        assert_eq!(result.normalized_data, Some(expected));
    }
}
