use harmony_jolt::{transform, TransformSpec};
use serde::Deserialize;
use serde_json::Value;
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum TransformError {
    #[error("Failed to read JOLT spec file: {0}")]
    FileRead(#[from] std::io::Error),
    #[error("Failed to parse JOLT spec JSON: {0}")]
    SpecParse(#[from] serde_json::Error),
    #[error("JOLT transformation failed: {0}")]
    TransformFailed(String),
}

#[derive(Debug, Deserialize, Clone)]
pub struct TransformConfig {
    pub spec_path: String,
    /// Apply transform on which direction: "left", "right", or "both" (default)
    #[serde(default = "default_apply")]
    pub apply: String,
    /// Whether to fail the request on transform errors
    #[serde(default = "default_fail_on_error")]
    pub fail_on_error: bool,
}

fn default_apply() -> String {
    "both".to_string()
}

fn default_fail_on_error() -> bool {
    true
}

pub struct JoltTransformEngine {
    spec: TransformSpec,
    config: TransformConfig,
}

impl JoltTransformEngine {
    /// Create a new transform engine from a config
    pub fn new(config: TransformConfig) -> Result<Self, TransformError> {
        let spec_content = std::fs::read_to_string(&config.spec_path)?;
        let spec: TransformSpec = serde_json::from_str(&spec_content)?;

        tracing::info!("Loaded JOLT transform spec from: {}", config.spec_path);

        Ok(Self { spec, config })
    }

    /// Create a new transform engine from a spec path (for backwards compatibility)
    pub fn from_spec_path<P: AsRef<Path>>(spec_path: P) -> Result<Self, TransformError> {
        let config = TransformConfig {
            spec_path: spec_path.as_ref().to_string_lossy().to_string(),
            apply: default_apply(),
            fail_on_error: default_fail_on_error(),
        };
        Self::new(config)
    }

    /// Apply the JOLT transform to input JSON
    pub fn transform(&self, input: Value) -> Result<Value, TransformError> {
        transform(input, &self.spec).map_err(|e| TransformError::TransformFailed(e.to_string()))
    }

    /// Check if transform should be applied on the left side (request to backend)
    pub fn should_apply_left(&self) -> bool {
        matches!(self.config.apply.as_str(), "left" | "both")
    }

    /// Check if transform should be applied on the right side (response from backend)
    pub fn should_apply_right(&self) -> bool {
        matches!(self.config.apply.as_str(), "right" | "both")
    }

    /// Whether to fail on transform errors
    pub fn should_fail_on_error(&self) -> bool {
        self.config.fail_on_error
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use tempfile::NamedTempFile;

    #[test]
    fn test_simple_shift_transform() {
        // Create a temporary JOLT spec file
        let spec = json!([{
            "operation": "shift",
            "spec": {
                "name": "data.name",
                "account": "data.account"
            }
        }]);

        let temp_file = NamedTempFile::new().unwrap();
        fs::write(&temp_file, serde_json::to_string_pretty(&spec).unwrap()).unwrap();

        let engine = JoltTransformEngine::from_spec_path(temp_file.path()).unwrap();

        let input = json!({
            "id": 1,
            "name": "John Smith",
            "account": {
                "id": 1000,
                "type": "Checking"
            }
        });

        let output = engine.transform(input).unwrap();

        let expected = json!({
            "data": {
                "name": "John Smith",
                "account": {
                    "id": 1000,
                    "type": "Checking"
                }
            }
        });

        assert_eq!(output, expected);
    }

    #[test]
    fn test_wildcard_transform() {
        // &0 references the matched key, so "*": "data.&0" means
        // "copy each field to data.{original_key}"
        let spec = json!([{
            "operation": "shift",
            "spec": {
                "*": "data.&0"
            }
        }]);

        let temp_file = NamedTempFile::new().unwrap();
        fs::write(&temp_file, serde_json::to_string_pretty(&spec).unwrap()).unwrap();

        let engine = JoltTransformEngine::from_spec_path(temp_file.path()).unwrap();

        let input = json!({
            "id": 1,
            "name": "John Smith"
        });

        let output = engine.transform(input).unwrap();

        // &0 resolves to the matched key ("id", "name"), so output is data.id, data.name
        let expected = json!({
            "data": {
                "id": 1,
                "name": "John Smith"
            }
        });

        assert_eq!(output, expected);
    }

    #[test]
    fn test_array_index_reference() {
        // Test [&N] syntax for array index references
        // This extracts array entries into structured objects
        let spec = json!([{
            "operation": "shift",
            "spec": {
                "items": {
                    "*": {
                        "name": "results[&1].name",
                        "value": "results[&1].value"
                    }
                }
            }
        }]);

        let temp_file = NamedTempFile::new().unwrap();
        fs::write(&temp_file, serde_json::to_string_pretty(&spec).unwrap()).unwrap();

        let engine = JoltTransformEngine::from_spec_path(temp_file.path()).unwrap();

        let input = json!({
            "items": [
                { "name": "first", "value": 1 },
                { "name": "second", "value": 2 }
            ]
        });

        let output = engine.transform(input).unwrap();

        // [&1] references the array index, so each item goes to results[0], results[1]
        let expected = json!({
            "results": [
                { "name": "first", "value": 1 },
                { "name": "second", "value": 2 }
            ]
        });

        assert_eq!(output, expected);
    }

    #[test]
    fn test_should_apply_left() {
        let spec = json!([{"operation": "shift", "spec": {"a": "b"}}]);
        let temp_file = NamedTempFile::new().unwrap();
        fs::write(&temp_file, serde_json::to_string_pretty(&spec).unwrap()).unwrap();

        // Test "left" - should apply left only
        let config_left = TransformConfig {
            spec_path: temp_file.path().to_string_lossy().to_string(),
            apply: "left".to_string(),
            fail_on_error: true,
        };
        let engine_left = JoltTransformEngine::new(config_left).unwrap();
        assert!(engine_left.should_apply_left());
        assert!(!engine_left.should_apply_right());

        // Test "right" - should apply right only
        let config_right = TransformConfig {
            spec_path: temp_file.path().to_string_lossy().to_string(),
            apply: "right".to_string(),
            fail_on_error: true,
        };
        let engine_right = JoltTransformEngine::new(config_right).unwrap();
        assert!(!engine_right.should_apply_left());
        assert!(engine_right.should_apply_right());

        // Test "both" - should apply both
        let config_both = TransformConfig {
            spec_path: temp_file.path().to_string_lossy().to_string(),
            apply: "both".to_string(),
            fail_on_error: true,
        };
        let engine_both = JoltTransformEngine::new(config_both).unwrap();
        assert!(engine_both.should_apply_left());
        assert!(engine_both.should_apply_right());
    }

    #[test]
    fn test_should_fail_on_error() {
        let spec = json!([{"operation": "shift", "spec": {"a": "b"}}]);
        let temp_file = NamedTempFile::new().unwrap();
        fs::write(&temp_file, serde_json::to_string_pretty(&spec).unwrap()).unwrap();

        let config_fail = TransformConfig {
            spec_path: temp_file.path().to_string_lossy().to_string(),
            apply: "both".to_string(),
            fail_on_error: true,
        };
        let engine_fail = JoltTransformEngine::new(config_fail).unwrap();
        assert!(engine_fail.should_fail_on_error());

        let config_no_fail = TransformConfig {
            spec_path: temp_file.path().to_string_lossy().to_string(),
            apply: "both".to_string(),
            fail_on_error: false,
        };
        let engine_no_fail = JoltTransformEngine::new(config_no_fail).unwrap();
        assert!(!engine_no_fail.should_fail_on_error());
    }

    #[test]
    fn test_default_operation() {
        let spec = json!([{
            "operation": "default",
            "spec": {
                "status": "pending",
                "count": 0
            }
        }]);

        let temp_file = NamedTempFile::new().unwrap();
        fs::write(&temp_file, serde_json::to_string_pretty(&spec).unwrap()).unwrap();

        let engine = JoltTransformEngine::from_spec_path(temp_file.path()).unwrap();

        // Input with missing fields
        let input = json!({
            "name": "test"
        });

        let output = engine.transform(input).unwrap();

        // Default values should be added
        assert_eq!(output.get("name").and_then(|v| v.as_str()), Some("test"));
        assert_eq!(
            output.get("status").and_then(|v| v.as_str()),
            Some("pending")
        );
        assert_eq!(output.get("count").and_then(|v| v.as_i64()), Some(0));
    }

    #[test]
    fn test_invalid_spec_file() {
        let result = JoltTransformEngine::from_spec_path("/nonexistent/path/spec.json");
        assert!(result.is_err());
    }

    /// Runs the real fhir_dicom example spec with the `{data, context}` input
    /// the transform middleware builds. The spec copies query metadata from
    /// `context.target_details` into a DIMSE identifier under `data`.
    #[test]
    fn test_parse_real_fhir_to_dicom_params_spec() {
        let spec_path = format!(
            "{}/../../../harmony-examples/pipelines/fhir_dicom/transforms/fhir_to_dicom_params.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let engine = JoltTransformEngine::from_spec_path(&spec_path)
            .expect("should parse real fhir_to_dicom_params.json");

        let input = json!({
            "data": {},
            "context": {
                "target_details": {
                    "metadata": {
                        "PatientID": "PID156695",
                        "StudyInstanceUID": "1.2.3"
                    }
                }
            }
        });
        let out = engine.transform(input).expect("transform ok");

        let expected = json!({
            "data": {
                "dimse_identifier": {
                    "00100020": { "vr": "LO", "Value": ["PID156695"] },
                    "0020000D": { "vr": "UI", "Value": ["1.2.3"] },
                    "00080060": { "vr": "CS", "Value": [] },
                    "00080020": { "vr": "DA", "Value": [] },
                    "00080050": { "vr": "SH", "Value": [] }
                }
            }
        });
        assert_eq!(out, expected);
    }

    /// Runs the real fhir_dicom example spec that turns C-FIND matches into a
    /// FHIR Bundle. `dicom_flatten` runs before it in the pipeline, so each
    /// match maps a tag to a plain value. The spec writes the Bundle at the top
    /// level, and the middleware uses the whole output when `data` is absent.
    /// Two matches check that each entry keeps its own values.
    #[test]
    fn test_parse_real_dicom_to_fhir_bundle_spec() {
        let spec_path = format!(
            "{}/../../../harmony-examples/pipelines/fhir_dicom/transforms/dicom_to_fhir_bundle.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let engine = JoltTransformEngine::from_spec_path(&spec_path)
            .expect("should parse real dicom_to_fhir_bundle.json");

        let input = json!({
            "data": {
                "matches": [
                    {
                        "0020000D": "1.2.3",
                        "00080050": "ACC1",
                        "00100020": "PID156695",
                        "00080020": "20241015"
                    },
                    {
                        "0020000D": "4.5.6",
                        "00080050": "ACC2",
                        "00100020": "PID2",
                        "00080020": "20250102"
                    }
                ]
            },
            "context": {}
        });
        let out = engine.transform(input).expect("transform ok");

        let expected = json!({
            "resourceType": "Bundle",
            "type": "collection",
            "entry": [
                {
                    "resource": {
                        "resourceType": "ImagingStudy",
                        "status": "available",
                        "id": "1.2.3",
                        "identifier": [
                            {
                                "system": "urn:dicom:uid",
                                "use": "official",
                                "value": "urn:oid:1.2.3"
                            },
                            {
                                "system": "http://hospital.example.org/accession",
                                "use": "usual",
                                "value": "ACC1"
                            }
                        ],
                        "subject": {
                            "identifier": {
                                "system": "http://hospital.example.org/patients",
                                "value": "PID156695"
                            }
                        },
                        "started": "2024-10-15"
                    }
                },
                {
                    "resource": {
                        "resourceType": "ImagingStudy",
                        "status": "available",
                        "id": "4.5.6",
                        "identifier": [
                            {
                                "system": "urn:dicom:uid",
                                "use": "official",
                                "value": "urn:oid:4.5.6"
                            },
                            {
                                "system": "http://hospital.example.org/accession",
                                "use": "usual",
                                "value": "ACC2"
                            }
                        ],
                        "subject": {
                            "identifier": {
                                "system": "http://hospital.example.org/patients",
                                "value": "PID2"
                            }
                        },
                        "started": "2025-01-02"
                    }
                }
            ]
        });
        assert_eq!(out, expected);
    }
}
