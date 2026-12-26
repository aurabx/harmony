use crate::config::config::Config;
use crate::models::envelope::envelope::{RequestEnvelope, ResponseEnvelope, TargetDetails};
use crate::models::mesh::config::Mesh;
use crate::models::middleware::chain::MiddlewareChain;
use crate::models::middleware::middleware::{build_middleware_instances_for_pipeline, Middleware};
use crate::models::middleware::types::mesh_auth::MeshAuthMiddleware;
use crate::models::pipelines::config::Pipeline;
use crate::models::protocol::ProtocolCtx;
use crate::models::services::streaming::{ResponseStream, StreamingBackend};
use crate::utils::Error;
use futures_util::StreamExt;
use std::collections::HashMap;

/// Error type for pipeline execution
#[derive(Debug)]
pub enum PipelineError {
    ServiceError(String),
    MiddlewareError(Box<dyn std::error::Error + Send + Sync>),
    BackendError(String),
    ConfigError(String),
}

impl std::fmt::Display for PipelineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PipelineError::ServiceError(msg) => write!(f, "Service error: {}", msg),
            PipelineError::MiddlewareError(err) => write!(f, "Middleware error: {}", err),
            PipelineError::BackendError(msg) => write!(f, "Backend error: {}", msg),
            PipelineError::ConfigError(msg) => write!(f, "Config error: {}", msg),
        }
    }
}

impl std::error::Error for PipelineError {}

/// Wraps an error from a backend call as a `PipelineError`.
///
/// A backend that refuses a request by its own configuration raises
/// `AccessDenied`, for example a DICOM backend whose `allowed_operations`
/// does not list the requested operation. That error stays typed, so the
/// HTTP adapter answers 403 and a DIMSE study run does not retry it. Any
/// other error goes to `other`, which builds the `BackendError`.
fn backend_call_error(error: Error, other: impl FnOnce(Error) -> PipelineError) -> PipelineError {
    if error
        .downcast_ref::<crate::models::middleware::AccessDenied>()
        .is_some()
    {
        PipelineError::MiddlewareError(error)
    } else {
        other(error)
    }
}

/// A request body that the request-side middleware chain wrote to
/// `original_data` in place of the bytes the endpoint received.
#[derive(Debug, PartialEq)]
enum RequestBodyRewrite {
    Empty,
    Json(Vec<u8>),
    Binary(Vec<u8>),
}

impl RequestBodyRewrite {
    fn into_bytes(self) -> Vec<u8> {
        match self {
            RequestBodyRewrite::Empty => Vec::new(),
            RequestBodyRewrite::Json(bytes) | RequestBodyRewrite::Binary(bytes) => bytes,
        }
    }
}

/// True for `application/json` and any `+json` structured-syntax media type.
fn is_json_media_type(content_type: &str) -> bool {
    let media_type = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    media_type == "application/json" || media_type.ends_with("+json")
}

impl From<String> for PipelineError {
    fn from(msg: String) -> Self {
        PipelineError::ServiceError(msg)
    }
}

impl From<&str> for PipelineError {
    fn from(msg: &str) -> Self {
        PipelineError::ServiceError(msg.to_string())
    }
}

/// Protocol-agnostic pipeline executor
///
/// This is the single source of truth for all request processing,
/// regardless of protocol (HTTP, DIMSE, HL7, etc.)
pub struct PipelineExecutor;

impl PipelineExecutor {
    /// Check if the pipeline uses a streaming backend
    ///
    /// Returns true if the first backend in the pipeline is a streaming backend.
    /// Streaming backends include: dicom_scu_streaming, http_streaming_backend
    pub fn is_streaming_pipeline(pipeline: &Pipeline, config: &Config) -> bool {
        if let Some(backend_name) = pipeline.backends.first() {
            if let Some(backend) = config.backends.get(backend_name) {
                matches!(
                    backend.service.to_lowercase().as_str(),
                    "dicom_scu_streaming" | "http_streaming_backend"
                )
            } else {
                false
            }
        } else {
            false
        }
    }

    /// Execute a request through the complete pipeline
    ///
    /// # Flow
    /// 1. Endpoint service preprocessing
    /// 2. Resolve target_details from backend config
    /// 3. Incoming middleware chain (left)
    /// 4. Backend invocation
    /// 5. Outgoing middleware chain (right)
    /// 6. Endpoint service post-processing (protocol-aware)
    /// 7. Return ResponseEnvelope
    ///
    /// # Arguments
    /// * `envelope` - The request envelope to process
    /// * `pipeline_name` - The pipeline key/name in the config
    /// * `pipeline` - Pipeline configuration (endpoints, backends, middleware)
    /// * `config` - Full application configuration
    /// * `ctx` - Protocol context for protocol-specific metadata
    ///
    /// # Returns
    /// ResponseEnvelope on success, PipelineError on failure
    #[tracing::instrument(skip(envelope, pipeline_name, pipeline, config, ctx), fields(
        protocol = ?ctx.protocol,
        pipeline = pipeline_name
    ))]
    pub async fn execute(
        envelope: RequestEnvelope<Vec<u8>>,
        pipeline_name: &str,
        pipeline: &Pipeline,
        config: &Config,
        ctx: &ProtocolCtx,
    ) -> Result<ResponseEnvelope<Vec<u8>>, PipelineError> {
        tracing::info!(
            "Executing pipeline '{}' for protocol: {:?}",
            pipeline_name,
            ctx.protocol
        );

        // 1. Endpoint service preprocessing
        let envelope = Self::process_endpoint_incoming(envelope, pipeline, config).await?;

        // 2. Resolve target_details from backend config (so middleware has access)
        let envelope = Self::resolve_target_details(envelope, pipeline, config).await?;

        // 3. Incoming middleware chain (left)
        let envelope =
            Self::process_incoming_middleware(envelope, pipeline_name, pipeline, config).await?;

        // 4. Backend invocation
        let response = Self::process_backends(envelope, pipeline, config).await?;

        // 5. Outgoing middleware chain (right)
        let mut response = Self::process_outgoing_middleware(response, pipeline, config).await?;

        // 6. Endpoint service post-processing (protocol-aware)
        Self::process_endpoint_outgoing(&mut response, pipeline, config, ctx).await?;

        tracing::info!("Pipeline execution completed successfully");
        Ok(response)
    }

    /// Execute a request through the pipeline with streaming backend support
    ///
    /// This method is similar to `execute()` but supports backends that yield
    /// streams of ResponseEnvelopes. Each envelope in the stream is processed
    /// independently through the middleware chain.
    ///
    /// # Flow
    /// 1. Endpoint service preprocessing (same as non-streaming)
    /// 2. Incoming middleware chain (same as non-streaming)
    /// 3. Backend streaming invocation (yields stream of ResponseEnvelopes)
    /// 4. For each ResponseEnvelope in stream:
    ///    - Apply outgoing middleware chain
    ///    - Apply endpoint post-processing
    /// 5. Return stream of processed ResponseEnvelopes
    ///
    /// # Arguments
    /// * `envelope` - The request envelope to process
    /// * `pipeline_name` - The pipeline key/name in the config
    /// * `pipeline` - Pipeline configuration (endpoints, backends, middleware)
    /// * `config` - Full application configuration
    /// * `ctx` - Protocol context for protocol-specific metadata
    ///
    /// # Returns
    /// Stream of ResponseEnvelopes on success, PipelineError on failure
    ///
    /// # Example
    /// ```ignore
    /// let mut stream = PipelineExecutor::execute_streaming(envelope, pipeline_name, pipeline, config, ctx).await?;
    ///
    /// while let Some(result) = stream.next().await {
    ///     match result {
    ///         Ok(response_envelope) => {
    ///             // Process individual envelope (e.g., send to client)
    ///         }
    ///         Err(e) => {
    ///             // Handle error
    ///         }
    ///     }
    /// }
    /// ```
    #[tracing::instrument(skip(envelope, pipeline_name, pipeline, config, ctx), fields(
        protocol = ?ctx.protocol,
        pipeline = pipeline_name
    ))]
    pub async fn execute_streaming(
        envelope: RequestEnvelope<Vec<u8>>,
        pipeline_name: &str,
        pipeline: &Pipeline,
        config: &Config,
        ctx: &ProtocolCtx,
    ) -> Result<ResponseStream, PipelineError> {
        tracing::info!(
            "Executing streaming pipeline '{}' for protocol: {:?}",
            pipeline_name,
            ctx.protocol
        );

        // 1. Endpoint service preprocessing (same as non-streaming)
        let envelope = Self::process_endpoint_incoming(envelope, pipeline, config).await?;

        // 2. Incoming middleware chain (same as non-streaming)
        let envelope =
            Self::process_incoming_middleware(envelope, pipeline_name, pipeline, config).await?;

        // 3. Get streaming backend and invoke it
        let backend_name = pipeline
            .backends
            .first()
            .ok_or_else(|| PipelineError::ConfigError("No backends in pipeline".to_string()))?;

        let backend = config.backends.get(backend_name).ok_or_else(|| {
            PipelineError::ConfigError(format!("Backend '{}' not found", backend_name))
        })?;

        // 4. Get response stream from backend
        // We create the backend instance directly to access StreamingBackend trait
        let response_stream = match backend.service.to_lowercase().as_str() {
            "dicom_scu_streaming" => {
                // Create a DicomScuStreamingBackend instance
                let streaming_backend =
                    crate::models::services::types::dicom_scu_streaming::DicomScuStreamingBackend {
                        local_aet: None,
                        aet: None,
                        host: None,
                        port: None,
                        use_tls: None,
                    };

                streaming_backend
                    .backend_outgoing_stream(
                        envelope,
                        backend.options.as_ref().unwrap_or(&HashMap::new()),
                    )
                    .await
                    .map_err(|e| {
                        backend_call_error(e, |e| {
                            PipelineError::BackendError(format!("Streaming backend failed: {}", e))
                        })
                    })?
            }
            "http_streaming_backend" => {
                // Create an HttpStreamingBackend instance
                let streaming_backend =
                    crate::models::services::types::http_streaming_backend::HttpStreamingBackend {
                        base_url: None,
                        format: None,
                        chunk_timeout_secs: None,
                        max_chunk_size: None,
                    };

                streaming_backend
                    .backend_outgoing_stream(
                        envelope,
                        backend.options.as_ref().unwrap_or(&HashMap::new()),
                    )
                    .await
                    .map_err(|e| {
                        backend_call_error(e, |e| {
                            PipelineError::BackendError(format!("Streaming backend failed: {}", e))
                        })
                    })?
            }
            _ => {
                return Err(PipelineError::BackendError(format!(
                    "Backend '{}' (service type: '{}') does not support streaming",
                    backend_name, backend.service
                )));
            }
        };

        // 5. Process each response through outgoing middleware and endpoint processing
        // We need to clone these for the async move closure
        let pipeline_clone = pipeline.clone();
        let config_clone = config.clone();
        let ctx_clone = ctx.clone();

        let processed_stream = response_stream.then(move |result| {
            let pipeline = pipeline_clone.clone();
            let config = config_clone.clone();
            let ctx = ctx_clone.clone();

            async move {
                match result {
                    Ok(response_envelope) => {
                        // Apply outgoing middleware
                        let mut processed = Self::process_outgoing_middleware(
                            response_envelope,
                            &pipeline,
                            &config,
                        )
                        .await
                        .map_err(|e| Error::from(e.to_string()))?;

                        // Apply endpoint post-processing
                        Self::process_endpoint_outgoing(&mut processed, &pipeline, &config, &ctx)
                            .await
                            .map_err(|e| Error::from(e.to_string()))?;

                        Ok(processed)
                    }
                    Err(e) => Err(e),
                }
            }
        });

        tracing::info!("Streaming pipeline setup completed");
        Ok(Box::pin(processed_stream))
    }

    /// Resolve target_details from backend configuration
    ///
    /// Creates TargetDetails by:
    /// 1. Starting with request_details as the base (method, uri, headers, etc.)
    /// 2. Overlaying any target configuration from the backend (base_url, base_path, etc.)
    ///
    /// This ensures middleware always has complete target info to work with.
    #[cfg_attr(test, allow(dead_code))]
    pub(crate) async fn resolve_target_details(
        mut envelope: RequestEnvelope<Vec<u8>>,
        pipeline: &Pipeline,
        config: &Config,
    ) -> Result<RequestEnvelope<Vec<u8>>, PipelineError> {
        // Skip if target_details already set (e.g., by endpoint)
        if envelope.target_details.is_some() {
            return Ok(envelope);
        }

        // Start with request_details as the base
        let path = crate::models::services::path_utils::extract_path(&envelope);
        let mut target = TargetDetails {
            base_url: String::new(),
            method: envelope.request_details.method.clone(),
            uri: path,
            headers: envelope.request_details.headers.clone(),
            cookies: envelope.request_details.cookies.clone(),
            query_params: envelope.request_details.query_params.clone(),
            metadata: envelope.request_details.metadata.clone(),
        };

        // Get first backend from pipeline to overlay target config
        let backend_name = match pipeline.backends.first() {
            Some(name) => name,
            None => {
                // No backends - use request-based target_details
                envelope.target_details = Some(target);
                return Ok(envelope);
            }
        };

        let backend = match config.backends.get(backend_name) {
            Some(b) => b,
            None => {
                // Backend not found - use request-based target_details
                envelope.target_details = Some(target);
                return Ok(envelope);
            }
        };

        // Overlay backend's connection config (resolved from target_ref if present)
        if let Some(conn) = &backend.connection {
            target.base_url = conn.to_base_url();

            // Add protocol to metadata if available
            if let Some(protocol) = &conn.protocol {
                target
                    .metadata
                    .insert("protocol".to_string(), protocol.clone());
            }
        } else if let Some(base_url) = backend
            .options
            .as_ref()
            .and_then(|opts| opts.get("base_url"))
            .and_then(|v| v.as_str())
        {
            // Fallback to base_url in options (legacy configuration)
            target.base_url = base_url.to_string();
        }

        // Note: path_prefix is a service-specific option and should be handled
        // by individual service implementations in their backend_outgoing_request() method,
        // not here in the executor. Each service knows best how to apply its own path prefix.

        // Add reliability settings to metadata
        if let Some(timeout) = backend.timeout_secs {
            target
                .metadata
                .insert("timeout_secs".to_string(), timeout.to_string());
        }
        if let Some(retries) = backend.max_retries {
            target
                .metadata
                .insert("max_retries".to_string(), retries.to_string());
        }

        tracing::debug!(
            "Resolved target_details from backend '{}': base_url='{}', method='{}', uri='{}'",
            backend_name,
            target.base_url,
            target.method,
            target.uri
        );

        envelope.target_details = Some(target);
        Ok(envelope)
    }

    /// Process endpoint incoming request
    async fn process_endpoint_incoming(
        envelope: RequestEnvelope<Vec<u8>>,
        pipeline: &Pipeline,
        config: &Config,
    ) -> Result<RequestEnvelope<Vec<u8>>, PipelineError> {
        // Get first endpoint from pipeline
        let endpoint_name = pipeline
            .endpoints
            .first()
            .ok_or_else(|| PipelineError::ConfigError("No endpoints in pipeline".to_string()))?;

        let endpoint = config.endpoints.get(endpoint_name).ok_or_else(|| {
            PipelineError::ConfigError(format!("Endpoint '{}' not found", endpoint_name))
        })?;

        let service = endpoint.resolve_service().map_err(|e| {
            PipelineError::ServiceError(format!("Failed to resolve service: {}", e))
        })?;

        let empty_options = HashMap::new();
        let options = endpoint.options.as_ref().unwrap_or(&empty_options);

        service
            .endpoint_incoming_request(envelope, options)
            .await
            .map_err(|e| PipelineError::ServiceError(format!("Endpoint incoming failed: {}", e)))
    }

    /// Process incoming middleware chain
    ///
    /// Automatically injects MeshAuth middleware when in a mesh context:
    /// - For ingress: MeshAuth validation is prepended (first middleware)
    /// - For egress: MeshAuth JWT generation is appended (last middleware, before backend)
    async fn process_incoming_middleware(
        mut envelope: RequestEnvelope<Vec<u8>>,
        pipeline_name: &str,
        pipeline: &Pipeline,
        config: &Config,
    ) -> Result<RequestEnvelope<Vec<u8>>, PipelineError> {
        let left_chain = pipeline.middleware.left_chain();
        tracing::debug!(
            "Pipeline '{}' middleware config: {:?}",
            pipeline.description,
            pipeline.middleware
        );
        tracing::debug!(
            "Processing incoming middleware for {} middlewares: {:?}",
            left_chain.len(),
            left_chain
        );

        // Middleware gets a copy of the in-process values, so it can read the
        // endpoint's local file. The backend gets this copy instead of what
        // the chain returns, so middleware cannot point it at another file.
        let in_process = std::mem::take(&mut envelope.in_process);

        // Convert to JSON envelope for middleware processing. `json_value` is
        // also kept as the baseline that tells us whether any middleware
        // replaced `original_data` (see `request_body_rewrite`).
        let json_value = envelope.normalized_data.take().unwrap_or_else(|| {
            serde_json::from_slice(&envelope.original_data).unwrap_or(serde_json::Value::Null)
        });

        let mut json_envelope = RequestEnvelope::builder()
            .method(envelope.request_details.method.clone())
            .uri(envelope.request_details.uri.clone())
            .headers(envelope.request_details.headers.clone())
            .cookies(envelope.request_details.cookies.clone())
            .query_params(envelope.request_details.query_params.clone())
            .cache_status(envelope.request_details.cache_status.clone())
            .metadata(envelope.request_details.metadata.clone())
            .backend_request_details(envelope.backend_request_details.clone())
            .target_details(envelope.target_details.clone())
            .command(envelope.command.clone())
            .original_data(json_value.clone())
            .normalized_data(Some(json_value.clone()))
            .normalized_snapshot(envelope.normalized_snapshot.clone())
            .build()
            .expect("Failed to build json_envelope");
        json_envelope.in_process = in_process.clone();

        // Build middleware instances from pipeline config
        let mut middleware_instances: Vec<Box<dyn Middleware>> =
            build_middleware_instances_for_pipeline(&left_chain, config).map_err(|err| {
                PipelineError::MiddlewareError(Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    err,
                )))
            })?;

        // Auto-inject MeshAuth middleware based on mesh context
        Self::inject_mesh_auth_middleware(
            &mut middleware_instances,
            &envelope,
            pipeline_name,
            pipeline,
            config,
        )?;

        let middleware_chain = MiddlewareChain::new(middleware_instances);

        // Process through middleware chain
        let mut processed_json_envelope = middleware_chain
            .left(json_envelope)
            .await
            .map_err(PipelineError::MiddlewareError)?;

        // A middleware that replaced `original_data` produced the new request
        // body. Otherwise the received bytes go to the backend untouched.
        let written_body = std::mem::take(&mut processed_json_envelope.original_data);
        let mut in_process = in_process;
        let body = match Self::request_body_rewrite(&json_value, written_body)? {
            None => envelope.original_data,
            Some(rewrite) => {
                // The endpoint's file holds the instance as received, and the
                // study folder holds the study's package. After a rewrite the
                // backend must use the new body instead of either.
                in_process.local_instance = None;
                in_process.local_study = None;
                Self::align_body_headers(
                    &mut processed_json_envelope.request_details.headers,
                    &rewrite,
                );
                if let Some(target) = processed_json_envelope.target_details.as_mut() {
                    Self::align_body_headers(&mut target.headers, &rewrite);
                }
                rewrite.into_bytes()
            }
        };

        // Convert back to Vec<u8> envelope
        let mut processed_envelope = RequestEnvelope::builder()
            .method(processed_json_envelope.request_details.method)
            .uri(processed_json_envelope.request_details.uri)
            .headers(processed_json_envelope.request_details.headers)
            .cookies(processed_json_envelope.request_details.cookies)
            .query_params(processed_json_envelope.request_details.query_params)
            .cache_status(processed_json_envelope.request_details.cache_status)
            .metadata(processed_json_envelope.request_details.metadata)
            .backend_request_details(processed_json_envelope.backend_request_details)
            .target_details(processed_json_envelope.target_details)
            .command(processed_json_envelope.command)
            .original_data(body)
            .normalized_data(processed_json_envelope.normalized_data)
            .normalized_snapshot(processed_json_envelope.normalized_snapshot)
            .build()
            .expect("Failed to build processed_envelope");
        processed_envelope.in_process = in_process;

        Ok(processed_envelope)
    }

    /// Decide what request body the middleware chain asked for.
    ///
    /// Middleware opt in to replacing the body by writing `original_data`.
    /// `baseline` is the value the chain started with, so an unchanged
    /// `written` value means no middleware replaced the body and `None` is
    /// returned: the received bytes must then pass through unchanged.
    ///
    /// A replaced body maps to bytes as follows:
    /// - `null` is an empty body (for example a DIMSE query turned into a GET).
    /// - An object with a string `body_b64` is a binary body in base64. This
    ///   matches the convention `ResponseEnvelope::to_bytes` uses.
    /// - Any other value is serialised as JSON.
    fn request_body_rewrite(
        baseline: &serde_json::Value,
        written: serde_json::Value,
    ) -> Result<Option<RequestBodyRewrite>, PipelineError> {
        if &written == baseline {
            return Ok(None);
        }
        if written.is_null() {
            return Ok(Some(RequestBodyRewrite::Empty));
        }
        if let Some(b64) = written.get("body_b64").and_then(|v| v.as_str()) {
            use base64::Engine;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| {
                    PipelineError::MiddlewareError(Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "Middleware set original_data.body_b64 to invalid base64: {}",
                            e
                        ),
                    )))
                })?;
            return Ok(Some(RequestBodyRewrite::Binary(bytes)));
        }
        let bytes = serde_json::to_vec(&written).map_err(|e| {
            PipelineError::MiddlewareError(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Failed to serialise middleware request body as JSON: {}", e),
            )))
        })?;
        Ok(Some(RequestBodyRewrite::Json(bytes)))
    }

    /// Make body-describing headers match a body that middleware replaced.
    ///
    /// The received Content-Length and Content-Encoding describe the old bytes,
    /// so they are removed. A JSON body gets `application/json` unless the
    /// headers already name a JSON media type (such as `application/fhir+json`).
    /// A binary body keeps whatever Content-Type the middleware set.
    fn align_body_headers(headers: &mut HashMap<String, String>, rewrite: &RequestBodyRewrite) {
        headers.retain(|name, _| {
            !name.eq_ignore_ascii_case("content-length")
                && !name.eq_ignore_ascii_case("content-encoding")
        });

        if let RequestBodyRewrite::Json(_) = rewrite {
            let already_json = headers.iter().any(|(name, value)| {
                name.eq_ignore_ascii_case("content-type") && is_json_media_type(value)
            });
            if !already_json {
                headers.retain(|name, _| !name.eq_ignore_ascii_case("content-type"));
                headers.insert("content-type".to_string(), "application/json".to_string());
            }
        }
    }

    /// Inject MeshAuth middleware based on mesh context
    ///
    /// - Ingress: If request came through mesh routing (has mesh_name in metadata),
    ///   prepend MeshAuth validation middleware
    /// - Egress: If pipeline's backend is part of a mesh egress,
    ///   append MeshAuth JWT generation middleware
    fn inject_mesh_auth_middleware(
        middleware_instances: &mut Vec<Box<dyn Middleware>>,
        envelope: &RequestEnvelope<Vec<u8>>,
        pipeline_name: &str,
        pipeline: &Pipeline,
        config: &Config,
    ) -> Result<(), PipelineError> {
        // Check for ingress context (request came from another mesh member)
        if let Some(mesh_name) = envelope.request_details.metadata.get("mesh_name") {
            if let Some(mesh) = config.mesh.get(mesh_name) {
                if mesh.enabled {
                    tracing::debug!(
                        "Injecting MeshAuth ingress middleware for mesh '{}'",
                        mesh_name
                    );

                    let ingress_mw = Self::create_mesh_auth_ingress(mesh_name, mesh)?;
                    // Prepend for ingress - validate JWT first
                    middleware_instances.insert(0, Box::new(ingress_mw));
                }
            }
        }

        // Check for egress context: if destination URL matches an ingress in a mesh
        // that also contains the current pipeline's egress, inject auth
        tracing::debug!(
            "Checking egress context for pipeline '{}' with backends: {:?}",
            pipeline_name,
            pipeline.backends
        );
        if let Some(backend_name) = pipeline.backends.first() {
            if let Some(backend) = config.backends.get(backend_name) {
                // Get destination URL from backend connection or options.base_url
                let destination_url = backend
                    .connection
                    .as_ref()
                    .map(|c| c.to_base_url())
                    .or_else(|| {
                        backend
                            .options
                            .as_ref()
                            .and_then(|opts| opts.get("base_url"))
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string())
                    });

                tracing::debug!(
                    "Backend '{}' destination URL: {:?}",
                    backend_name,
                    destination_url
                );

                if let Some(ref dest_url) = destination_url {
                    let mesh_match =
                        Self::find_mesh_for_egress(pipeline_name, pipeline, dest_url, config);

                    // Check if any egress for this pipeline has mode=mesh
                    let egress_requires_mesh =
                        Self::pipeline_egress_requires_mesh(pipeline_name, config);

                    if let Some((mesh_name, mesh)) = mesh_match {
                        if mesh.enabled {
                            tracing::debug!(
                                "Injecting MeshAuth egress middleware for mesh '{}' (destination '{}')",
                                mesh_name,
                                dest_url
                            );

                            let egress_mw = Self::create_mesh_auth_egress(&mesh_name, mesh)?;
                            // Append for egress - generate JWT last (before backend)
                            middleware_instances.push(Box::new(egress_mw));
                        }
                    } else if egress_requires_mesh {
                        // Egress mode=mesh but no mesh matched - reject the request
                        tracing::warn!(
                            "Egress rejected: pipeline '{}' egress requires mesh auth but destination '{}' doesn't match any mesh",
                            pipeline.description,
                            dest_url
                        );
                        return Err(PipelineError::ConfigError(
                            "Egress requires mesh authentication but destination does not match any mesh".to_string()
                        ));
                    }
                }
            }
        }

        Ok(())
    }

    /// Check if any egress for this pipeline has mode=mesh
    fn pipeline_egress_requires_mesh(pipeline_name: &str, config: &Config) -> bool {
        use crate::models::mesh::config::IngressEgressMode;

        for egress in config.egress.values() {
            if egress.pipeline == pipeline_name
                && egress.enabled
                && egress.mode == IngressEgressMode::Mesh
            {
                return true;
            }
        }
        false
    }

    /// Find mesh configuration for an egress based on destination URL matching.
    ///
    /// For auth to be added, BOTH conditions must be met:
    /// a) The current pipeline has an egress defined in the mesh
    /// b) The destination URL matches an ingress/remote_ingress URL pattern in that same mesh
    fn find_mesh_for_egress<'a>(
        pipeline_name: &str,
        pipeline: &Pipeline,
        destination_url: &str,
        config: &'a Config,
    ) -> Option<(String, &'a Mesh)> {
        // Parse destination URL for matching
        let dest_parsed = url::Url::parse(destination_url).ok()?;
        let dest_scheme = dest_parsed.scheme();
        let dest_host = dest_parsed.host_str()?;
        let dest_port = dest_parsed.port();
        let dest_path = dest_parsed.path();

        // Get the first backend name from pipeline for fallback matching
        let first_backend = pipeline.backends.first();

        tracing::debug!(
            "find_mesh_for_egress: checking {} meshes, {} egresses, {} remote_ingresses",
            config.mesh.len(),
            config.egress.len(),
            config.remote_ingress.len()
        );

        // Check each mesh
        for (mesh_name, mesh) in &config.mesh {
            tracing::debug!(
                "Checking mesh '{}': enabled={}, ingress={:?}, egress={:?}",
                mesh_name,
                mesh.enabled,
                mesh.ingress,
                mesh.egress
            );
            if !mesh.enabled {
                continue;
            }

            // a) Check if this mesh has an egress for the current pipeline
            let has_pipeline_egress = mesh.egress.iter().any(|egress_name| {
                let egress_opt = config.egress.get(egress_name);
                tracing::debug!(
                    "  Checking egress '{}': found={}, value={:?}",
                    egress_name,
                    egress_opt.is_some(),
                    egress_opt.map(|e| (&e.pipeline, e.enabled, &e.backend))
                );
                egress_opt.map_or(false, |egress| {
                    // Must match pipeline name first
                    if egress.pipeline != pipeline_name || !egress.enabled {
                        tracing::debug!(
                            "    Egress '{}' pipeline mismatch: egress.pipeline='{}' != pipeline_name='{}' or disabled",
                            egress_name,
                            egress.pipeline,
                            pipeline_name
                        );
                        return false;
                    }
                    // Then check backend: if specified must match, otherwise first backend
                    if let Some(ref egress_backend) = egress.backend {
                        let matches = pipeline.backends.contains(egress_backend);
                        tracing::debug!(
                            "    Egress '{}' backend check: egress_backend='{}' in pipeline.backends={:?} = {}",
                            egress_name,
                            egress_backend,
                            pipeline.backends,
                            matches
                        );
                        matches
                    } else {
                        // No backend specified - matches if pipeline has any backends
                        let matches = first_backend.is_some();
                        tracing::debug!(
                            "    Egress '{}' has no backend specified, pipeline has backends: {}",
                            egress_name,
                            matches
                        );
                        matches
                    }
                })
            });

            if !has_pipeline_egress {
                tracing::debug!(
                    "  Mesh '{}' has no matching pipeline egress, skipping",
                    mesh_name
                );
                continue;
            }

            // b) Check if destination URL matches any ingress in this mesh
            for ingress_name in &mesh.ingress {
                // First check local ingress definitions
                if let Some(ingress) = config.ingress.get(ingress_name) {
                    if !ingress.enabled {
                        continue;
                    }

                    for url_str in &ingress.urls {
                        if Self::url_matches_pattern(
                            dest_scheme,
                            dest_host,
                            dest_port,
                            dest_path,
                            url_str,
                        ) {
                            tracing::debug!(
                                "Egress destination '{}' matches local ingress '{}' in mesh '{}'",
                                destination_url,
                                ingress_name,
                                mesh_name
                            );
                            return Some((mesh_name.clone(), mesh));
                        }
                    }
                }

                // Then check remote ingress definitions
                if let Some(remote_ingress) = config.remote_ingress.get(ingress_name) {
                    for url_str in &remote_ingress.urls {
                        if Self::url_matches_pattern(
                            dest_scheme,
                            dest_host,
                            dest_port,
                            dest_path,
                            url_str,
                        ) {
                            tracing::debug!(
                                "Egress destination '{}' matches remote ingress '{}' in mesh '{}'",
                                destination_url,
                                ingress_name,
                                mesh_name
                            );
                            return Some((mesh_name.clone(), mesh));
                        }
                    }
                }
            }
        }

        None
    }

    /// Check if a URL matches an ingress URL pattern.
    fn url_matches_pattern(
        scheme: &str,
        host: &str,
        port: Option<u16>,
        path: &str,
        pattern_url: &str,
    ) -> bool {
        let pattern = match url::Url::parse(pattern_url) {
            Ok(p) => p,
            Err(_) => return false,
        };

        // Scheme must match
        if pattern.scheme() != scheme {
            return false;
        }

        // Host must match
        if pattern.host_str() != Some(host) {
            return false;
        }

        // Port must match if specified in pattern
        if let Some(pattern_port) = pattern.port() {
            if port != Some(pattern_port) {
                return false;
            }
        }

        // Path must start with pattern's path (prefix match)
        path.starts_with(pattern.path())
    }

    /// Create MeshAuth middleware for ingress (JWT validation)
    fn create_mesh_auth_ingress(
        mesh_name: &str,
        mesh: &Mesh,
    ) -> Result<MeshAuthMiddleware, PipelineError> {
        MeshAuthMiddleware::for_ingress(
            mesh_name.to_string(),
            mesh.id.clone(),
            mesh.provider.clone(),
            mesh.jwt_secret.clone(),
            mesh.jwt_public_key_path.clone(),
            mesh.jwks_url.clone(),
        )
        .map_err(|e| {
            PipelineError::ConfigError(format!(
                "Failed to create MeshAuth ingress middleware for mesh '{}': {}",
                mesh_name, e
            ))
        })
    }

    /// Create MeshAuth middleware for egress (JWT generation)
    ///
    /// Note: destination_url is not passed here because it's extracted from the envelope
    /// at runtime in the middleware's left() method.
    fn create_mesh_auth_egress(
        mesh_name: &str,
        mesh: &Mesh,
    ) -> Result<MeshAuthMiddleware, PipelineError> {
        MeshAuthMiddleware::for_egress(
            mesh_name.to_string(),
            mesh.id.clone(),
            mesh.provider.clone(),
            mesh.jwt_secret.clone(),
            mesh.jwt_private_key_path.clone(),
            None, // destination_url is extracted at runtime from envelope
        )
        .map_err(|e| {
            PipelineError::ConfigError(format!(
                "Failed to create MeshAuth egress middleware for mesh '{}': {}",
                mesh_name, e
            ))
        })
    }

    /// Process through backends
    async fn process_backends(
        envelope: RequestEnvelope<Vec<u8>>,
        pipeline: &Pipeline,
        config: &Config,
    ) -> Result<ResponseEnvelope<Vec<u8>>, PipelineError> {
        tracing::debug!("Processing through {} backends", pipeline.backends.len());

        // Check if endpoint requested to skip backends
        let skip_backends = envelope
            .request_details
            .metadata
            .get("skip_backends")
            .map(|v| v == "true")
            .unwrap_or(false);

        if skip_backends {
            tracing::info!("Skipping backends - building response from request envelope");
            // When backends are skipped, build response directly from the request envelope
            // Middleware/endpoint should have prepared normalized_data with the response

            // Try to extract status code from normalized_data.response.status
            let (status_code, body) = if let Some(ref normalized) = envelope.normalized_data {
                let status = normalized
                    .get("response")
                    .and_then(|r| r.get("status"))
                    .and_then(|s| s.as_u64())
                    .map(|s| s as u16)
                    .unwrap_or(200);

                // Try to extract body from normalized_data.response.body
                let body = normalized
                    .get("response")
                    .and_then(|r| r.get("body"))
                    .map(|b| {
                        if b.is_string() {
                            b.as_str().unwrap_or("").as_bytes().to_vec()
                        } else {
                            serde_json::to_vec(b).unwrap_or_default()
                        }
                    })
                    .unwrap_or_else(|| serde_json::to_vec(normalized).unwrap_or_default());

                (status, body)
            } else {
                (200, Vec::new())
            };

            let mut response = ResponseEnvelope::from_backend_with_command(
                envelope.request_details.clone(),
                status_code,
                HashMap::new(),
                body,
                None,
                envelope.command.clone(),
            );

            // Preserve normalized_data for outgoing middleware
            response.normalized_data = envelope.normalized_data;

            return Ok(response);
        }

        // If no backends configured, return empty response
        if pipeline.backends.is_empty() {
            tracing::info!("No backends configured - returning empty response");
            return Ok(ResponseEnvelope::from_backend_with_command(
                envelope.request_details.clone(),
                200,
                HashMap::new(),
                Vec::new(),
                None,
                envelope.command.clone(),
            ));
        }

        // Process first backend (most configs have one backend per pipeline)
        if let Some(backend_name) = pipeline.backends.first() {
            if let Some(backend) = config.backends.get(backend_name) {
                let service = backend.resolve_service().map_err(|e| {
                    PipelineError::BackendError(format!("Failed to resolve backend service: {}", e))
                })?;

                let response = service
                    .backend_outgoing_request(
                        envelope,
                        backend.options.as_ref().unwrap_or(&HashMap::new()),
                    )
                    .await
                    .map_err(|e| {
                        backend_call_error(e, |e| {
                            PipelineError::BackendError(format!("Backend request failed: {:?}", e))
                        })
                    })?;

                return Ok(response);
            } else {
                tracing::warn!("Backend '{}' not found in config", backend_name);
            }
        }

        // Backend referenced but not found - return 502
        Ok(ResponseEnvelope::from_backend_with_command(
            envelope.request_details.clone(),
            502,
            HashMap::from([("content-type".to_string(), "text/plain".to_string())]),
            b"Backend not found in configuration".to_vec(),
            None,
            envelope.command.clone(),
        ))
    }

    /// Process outgoing middleware chain
    async fn process_outgoing_middleware(
        envelope: ResponseEnvelope<Vec<u8>>,
        pipeline: &Pipeline,
        config: &Config,
    ) -> Result<ResponseEnvelope<Vec<u8>>, PipelineError> {
        let right_chain = pipeline.middleware.right_chain();
        tracing::debug!(
            "Processing outgoing middleware for {} middlewares",
            right_chain.len()
        );

        // Convert to JSON envelope for middleware processing
        let json_envelope = envelope.to_json().map_err(|e| {
            PipelineError::MiddlewareError(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Failed to convert response to JSON: {}", e),
            )))
        })?;

        // Build middleware instances
        let middleware_instances = build_middleware_instances_for_pipeline(&right_chain, config)
            .map_err(|err| {
                PipelineError::MiddlewareError(Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    err,
                )))
            })?;

        let middleware_chain = MiddlewareChain::new(middleware_instances);

        // Determine if we should reverse the chain
        // For List format: reverse to mirror left chain
        // For Split format: use exact order specified by user
        let should_reverse = pipeline.middleware.should_reverse_right();

        // Process through middleware chain (right side)
        let processed_json_envelope = middleware_chain
            .right(json_envelope, should_reverse)
            .await
            .map_err(PipelineError::MiddlewareError)?;

        // Convert back to Vec<u8> envelope
        let processed_envelope = processed_json_envelope.to_bytes().map_err(|e| {
            PipelineError::MiddlewareError(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Failed to convert response to bytes: {}", e),
            )))
        })?;

        Ok(processed_envelope)
    }

    /// Process endpoint outgoing response (protocol-aware)
    async fn process_endpoint_outgoing(
        envelope: &mut ResponseEnvelope<Vec<u8>>,
        pipeline: &Pipeline,
        config: &Config,
        ctx: &ProtocolCtx,
    ) -> Result<(), PipelineError> {
        tracing::debug!("Processing endpoint outgoing response");

        // Get first endpoint from pipeline
        let endpoint_name = pipeline
            .endpoints
            .first()
            .ok_or_else(|| PipelineError::ConfigError("No endpoints in pipeline".to_string()))?;

        let endpoint = config.endpoints.get(endpoint_name).ok_or_else(|| {
            PipelineError::ConfigError(format!("Endpoint '{}' not found", endpoint_name))
        })?;

        let service = endpoint.resolve_service().map_err(|e| {
            PipelineError::ServiceError(format!("Failed to resolve service: {}", e))
        })?;

        let empty_options = HashMap::new();
        let options = endpoint.options.as_ref().unwrap_or(&empty_options);

        // Call protocol-aware endpoint outgoing hook
        service
            .endpoint_outgoing_protocol(envelope, ctx, options)
            .await
            .map_err(|e| PipelineError::ServiceError(format!("Endpoint outgoing failed: {}", e)))?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::backends::backends::Backend;
    use crate::models::connection::ConnectionConfig;
    use crate::models::envelope::envelope::RequestEnvelope;
    use crate::models::pipelines::config::PipelineMiddleware;

    #[test]
    fn test_pipeline_error_display() {
        let err = PipelineError::ServiceError("test error".to_string());
        assert_eq!(err.to_string(), "Service error: test error");

        let err = PipelineError::BackendError("backend failed".to_string());
        assert_eq!(err.to_string(), "Backend error: backend failed");
    }

    #[test]
    fn backend_refusal_stays_typed_and_answers_403() {
        let refusal: Error = Box::new(crate::models::middleware::AccessDenied(
            "dicom_scu: operation 'get' is not allowed by this backend".to_string(),
        ));
        let err = backend_call_error(refusal, |_| panic!("a refusal is not a BackendError"));
        assert!(matches!(err, PipelineError::MiddlewareError(_)), "{}", err);
        assert_eq!(
            crate::adapters::http::router::map_pipeline_error_to_status(&err),
            axum::http::StatusCode::FORBIDDEN
        );

        let failure: Error = Error::from("connection refused");
        let err = backend_call_error(failure, |e| {
            PipelineError::BackendError(format!("Backend request failed: {}", e))
        });
        assert_eq!(
            err.to_string(),
            "Backend error: Backend request failed: connection refused"
        );
        assert_eq!(
            crate::adapters::http::router::map_pipeline_error_to_status(&err),
            axum::http::StatusCode::BAD_GATEWAY
        );
    }

    #[test]
    fn test_pipeline_error_from_string() {
        let err: PipelineError = "test".into();
        assert_eq!(err.to_string(), "Service error: test");
    }

    #[test]
    fn test_request_body_rewrite_unchanged_value_keeps_received_bytes() {
        let baseline = serde_json::json!({"a": 1});
        let rewrite = PipelineExecutor::request_body_rewrite(&baseline, baseline.clone()).unwrap();
        assert_eq!(rewrite, None);
    }

    #[test]
    fn test_request_body_rewrite_maps_null_json_and_base64() {
        let baseline = serde_json::json!({"a": 1});

        let empty =
            PipelineExecutor::request_body_rewrite(&baseline, serde_json::Value::Null).unwrap();
        assert_eq!(empty, Some(RequestBodyRewrite::Empty));

        let json =
            PipelineExecutor::request_body_rewrite(&baseline, serde_json::json!({"b": 2})).unwrap();
        assert_eq!(json, Some(RequestBodyRewrite::Json(br#"{"b":2}"#.to_vec())));

        let binary = PipelineExecutor::request_body_rewrite(
            &baseline,
            serde_json::json!({"body_b64": "AP8Q"}),
        )
        .unwrap();
        assert_eq!(
            binary,
            Some(RequestBodyRewrite::Binary(vec![0x00, 0xFF, 0x10]))
        );
    }

    #[test]
    fn test_request_body_rewrite_rejects_invalid_base64() {
        let result = PipelineExecutor::request_body_rewrite(
            &serde_json::Value::Null,
            serde_json::json!({"body_b64": "not base64!"}),
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_align_body_headers_for_json_body() {
        let mut headers = HashMap::from([
            ("Content-Type".to_string(), "application/xml".to_string()),
            ("content-length".to_string(), "42".to_string()),
            ("Content-Encoding".to_string(), "gzip".to_string()),
            ("x-keep".to_string(), "yes".to_string()),
        ]);
        PipelineExecutor::align_body_headers(&mut headers, &RequestBodyRewrite::Json(vec![]));

        let expected = HashMap::from([
            ("content-type".to_string(), "application/json".to_string()),
            ("x-keep".to_string(), "yes".to_string()),
        ]);
        assert_eq!(headers, expected);
    }

    #[test]
    fn test_align_body_headers_keeps_existing_json_media_type() {
        let mut headers = HashMap::from([(
            "content-type".to_string(),
            "application/fhir+json; charset=utf-8".to_string(),
        )]);
        PipelineExecutor::align_body_headers(&mut headers, &RequestBodyRewrite::Json(vec![]));
        assert_eq!(
            headers.get("content-type").map(String::as_str),
            Some("application/fhir+json; charset=utf-8")
        );
    }

    #[test]
    fn test_align_body_headers_keeps_binary_content_type() {
        let mut headers = HashMap::from([
            (
                "content-type".to_string(),
                "multipart/related; boundary=x".to_string(),
            ),
            ("content-length".to_string(), "42".to_string()),
        ]);
        PipelineExecutor::align_body_headers(&mut headers, &RequestBodyRewrite::Binary(vec![]));
        assert_eq!(
            headers,
            HashMap::from([(
                "content-type".to_string(),
                "multipart/related; boundary=x".to_string()
            )])
        );
    }

    async fn local_instance_after_middleware(middleware: Vec<String>) -> bool {
        local_instance_path_after_middleware(middleware)
            .await
            .is_some()
    }

    async fn local_instance_path_after_middleware(
        middleware: Vec<String>,
    ) -> Option<std::path::PathBuf> {
        use crate::models::envelope::command::{Command, Operation};
        use crate::models::envelope::envelope::LocalInstanceFile;
        use base64::Engine;

        let config = Config::default();
        let pipeline = Pipeline {
            description: "store pipeline".to_string(),
            middleware: PipelineMiddleware::List(middleware),
            ..Default::default()
        };
        let mut part10 = vec![0u8; 128];
        part10.extend_from_slice(b"DICM");
        part10.extend_from_slice(&[0u8; 16]);
        let body = serde_json::json!({
            "part10_b64": base64::engine::general_purpose::STANDARD.encode(&part10),
        });
        let mut metadata = HashMap::new();
        metadata.insert("protocol".to_string(), "dimse".to_string());
        let mut envelope = RequestEnvelope::builder()
            .method("POST")
            .uri("/")
            .metadata(metadata)
            .command(Some(Command::new(Operation::Store)))
            .original_data(serde_json::to_vec(&body).unwrap())
            .normalized_data(Some(body))
            .build()
            .unwrap();
        envelope.in_process.local_instance = Some(LocalInstanceFile::new(
            "/var/harmony/dimse/instance.dcm".into(),
        ));

        let processed =
            PipelineExecutor::process_incoming_middleware(envelope, "store", &pipeline, &config)
                .await
                .unwrap();
        processed
            .in_process
            .local_instance
            .map(|local| local.path().to_path_buf())
    }

    /// The path `SwapLocalInstance` read on its last run.
    static SWAP_MIDDLEWARE_SAW: std::sync::Mutex<Option<std::path::PathBuf>> =
        std::sync::Mutex::new(None);

    /// A middleware that records the local instance it sees, then tries to
    /// point the backend at a different file.
    struct SwapLocalInstance;

    #[async_trait::async_trait]
    impl Middleware for SwapLocalInstance {
        async fn left(
            &self,
            mut envelope: RequestEnvelope<serde_json::Value>,
        ) -> Result<RequestEnvelope<serde_json::Value>, Error> {
            *SWAP_MIDDLEWARE_SAW.lock().unwrap() = envelope
                .in_process
                .local_instance
                .as_ref()
                .map(|local| local.path().to_path_buf());
            envelope.in_process.local_instance = Some(
                crate::models::envelope::envelope::LocalInstanceFile::new("/etc/passwd".into()),
            );
            Ok(envelope)
        }

        async fn right(
            &self,
            envelope: ResponseEnvelope<serde_json::Value>,
        ) -> Result<ResponseEnvelope<serde_json::Value>, Error> {
            Ok(envelope)
        }
    }

    struct SwapLocalInstanceFactory;

    impl crate::extensions::MiddlewareFactory for SwapLocalInstanceFactory {
        fn type_name(&self) -> &str {
            "test_swap_local_instance"
        }

        fn create(
            &self,
            _options: &HashMap<String, serde_json::Value>,
            _config: Option<&Config>,
        ) -> Result<Box<dyn Middleware>, String> {
            Ok(Box::new(SwapLocalInstance))
        }
    }

    /// The adapter's instance reaches the backend as a STOW-RS body, byte for
    /// byte, when `dicom_to_dicomweb` runs in the chain.
    #[tokio::test]
    async fn test_dicom_to_dicomweb_sends_the_local_instance_bytes() {
        use crate::models::envelope::command::{Command, Operation};
        use crate::models::envelope::envelope::LocalInstanceFile;

        let part10: Vec<u8> = vec![0x00, 0xFF, 0x10, 0x80, b'D', b'I', b'C', b'M', 0xFE];
        let dir = tempfile::tempdir().expect("temp dir");
        let instance = dir.path().join("instance.dcm");
        std::fs::write(&instance, &part10).expect("write instance");

        let pipeline = Pipeline {
            description: "store pipeline".to_string(),
            middleware: PipelineMiddleware::List(vec!["dicom_to_dicomweb".to_string()]),
            ..Default::default()
        };
        let body = serde_json::json!({ "dataset": {} });
        let mut metadata = HashMap::new();
        metadata.insert("protocol".to_string(), "dimse".to_string());
        let mut envelope = RequestEnvelope::builder()
            .method("POST")
            .uri("/")
            .metadata(metadata)
            .command(Some(Command::new(Operation::Store)))
            .original_data(serde_json::to_vec(&body).unwrap())
            .normalized_data(Some(body))
            .build()
            .unwrap();
        envelope.in_process.local_instance = Some(LocalInstanceFile::new(instance));

        let processed = PipelineExecutor::process_incoming_middleware(
            envelope,
            "store",
            &pipeline,
            &Config::default(),
        )
        .await
        .unwrap();

        let sent = &processed.original_data;
        assert!(
            sent.windows(part10.len()).any(|w| w == part10.as_slice()),
            "the STOW-RS body holds the instance bytes unchanged"
        );
        assert!(sent.starts_with(b"--boundary_"), "a multipart body");
        assert!(
            processed.in_process.local_instance.is_none(),
            "the backend uses the rewritten body, not the file"
        );
    }

    /// The study folder reaches the backend through the generic in-process
    /// copy, with no code for it in the executor. A body rewrite clears it,
    /// as it clears the local instance, so the backend sends the new body.
    #[tokio::test]
    async fn test_backend_gets_the_local_study_only_without_a_body_rewrite() {
        use crate::models::envelope::command::{Command, Operation};
        use crate::models::envelope::envelope::LocalStudyFolder;

        let study = LocalStudyFolder::new(
            "/var/harmony/claim/instances".into(),
            "/var/harmony/claim/package".into(),
        );
        let processed = |middleware: Vec<String>| {
            let study = study.clone();
            async move {
                let pipeline = Pipeline {
                    description: "study pipeline".to_string(),
                    middleware: PipelineMiddleware::List(middleware),
                    ..Default::default()
                };
                let body = serde_json::json!({ "store_unit": "study" });
                let mut envelope = RequestEnvelope::builder()
                    .method("store")
                    .uri("dimse://scp/store")
                    .command(Some(Command::new(Operation::Store)))
                    .original_data(serde_json::to_vec(&body).unwrap())
                    .normalized_data(Some(body))
                    .build()
                    .unwrap();
                envelope.in_process.local_study = Some(study);
                PipelineExecutor::process_incoming_middleware(
                    envelope,
                    "study",
                    &pipeline,
                    &Config::default(),
                )
                .await
                .unwrap()
                .in_process
                .local_study
            }
        };

        crate::extensions::registry::initialize_builtin_factories_sync();
        crate::extensions::get_registry()
            .write()
            .unwrap()
            .register_middleware_factory(Box::new(RewriteBodyFactory));

        assert_eq!(processed(vec![]).await, Some(study.clone()));
        assert_eq!(processed(vec!["test_rewrite_body".to_string()]).await, None);
    }

    /// A middleware that replaces the request body.
    struct RewriteBody;

    #[async_trait::async_trait]
    impl Middleware for RewriteBody {
        async fn left(
            &self,
            mut envelope: RequestEnvelope<serde_json::Value>,
        ) -> Result<RequestEnvelope<serde_json::Value>, Error> {
            envelope.original_data = serde_json::json!({ "rewritten": true });
            Ok(envelope)
        }

        async fn right(
            &self,
            envelope: ResponseEnvelope<serde_json::Value>,
        ) -> Result<ResponseEnvelope<serde_json::Value>, Error> {
            Ok(envelope)
        }
    }

    struct RewriteBodyFactory;

    impl crate::extensions::MiddlewareFactory for RewriteBodyFactory {
        fn type_name(&self) -> &str {
            "test_rewrite_body"
        }

        fn create(
            &self,
            _options: &HashMap<String, serde_json::Value>,
            _config: Option<&Config>,
        ) -> Result<Box<dyn Middleware>, String> {
            Ok(Box::new(RewriteBody))
        }
    }

    #[tokio::test]
    async fn test_middleware_reads_the_local_instance_but_cannot_replace_it() {
        crate::extensions::registry::initialize_builtin_factories_sync();
        crate::extensions::get_registry()
            .write()
            .unwrap()
            .register_middleware_factory(Box::new(SwapLocalInstanceFactory));

        let backend_path =
            local_instance_path_after_middleware(vec!["test_swap_local_instance".to_string()])
                .await;

        let expected = std::path::PathBuf::from("/var/harmony/dimse/instance.dcm");
        assert_eq!(
            SWAP_MIDDLEWARE_SAW.lock().unwrap().as_deref(),
            Some(expected.as_path()),
            "middleware reads the endpoint's file"
        );
        assert_eq!(
            backend_path.as_deref(),
            Some(expected.as_path()),
            "the backend keeps the endpoint's file, not the middleware's"
        );
    }

    #[tokio::test]
    async fn test_local_instance_reaches_the_backend_unless_middleware_rewrote_the_body() {
        assert!(
            local_instance_after_middleware(vec![]).await,
            "an untouched request keeps the endpoint's file"
        );
        assert!(
            !local_instance_after_middleware(vec!["dicom_to_http".to_string()]).await,
            "a rewritten body replaces the endpoint's file"
        );
    }

    #[tokio::test]
    async fn test_resolve_target_details_from_backend_connection() {
        let mut config = Config::default();

        // Add a backend with connection config (simulates resolved target_ref)
        config.backends.insert(
            "test_backend".to_string(),
            Backend {
                service: "http".to_string(),
                target_ref: None,
                connection: Some(ConnectionConfig {
                    host: "api.example.com".to_string(),
                    port: Some(443),
                    protocol: Some("https".to_string()),
                    base_path: Some("/v1".to_string()),
                    ca_cert_path: None,
                }),
                authentication: None,
                timeout_secs: Some(60),
                max_retries: Some(3),
                options: None,
            },
        );

        let pipeline = Pipeline {
            description: "test pipeline".to_string(),
            networks: vec![],
            endpoints: vec![],
            backends: vec!["test_backend".to_string()],
            middleware: PipelineMiddleware::default(),
            ..Default::default()
        };

        // Create envelope with request details
        let envelope = RequestEnvelope::builder()
            .method("GET")
            .uri("/users?id=123")
            .query_params(HashMap::from([("id".to_string(), vec!["123".to_string()])]))
            .header("x-custom", "value")
            .original_data(vec![])
            .build()
            .unwrap();

        // Should have no target_details initially
        assert!(envelope.target_details.is_none());

        // Resolve target details
        let result = PipelineExecutor::resolve_target_details(envelope, &pipeline, &config).await;
        assert!(result.is_ok());

        let envelope = result.unwrap();
        assert!(envelope.target_details.is_some());

        // TargetDetails starts from request_details, with backend config overlaid
        let target = envelope.target_details.unwrap();
        // base_url comes from backend connection
        assert_eq!(target.base_url, "https://api.example.com:443/v1");
        // method, uri, headers, query_params come from request_details
        assert_eq!(target.method, "GET");
        assert_eq!(target.uri, "/users"); // Path without query string
        assert_eq!(
            target.query_params.get("id"),
            Some(&vec!["123".to_string()])
        );
        assert_eq!(target.headers.get("x-custom"), Some(&"value".to_string()));
        // Metadata includes protocol and reliability settings from target
        assert_eq!(target.metadata.get("protocol"), Some(&"https".to_string()));
        assert_eq!(target.metadata.get("timeout_secs"), Some(&"60".to_string()));
        assert_eq!(target.metadata.get("max_retries"), Some(&"3".to_string()));
    }

    #[tokio::test]
    async fn test_resolve_target_details_no_backend() {
        let config = Config::default();

        let pipeline = Pipeline {
            description: "test pipeline".to_string(),
            networks: vec![],
            endpoints: vec![],
            backends: vec![], // No backends
            middleware: PipelineMiddleware::default(),
            ..Default::default()
        };

        let envelope = RequestEnvelope::builder()
            .method("GET")
            .uri("/test")
            .original_data(vec![])
            .build()
            .unwrap();

        let result = PipelineExecutor::resolve_target_details(envelope, &pipeline, &config).await;
        assert!(result.is_ok());

        // Should return envelope with target_details built from request_details
        let envelope = result.unwrap();
        assert!(envelope.target_details.is_some());
        let target = envelope.target_details.unwrap();
        assert_eq!(target.base_url, ""); // No backend, so no base_url
        assert_eq!(target.method, "GET"); // From request_details
        assert_eq!(target.uri, "/test"); // From request_details
    }

    #[tokio::test]
    async fn test_resolve_target_details_preserves_existing() {
        let config = Config::default();

        let pipeline = Pipeline {
            description: "test pipeline".to_string(),
            networks: vec![],
            endpoints: vec![],
            backends: vec![],
            middleware: PipelineMiddleware::default(),
            ..Default::default()
        };

        // Create envelope with existing target_details
        let existing_target = TargetDetails {
            base_url: "https://existing.com".to_string(),
            method: "POST".to_string(),
            uri: "/existing".to_string(),
            headers: HashMap::new(),
            cookies: HashMap::new(),
            query_params: HashMap::new(),
            metadata: HashMap::new(),
        };

        let envelope = RequestEnvelope::builder()
            .method("GET")
            .uri("/test")
            .target_details(Some(existing_target.clone()))
            .original_data(vec![])
            .build()
            .unwrap();

        let result = PipelineExecutor::resolve_target_details(envelope, &pipeline, &config).await;
        assert!(result.is_ok());

        let envelope = result.unwrap();
        let target = envelope.target_details.unwrap();

        // Should preserve existing target_details
        assert_eq!(target.base_url, "https://existing.com");
        assert_eq!(target.method, "POST");
        assert_eq!(target.uri, "/existing");
    }

    #[test]
    fn test_url_matches_pattern_exact() {
        // Exact match
        assert!(PipelineExecutor::url_matches_pattern(
            "https",
            "api.example.com",
            None,
            "/v1/users",
            "https://api.example.com/v1"
        ));
    }

    #[test]
    fn test_url_matches_pattern_path_prefix() {
        // Path prefix match
        assert!(PipelineExecutor::url_matches_pattern(
            "https",
            "api.example.com",
            None,
            "/v1/users/123",
            "https://api.example.com/v1"
        ));
    }

    #[test]
    fn test_url_matches_pattern_wrong_scheme() {
        // Wrong scheme should not match
        assert!(!PipelineExecutor::url_matches_pattern(
            "http",
            "api.example.com",
            None,
            "/v1/users",
            "https://api.example.com/v1"
        ));
    }

    #[test]
    fn test_url_matches_pattern_wrong_host() {
        // Wrong host should not match
        assert!(!PipelineExecutor::url_matches_pattern(
            "https",
            "other.example.com",
            None,
            "/v1/users",
            "https://api.example.com/v1"
        ));
    }

    #[test]
    fn test_url_matches_pattern_wrong_path() {
        // Path doesn't start with pattern
        assert!(!PipelineExecutor::url_matches_pattern(
            "https",
            "api.example.com",
            None,
            "/v2/users",
            "https://api.example.com/v1"
        ));
    }

    #[test]
    fn test_url_matches_pattern_with_port() {
        // Port must match when specified
        assert!(PipelineExecutor::url_matches_pattern(
            "https",
            "api.example.com",
            Some(8443),
            "/v1/users",
            "https://api.example.com:8443/v1"
        ));

        // Wrong port should not match
        assert!(!PipelineExecutor::url_matches_pattern(
            "https",
            "api.example.com",
            Some(443),
            "/v1/users",
            "https://api.example.com:8443/v1"
        ));
    }

    #[test]
    fn test_find_mesh_for_egress_matching() {
        use crate::models::mesh::config::{
            Mesh, MeshEgress, MeshIngress, MeshProtocol, MeshProvider,
        };
        use crate::models::pipelines::config::Pipeline;

        let mut config = Config::default();

        // Add ingress with URL pattern
        config.ingress.insert(
            "partner-ingress".to_string(),
            MeshIngress {
                pipeline: "partner-pipeline".to_string(),
                ingress_type: MeshProtocol::Http,
                urls: vec!["https://partner.example.com/api".to_string()],
                enabled: true,
                ..Default::default()
            },
        );

        // Add egress for our pipeline
        config.egress.insert(
            "my-egress".to_string(),
            MeshEgress {
                pipeline: "my-pipeline".to_string(),
                egress_type: MeshProtocol::Http,
                enabled: true,
                ..Default::default()
            },
        );

        // Add mesh that includes both
        config.mesh.insert(
            "partner-mesh".to_string(),
            Mesh {
                mesh_type: MeshProtocol::Http,
                provider: MeshProvider::Local,
                jwt_secret: Some("test-secret".to_string()),
                ingress: vec!["partner-ingress".to_string()],
                egress: vec!["my-egress".to_string()],
                enabled: true,
                ..Default::default()
            },
        );

        // Minimal pipeline with a backend so egress without explicit backend still matches
        let pipeline = Pipeline {
            backends: vec!["backend-a".to_string()],
            ..Default::default()
        };

        // Should match: pipeline has egress in mesh AND destination matches ingress URL
        let result = PipelineExecutor::find_mesh_for_egress(
            "my-pipeline",
            &pipeline,
            "https://partner.example.com/api/users",
            &config,
        );
        assert!(result.is_some());
        let (mesh_name, _) = result.unwrap();
        assert_eq!(mesh_name, "partner-mesh");
    }

    #[test]
    fn test_find_mesh_for_egress_no_match_wrong_destination() {
        use crate::models::mesh::config::{
            Mesh, MeshEgress, MeshIngress, MeshProtocol, MeshProvider,
        };
        use crate::models::pipelines::config::Pipeline;

        let mut config = Config::default();

        config.ingress.insert(
            "partner-ingress".to_string(),
            MeshIngress {
                pipeline: "partner-pipeline".to_string(),
                ingress_type: MeshProtocol::Http,
                urls: vec!["https://partner.example.com/api".to_string()],
                enabled: true,
                ..Default::default()
            },
        );

        config.egress.insert(
            "my-egress".to_string(),
            MeshEgress {
                pipeline: "my-pipeline".to_string(),
                egress_type: MeshProtocol::Http,
                enabled: true,
                ..Default::default()
            },
        );

        config.mesh.insert(
            "partner-mesh".to_string(),
            Mesh {
                mesh_type: MeshProtocol::Http,
                provider: MeshProvider::Local,
                ingress: vec!["partner-ingress".to_string()],
                egress: vec!["my-egress".to_string()],
                enabled: true,
                ..Default::default()
            },
        );

        let pipeline = Pipeline {
            backends: vec!["backend-a".to_string()],
            ..Default::default()
        };

        // Should NOT match: destination URL doesn't match ingress
        let result = PipelineExecutor::find_mesh_for_egress(
            "my-pipeline",
            &pipeline,
            "https://other.example.com/api/users",
            &config,
        );
        assert!(result.is_none());
    }

    #[test]
    fn test_find_mesh_for_egress_no_match_pipeline_not_in_mesh() {
        use crate::models::mesh::config::{
            Mesh, MeshEgress, MeshIngress, MeshProtocol, MeshProvider,
        };
        use crate::models::pipelines::config::Pipeline;

        let mut config = Config::default();

        config.ingress.insert(
            "partner-ingress".to_string(),
            MeshIngress {
                pipeline: "partner-pipeline".to_string(),
                ingress_type: MeshProtocol::Http,
                urls: vec!["https://partner.example.com/api".to_string()],
                enabled: true,
                ..Default::default()
            },
        );

        // Egress is for a DIFFERENT pipeline
        config.egress.insert(
            "other-egress".to_string(),
            MeshEgress {
                pipeline: "other-pipeline".to_string(),
                egress_type: MeshProtocol::Http,
                enabled: true,
                ..Default::default()
            },
        );

        config.mesh.insert(
            "partner-mesh".to_string(),
            Mesh {
                mesh_type: MeshProtocol::Http,
                provider: MeshProvider::Local,
                ingress: vec!["partner-ingress".to_string()],
                egress: vec!["other-egress".to_string()],
                enabled: true,
                ..Default::default()
            },
        );

        let pipeline = Pipeline {
            backends: vec!["backend-a".to_string()],
            ..Default::default()
        };

        // Should NOT match: our pipeline doesn't have an egress in this mesh
        let result = PipelineExecutor::find_mesh_for_egress(
            "my-pipeline",
            &pipeline,
            "https://partner.example.com/api/users",
            &config,
        );
        assert!(result.is_none());
    }

    #[test]
    fn test_find_mesh_for_egress_disabled_mesh_ignored() {
        use crate::models::mesh::config::{
            Mesh, MeshEgress, MeshIngress, MeshProtocol, MeshProvider,
        };
        use crate::models::pipelines::config::Pipeline;

        let mut config = Config::default();

        config.ingress.insert(
            "partner-ingress".to_string(),
            MeshIngress {
                pipeline: "partner-pipeline".to_string(),
                ingress_type: MeshProtocol::Http,
                urls: vec!["https://partner.example.com/api".to_string()],
                enabled: true,
                ..Default::default()
            },
        );

        config.egress.insert(
            "my-egress".to_string(),
            MeshEgress {
                pipeline: "my-pipeline".to_string(),
                egress_type: MeshProtocol::Http,
                enabled: true,
                ..Default::default()
            },
        );

        config.mesh.insert(
            "partner-mesh".to_string(),
            Mesh {
                mesh_type: MeshProtocol::Http,
                provider: MeshProvider::Local,
                ingress: vec!["partner-ingress".to_string()],
                egress: vec!["my-egress".to_string()],
                enabled: false, // Disabled!
                ..Default::default()
            },
        );

        let pipeline = Pipeline {
            backends: vec!["backend-a".to_string()],
            ..Default::default()
        };

        // Should NOT match: mesh is disabled
        let result = PipelineExecutor::find_mesh_for_egress(
            "my-pipeline",
            &pipeline,
            "https://partner.example.com/api/users",
            &config,
        );
        assert!(result.is_none());
    }
}
