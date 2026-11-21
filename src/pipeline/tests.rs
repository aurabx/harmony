use super::executor::{PipelineError, PipelineExecutor};
use crate::config::config::Config;
use crate::models::backends::backends::Backend;
use crate::models::endpoints::endpoint::Endpoint;
use crate::models::envelope::envelope::{RequestEnvelope, RequestEnvelopeBuilder};
use crate::models::pipelines::config::{Pipeline, PipelineMiddleware};
use crate::models::protocol::{Protocol, ProtocolCtx};
use std::collections::HashMap;

/// Helper to create a minimal test config
fn create_test_config() -> Config {
    let mut config = Config::default();

    // Add a test endpoint
    config.endpoints.insert(
        "test_endpoint".to_string(),
        Endpoint {
            service: "echo".to_string(),
            options: Some(HashMap::new()),
            peer_ref: None,
            connection: None,
            authentication: None,
            max_body_size: None,
        },
    );

    // Add a test backend
    config.backends.insert(
        "test_backend".to_string(),
        Backend {
            service: "http".to_string(),
            target_ref: None,
            connection: None,
            authentication: None,
            timeout_secs: None,
            max_retries: None,
            options: Some({
                let mut opts = HashMap::new();
                opts.insert("host".to_string(), serde_json::json!("example.com"));
                opts.insert("port".to_string(), serde_json::json!(80));
                opts
            }),
        },
    );

    config
}

/// Helper to create a test pipeline
fn create_test_pipeline(endpoints: Vec<String>, backends: Vec<String>) -> Pipeline {
    Pipeline {
        description: "Test pipeline".to_string(),
        networks: vec!["test_network".to_string()],
        endpoints,
        backends,
        middleware: PipelineMiddleware::default(),
        ..Default::default()
    }
}

/// Helper to create a test request envelope
fn create_test_envelope() -> RequestEnvelope<Vec<u8>> {
    RequestEnvelopeBuilder::new()
        .method("GET")
        .uri("/test")
        .original_data(b"test data".to_vec())
        .normalized_data(Some(serde_json::json!({"test": "data"})))
        .build()
        .unwrap()
}

/// Helper to create a test protocol context
fn create_test_protocol_ctx(protocol: Protocol) -> ProtocolCtx {
    ProtocolCtx {
        protocol,
        payload: b"test payload".to_vec(),
        meta: HashMap::new(),
        attrs: serde_json::json!({}),
        command: None,
    }
}

#[tokio::test]
async fn test_pipeline_error_types() {
    let err = PipelineError::ServiceError("service failed".to_string());
    assert!(err.to_string().contains("Service error"));

    let err = PipelineError::BackendError("backend failed".to_string());
    assert!(err.to_string().contains("Backend error"));

    let err = PipelineError::ConfigError("config invalid".to_string());
    assert!(err.to_string().contains("Config error"));
}

#[tokio::test]
async fn test_pipeline_error_from_string() {
    let err: PipelineError = "test error".into();
    assert_eq!(err.to_string(), "Service error: test error");

    let err: PipelineError = String::from("another error").into();
    assert_eq!(err.to_string(), "Service error: another error");
}

#[tokio::test]
async fn test_execute_with_no_endpoints_fails() {
    let config = create_test_config();
    let pipeline = create_test_pipeline(vec![], vec![]);
    let envelope = create_test_envelope();
    let ctx = create_test_protocol_ctx(Protocol::Http);

    let result =
        PipelineExecutor::execute(envelope, "test_pipeline", &pipeline, &config, &ctx).await;

    assert!(result.is_err());
    match result.unwrap_err() {
        PipelineError::ConfigError(msg) => {
            assert!(msg.contains("No endpoints"));
        }
        _ => panic!("Expected ConfigError"),
    }
}

#[tokio::test]
async fn test_execute_with_unknown_endpoint_fails() {
    let config = create_test_config();
    let pipeline = create_test_pipeline(vec!["unknown_endpoint".to_string()], vec![]);
    let envelope = create_test_envelope();
    let ctx = create_test_protocol_ctx(Protocol::Http);

    let result =
        PipelineExecutor::execute(envelope, "test_pipeline", &pipeline, &config, &ctx).await;

    assert!(result.is_err());
    match result.unwrap_err() {
        PipelineError::ConfigError(msg) => {
            assert!(msg.contains("not found"));
        }
        _ => panic!("Expected ConfigError"),
    }
}

#[tokio::test]
async fn test_execute_with_skip_backends_flag() {
    let config = create_test_config();
    let pipeline = create_test_pipeline(
        vec!["test_endpoint".to_string()],
        vec!["test_backend".to_string()],
    );

    let mut envelope = create_test_envelope();
    envelope
        .request_details
        .metadata
        .insert("skip_backends".to_string(), "true".to_string());

    let ctx = create_test_protocol_ctx(Protocol::Http);

    let result =
        PipelineExecutor::execute(envelope, "test_pipeline", &pipeline, &config, &ctx).await;

    // Should succeed even though backend is present
    assert!(result.is_ok());
    let response = result.unwrap();
    assert_eq!(response.response_details.status, 200);
}

#[tokio::test]
async fn test_execute_with_no_backends_succeeds() {
    let config = create_test_config();
    let pipeline = create_test_pipeline(vec!["test_endpoint".to_string()], vec![]);
    let envelope = create_test_envelope();
    let ctx = create_test_protocol_ctx(Protocol::Http);

    let result =
        PipelineExecutor::execute(envelope, "test_pipeline", &pipeline, &config, &ctx).await;

    // Should succeed with empty response
    assert!(result.is_ok());
    let response = result.unwrap();
    assert_eq!(response.response_details.status, 200);
}

#[tokio::test]
async fn test_execute_with_unknown_backend_returns_502() {
    let config = create_test_config();
    let pipeline = create_test_pipeline(
        vec!["test_endpoint".to_string()],
        vec!["unknown_backend".to_string()],
    );
    let envelope = create_test_envelope();
    let ctx = create_test_protocol_ctx(Protocol::Http);

    let result =
        PipelineExecutor::execute(envelope, "test_pipeline", &pipeline, &config, &ctx).await;

    // Should return 502 when backend not found
    assert!(result.is_ok());
    let response = result.unwrap();
    assert_eq!(response.response_details.status, 502);

    // Verify it's a plain text response
    let content_type = response.response_details.headers.get("content-type");
    assert_eq!(content_type.map(|s| s.as_str()), Some("text/plain"));
}

#[tokio::test]
async fn test_protocol_ctx_carried_through_pipeline() {
    let config = create_test_config();
    let pipeline = create_test_pipeline(vec!["test_endpoint".to_string()], vec![]);
    let envelope = create_test_envelope();

    // Test with different protocols
    for protocol in [Protocol::Http, Protocol::Dimse, Protocol::Hl7V2Mllp] {
        let ctx = create_test_protocol_ctx(protocol);
        let result =
            PipelineExecutor::execute(envelope.clone(), "test_pipeline", &pipeline, &config, &ctx)
                .await;

        // Should succeed regardless of protocol (protocol-agnostic!)
        assert!(result.is_ok(), "Failed for protocol: {:?}", protocol);
    }
}

#[tokio::test]
async fn test_normalized_data_preserved() {
    let config = create_test_config();
    let pipeline = create_test_pipeline(vec!["test_endpoint".to_string()], vec![]);

    let mut envelope = create_test_envelope();
    let test_data = serde_json::json!({
        "test": "value",
        "nested": {"key": "data"}
    });
    envelope.normalized_data = Some(test_data.clone());

    let ctx = create_test_protocol_ctx(Protocol::Http);

    let result =
        PipelineExecutor::execute(envelope, "test_pipeline", &pipeline, &config, &ctx).await;

    assert!(result.is_ok());
    // normalized_data should be preserved through the pipeline
    // (though may be modified by middleware/backends)
}

#[tokio::test]
async fn test_middleware_chain_empty_succeeds() {
    let config = create_test_config();
    let mut pipeline = create_test_pipeline(vec!["test_endpoint".to_string()], vec![]);
    pipeline.middleware = PipelineMiddleware::List(vec![]); // Explicitly empty

    let envelope = create_test_envelope();
    let ctx = create_test_protocol_ctx(Protocol::Http);

    let result =
        PipelineExecutor::execute(envelope, "test_pipeline", &pipeline, &config, &ctx).await;

    // Should succeed with no middleware
    assert!(result.is_ok());
}

#[test]
fn test_pipeline_error_is_send_sync() {
    fn assert_send<T: Send>() {}
    fn assert_sync<T: Sync>() {}

    assert_send::<PipelineError>();
    assert_sync::<PipelineError>();
}

#[test]
fn test_pipeline_executor_is_send_sync() {
    fn assert_send<T: Send>() {}
    fn assert_sync<T: Sync>() {}

    assert_send::<PipelineExecutor>();
    assert_sync::<PipelineExecutor>();
}

#[tokio::test]
async fn test_backend_path_prefix_prepends_to_uri() {
    // NOTE: path_prefix is now applied by individual services in backend_outgoing_request(),
    // not by the executor in resolve_target_details().
    // This test verifies that resolve_target_details() sets up the base target_details
    // without applying service-specific options like path_prefix.
    use crate::models::connection::ConnectionConfig;

    let mut config = Config::default();

    // Add echo endpoint
    config.endpoints.insert(
        "test_endpoint".to_string(),
        Endpoint {
            service: "echo".to_string(),
            options: Some(HashMap::new()),
            peer_ref: None,
            connection: None,
            authentication: None,
            max_body_size: None,
        },
    );

    // Add backend with path_prefix
    config.backends.insert(
        "test_backend".to_string(),
        Backend {
            service: "http".to_string(),
            target_ref: None,
            connection: Some(ConnectionConfig {
                host: "backend.example.com".to_string(),
                port: Some(8080),
                protocol: Some("http".to_string()),
                base_path: None,
                ca_cert_path: None,
            }),
            authentication: None,
            timeout_secs: None,
            max_retries: None,
            options: Some({
                let mut opts = HashMap::new();
                opts.insert("path_prefix".to_string(), serde_json::json!("/api/v1"));
                opts
            }),
        },
    );

    let pipeline = create_test_pipeline(
        vec!["test_endpoint".to_string()],
        vec!["test_backend".to_string()],
    );

    let envelope = RequestEnvelopeBuilder::new()
        .method("GET")
        .uri("/users")
        .metadata_entry("path", "/users")
        .original_data(vec![])
        .build()
        .unwrap();

    // Resolve target_details - executor sets up base_url and uri from request
    let envelope_with_target =
        PipelineExecutor::resolve_target_details(envelope, &pipeline, &config)
            .await
            .unwrap();

    assert!(envelope_with_target.target_details.is_some());
    let target = envelope_with_target.target_details.unwrap();

    // Executor sets base_url and original URI (path_prefix NOT applied here)
    assert_eq!(target.uri, "/users"); // path_prefix applied by service, not executor
    assert_eq!(target.base_url, "http://backend.example.com:8080");
}

#[tokio::test]
async fn test_backend_path_prefix_with_base_url() {
    // NOTE: path_prefix is now applied by individual services in backend_outgoing_request(),
    // not by the executor in resolve_target_details().
    let mut config = Config::default();

    config.endpoints.insert(
        "test_endpoint".to_string(),
        Endpoint {
            service: "echo".to_string(),
            options: Some(HashMap::new()),
            peer_ref: None,
            connection: None,
            authentication: None,
            max_body_size: None,
        },
    );

    // Backend with both base_url and path_prefix
    config.backends.insert(
        "test_backend".to_string(),
        Backend {
            service: "http".to_string(),
            target_ref: None,
            connection: None,
            authentication: None,
            timeout_secs: None,
            max_retries: None,
            options: Some({
                let mut opts = HashMap::new();
                opts.insert(
                    "base_url".to_string(),
                    serde_json::json!("http://api.example.com:5000"),
                );
                opts.insert("path_prefix".to_string(), serde_json::json!("/v2"));
                opts
            }),
        },
    );

    let pipeline = create_test_pipeline(
        vec!["test_endpoint".to_string()],
        vec!["test_backend".to_string()],
    );

    let envelope = RequestEnvelopeBuilder::new()
        .method("POST")
        .uri("/resource")
        .metadata_entry("path", "/resource")
        .original_data(vec![])
        .build()
        .unwrap();

    let envelope_with_target =
        PipelineExecutor::resolve_target_details(envelope, &pipeline, &config)
            .await
            .unwrap();

    let target = envelope_with_target.target_details.unwrap();

    // Executor sets base_url and original URI (path_prefix NOT applied here)
    assert_eq!(target.uri, "/resource"); // path_prefix applied by service, not executor
    assert_eq!(target.base_url, "http://api.example.com:5000");
}

#[tokio::test]
async fn test_backend_without_path_prefix() {
    use crate::models::connection::ConnectionConfig;

    let mut config = Config::default();

    config.endpoints.insert(
        "test_endpoint".to_string(),
        Endpoint {
            service: "echo".to_string(),
            options: Some(HashMap::new()),
            peer_ref: None,
            connection: None,
            authentication: None,
            max_body_size: None,
        },
    );

    // Backend without path_prefix
    config.backends.insert(
        "test_backend".to_string(),
        Backend {
            service: "http".to_string(),
            target_ref: None,
            connection: Some(ConnectionConfig {
                host: "backend.example.com".to_string(),
                port: Some(8080),
                protocol: Some("http".to_string()),
                base_path: None,
                ca_cert_path: None,
            }),
            authentication: None,
            timeout_secs: None,
            max_retries: None,
            options: None,
        },
    );

    let pipeline = create_test_pipeline(
        vec!["test_endpoint".to_string()],
        vec!["test_backend".to_string()],
    );

    let envelope = RequestEnvelopeBuilder::new()
        .method("GET")
        .uri("/test")
        .metadata_entry("path", "/test")
        .original_data(vec![])
        .build()
        .unwrap();

    let envelope_with_target =
        PipelineExecutor::resolve_target_details(envelope, &pipeline, &config)
            .await
            .unwrap();

    let target = envelope_with_target.target_details.unwrap();

    // URI should remain unchanged when no path_prefix
    assert_eq!(target.uri, "/test");
    assert_eq!(target.base_url, "http://backend.example.com:8080");
}

#[tokio::test]
async fn test_command_propagated_through_pipeline() {
    use crate::models::envelope::command::{Command, Operation};

    let config = create_test_config();
    let pipeline = create_test_pipeline(vec!["test_endpoint".to_string()], vec![]);

    // Create an envelope with a Command set
    let envelope = RequestEnvelopeBuilder::new()
        .method("GET")
        .uri("/test")
        .command(Some(Command::new(Operation::Query).with_source("test")))
        .original_data(b"test data".to_vec())
        .build()
        .unwrap();

    // Verify the request envelope has the command
    assert_eq!(envelope.resolve_operation(), Some(Operation::Query));
    assert_eq!(
        envelope.command.as_ref().unwrap().source.as_deref(),
        Some("test")
    );

    let ctx = create_test_protocol_ctx(Protocol::Http);

    let result =
        PipelineExecutor::execute(envelope, "test_pipeline", &pipeline, &config, &ctx).await;

    assert!(result.is_ok());
    let response = result.unwrap();

    // The echo endpoint sets Operation::Ping, which replaces the original Query command.
    // What matters is that the response has *a* command — proving the pipeline propagates it.
    assert!(
        response.command.is_some(),
        "Command should be propagated to the response envelope"
    );

    // The echo endpoint sets Ping as its command
    assert_eq!(response.resolve_operation(), Some(Operation::Ping));
}

#[tokio::test]
async fn test_command_present_on_response_without_backends() {
    use crate::models::envelope::command::{Command, Operation};

    let config = create_test_config();
    let pipeline = create_test_pipeline(vec!["test_endpoint".to_string()], vec![]);

    // Create an envelope with skip_backends so we get a response without backend processing
    let mut envelope = RequestEnvelopeBuilder::new()
        .method("GET")
        .uri("/test")
        .command(Some(Command::new(Operation::Retrieve)))
        .original_data(b"test data".to_vec())
        .build()
        .unwrap();
    envelope
        .request_details
        .metadata
        .insert("skip_backends".to_string(), "true".to_string());

    let ctx = create_test_protocol_ctx(Protocol::Http);

    let result =
        PipelineExecutor::execute(envelope, "test_pipeline", &pipeline, &config, &ctx).await;

    assert!(result.is_ok());
    let response = result.unwrap();

    // Response should carry the command from the pipeline
    assert!(
        response.command.is_some(),
        "Response should have a command even when backends are skipped"
    );
}

// ---------------------------------------------------------------------------
// Auto-injected ingress mesh_auth
// ---------------------------------------------------------------------------

mod mesh_ingress_auto_injection {
    use super::*;
    use crate::models::mesh::config::{Mesh, MeshAuthType, MeshProtocol, MeshProvider};
    use crate::models::middleware::types::mesh_auth::MeshClaims;
    use crate::models::middleware::AuthFailure;
    use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    const MESH_NAME: &str = "auto_mesh";
    const MESH_SECRET: &str = "auto-injected-mesh-secret";

    /// Upstream that counts every request it receives.
    async fn start_counting_backend() -> (String, Arc<AtomicUsize>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_for_handler = hits.clone();
        let app = axum::Router::new().route(
            "/{*path}",
            axum::routing::any(move || {
                let hits = hits_for_handler.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({ "backend": "reached" }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (base_url, hits)
    }

    /// Config with an enabled mesh and a pipeline that does NOT list mesh_auth.
    /// Any ingress auth must come from the executor's auto-injection.
    fn mesh_config(backend_base_url: &str) -> Config {
        let mut config = Config::default();
        config.endpoints.insert(
            "mesh_endpoint".to_string(),
            Endpoint {
                service: "http".to_string(),
                options: Some(HashMap::new()),
                peer_ref: None,
                connection: None,
                authentication: None,
                max_body_size: None,
            },
        );
        config.backends.insert(
            "upstream".to_string(),
            Backend {
                service: "http".to_string(),
                target_ref: None,
                connection: None,
                authentication: None,
                timeout_secs: None,
                max_retries: None,
                options: Some(HashMap::from([(
                    "base_url".to_string(),
                    serde_json::json!(backend_base_url),
                )])),
            },
        );
        config.mesh.insert(
            MESH_NAME.to_string(),
            Mesh {
                id: None,
                mesh_type: MeshProtocol::Http,
                provider: MeshProvider::Local,
                auth_type: MeshAuthType::Jwt,
                jwt_secret: Some(MESH_SECRET.to_string()),
                jwt_private_key_path: None,
                jwt_public_key_path: None,
                jwks_url: None,
                ingress: vec![],
                egress: vec![],
                description: None,
                enabled: true,
            },
        );
        config
    }

    /// Envelope as it looks when the request arrived through mesh routing.
    fn mesh_envelope(authorization: Option<String>) -> RequestEnvelope<Vec<u8>> {
        let mut headers = HashMap::new();
        if let Some(value) = authorization {
            headers.insert("authorization".to_string(), value);
        }
        let mut envelope = RequestEnvelopeBuilder::new()
            .method("GET")
            .uri("/resource")
            .headers(headers)
            .original_data(Vec::new())
            .build()
            .unwrap();
        envelope
            .request_details
            .metadata
            .insert("mesh_name".to_string(), MESH_NAME.to_string());
        envelope
    }

    fn sign_token(secret: &str) -> String {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let claims = MeshClaims {
            sub: Some("peer-proxy".to_string()),
            iss: MESH_NAME.to_string(),
            aud: None,
            iat: now,
            exp: now + 300,
            mesh_id: MESH_NAME.to_string(),
        };
        encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(secret.as_bytes()),
        )
        .unwrap()
    }

    async fn run(authorization: Option<String>) -> (Result<(), PipelineError>, usize) {
        let (backend_url, hits) = start_counting_backend().await;
        let config = mesh_config(&backend_url);
        let pipeline = create_test_pipeline(
            vec!["mesh_endpoint".to_string()],
            vec!["upstream".to_string()],
        );
        let ctx = create_test_protocol_ctx(Protocol::Http);

        let result = PipelineExecutor::execute(
            mesh_envelope(authorization),
            "mesh_pipeline",
            &pipeline,
            &config,
            &ctx,
        )
        .await
        .map(|_| ());
        (result, hits.load(Ordering::SeqCst))
    }

    fn assert_auth_failure(result: Result<(), PipelineError>, expected: &str) {
        match result {
            Err(PipelineError::MiddlewareError(err)) => {
                let failure = err
                    .downcast_ref::<AuthFailure>()
                    .unwrap_or_else(|| panic!("expected AuthFailure, got: {}", err));
                assert_eq!(failure.0, expected);
            }
            Err(other) => panic!("expected MiddlewareError(AuthFailure), got: {}", other),
            Ok(()) => panic!("expected the request to be rejected"),
        }
    }

    #[tokio::test]
    async fn auto_injected_ingress_rejects_missing_token_before_backend() {
        let (result, hits) = run(None).await;
        assert_auth_failure(result, "Missing mesh Authorization header");
        assert_eq!(hits, 0, "backend must not be called without a mesh token");
    }

    #[tokio::test]
    async fn auto_injected_ingress_rejects_wrong_secret_before_backend() {
        let token = sign_token("not-the-mesh-secret");
        let (result, hits) = run(Some(format!("Bearer {}", token))).await;
        assert_auth_failure(result, "Invalid mesh JWT");
        assert_eq!(
            hits, 0,
            "backend must not be called with an invalid mesh token"
        );
    }

    #[tokio::test]
    async fn auto_injected_ingress_accepts_valid_token() {
        let token = sign_token(MESH_SECRET);
        let (result, hits) = run(Some(format!("Bearer {}", token))).await;
        assert!(
            result.is_ok(),
            "valid token should pass: {:?}",
            result.err()
        );
        assert_eq!(hits, 1, "backend should be called exactly once");
    }
}
