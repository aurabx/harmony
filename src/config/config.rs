use crate::config::env_substitution::substitute_env_vars;
use crate::config::logging_config::LoggingConfig;
use crate::config::provider_config::ProviderConfig;
use crate::config::proxy_config::ProxyConfig;
use crate::config::resolution::{escape_control_chars, resolve_references};
use crate::config::runbeam_config::RunbeamConfig;
use crate::config::Cli;
use crate::management::ManagementConfig;
use crate::models::backends::backends::Backend;
use crate::models::connection::AuthenticationDefinition;
use crate::models::endpoints::endpoint::Endpoint;
use crate::models::mesh::config::{Mesh, MeshEgress, MeshIngress, RemoteIngress};
use crate::models::middleware::instance::MiddlewareInstance;
use crate::models::middleware::middleware::{initialise_middleware_registry, MiddlewareConfig};
use crate::models::network::config::NetworkConfig;
use crate::models::peers::config::PeerConfig;
use crate::models::pipelines::config::{Pipeline, PipelineMiddleware};
use crate::models::services::services::initialise_service_registry;
use crate::models::services::services::ServiceConfig;
use crate::models::targets::config::TargetConfig;
use crate::router::route_table::RouteTable;
use crate::storage::StorageConfig;
use once_cell::sync::Lazy;
use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
// use serde_json::json;

static DEFAULT_OPTIONS: Lazy<HashMap<String, serde_json::Value>> = Lazy::new(HashMap::new);

/// Canonical registry type names of middleware that enforces a check in
/// `left()` and does nothing in `right()`. Aliases such as `jwt_auth`
/// resolve to these names through the extension registry.
///
/// Add a type here when its `right()` is a pure passthrough and placing it
/// only in the response chain would silently turn off a security control.
const REQUEST_ONLY_MIDDLEWARE_TYPES: &[&str] = &[
    "jwtauth",
    "basic_auth",
    "mesh_auth",
    "path_filter",
    "policies",
];

/// Policy definition at top level
#[derive(Debug, Deserialize, Clone, PartialEq)]
pub struct PolicyDefinition {
    pub id: String,
    pub name: Option<String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub rules: Vec<String>, // Rule IDs
}

/// Rule definition at top level
#[derive(Debug, Deserialize, Clone, PartialEq)]
pub struct RuleDefinition {
    pub id: String,
    pub name: Option<String>,
    #[serde(rename = "type")]
    pub rule_type: String,
    #[serde(default = "default_weight")]
    pub weight: i64,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub options: HashMap<String, serde_json::Value>,
}

fn default_enabled() -> bool {
    true
}

fn default_weight() -> i64 {
    0
}

#[derive(Debug, Deserialize, Default, Clone)]
pub struct Config {
    #[serde(default)]
    pub proxy: ProxyConfig,
    /// Provider configurations for resource resolution
    #[serde(default)]
    pub provider: HashMap<String, ProviderConfig>,
    /// [DEPRECATED] Use provider.runbeam instead
    #[serde(default)]
    pub runbeam: RunbeamConfig,
    #[serde(default)]
    pub management: ManagementConfig,
    #[serde(default)]
    pub network: HashMap<String, NetworkConfig>,
    #[serde(default)]
    pub pipelines: HashMap<String, Pipeline>,
    #[serde(default)]
    pub endpoints: HashMap<String, Endpoint>,
    #[serde(default)]
    pub backends: HashMap<String, Backend>,
    #[serde(default)]
    pub middleware: HashMap<String, MiddlewareInstance>, // Middleware instances
    #[serde(default)]
    pub middleware_types: HashMap<String, MiddlewareConfig>, // Middleware registry config
    #[serde(default)]
    pub logging: LoggingConfig,
    #[serde(default)]
    pub services: HashMap<String, ServiceConfig>,
    #[serde(default)]
    pub targets: HashMap<String, TargetConfig>,
    #[serde(default)]
    pub peers: HashMap<String, PeerConfig>,
    #[serde(default)]
    pub storage: StorageConfig,
    #[serde(default)]
    pub transforms: (),
    /// Top-level authentication definitions (DSL v1.9.0+)
    #[serde(default)]
    pub authentications: HashMap<String, AuthenticationDefinition>,
    /// Top-level policy definitions
    #[serde(default)]
    pub policies: HashMap<String, PolicyDefinition>,
    /// Top-level rule definitions
    #[serde(default)]
    pub rules: HashMap<String, RuleDefinition>,
    /// Data mesh definitions
    #[serde(default)]
    pub mesh: HashMap<String, Mesh>,
    /// Mesh ingress definitions
    #[serde(default)]
    pub ingress: HashMap<String, MeshIngress>,
    /// Mesh egress definitions
    #[serde(default)]
    pub egress: HashMap<String, MeshEgress>,
    /// Remote ingress definitions (URLs of remote mesh members)
    #[serde(default)]
    pub remote_ingress: HashMap<String, RemoteIngress>,
    /// Extension configuration for commercial/custom editions.
    /// This field provides a flexible way to pass configuration to plugins
    /// and custom extensions without modifying the core config schema.
    ///
    /// # Example
    /// ```toml
    /// [extensions]
    /// license_key = "XXXX-XXXX-XXXX"
    ///
    /// [extensions.rate_limit]
    /// max_requests_per_minute = 1000
    /// ```
    #[serde(default)]
    pub extensions: HashMap<String, serde_json::Value>,
    /// Resolved absolute path to transforms directory (not serialized)
    #[serde(skip)]
    pub resolved_transforms_path: Option<String>,
    /// Resolved absolute path to mesh directory (not serialized)
    #[serde(skip)]
    pub resolved_mesh_path: Option<String>,
    /// Backends that could not be resolved due to missing targets (not serialized)
    #[serde(skip)]
    pub unresolved_backends: std::collections::HashSet<String>,
    /// Endpoint name -> the config file that defined it (not serialized).
    /// Filled by `Config::load` so route conflicts can name the files.
    #[serde(skip)]
    pub endpoint_sources: HashMap<String, String>,
}

impl Config {
    pub fn inject_management_service(&mut self) -> Result<(), ConfigError> {
        // Only inject if management is enabled
        if !self.management.enabled {
            return Ok(());
        }

        // Inject management endpoint if not already present
        if !self.endpoints.contains_key("management") {
            self.endpoints.insert(
                "management".to_string(),
                Endpoint {
                    service: "management".to_string(),
                    peer_ref: None,
                    connection: None,
                    authentication: None,
                    max_body_size: None,
                    options: Some({
                        let mut options = HashMap::new();
                        options.insert(
                            "config".to_string(),
                            serde_json::json!({
                                "enabled": self.management.enabled,
                                "base_path": self.management.base_path,
                            }),
                        );
                        options.insert(
                            "pipelines".to_string(),
                            serde_json::to_value(&self.pipelines).unwrap_or_default(),
                        );
                        options
                    }),
                },
            );
            self.endpoint_sources.insert(
                "management".to_string(),
                "the built-in management API ([management] section)".to_string(),
            );
        }

        // Inject management backend if not already present
        if !self.backends.contains_key("management") {
            self.backends.insert(
                "management".to_string(),
                Backend {
                    service: "management".to_string(),
                    target_ref: None,
                    connection: None,
                    authentication: None,
                    timeout_secs: None,
                    max_retries: None,
                    options: Some({
                        let mut options = HashMap::new();
                        options.insert(
                            "config".to_string(),
                            serde_json::json!({
                                "enabled": self.management.enabled,
                                "base_path": self.management.base_path,
                            }),
                        );
                        options.insert(
                            "pipelines".to_string(),
                            serde_json::to_value(&self.pipelines).unwrap_or_default(),
                        );
                        options
                    }),
                },
            );
        }

        // Inject management pipeline if not already present
        if !self.pipelines.contains_key("management") {
            // Use specified network or create default management network
            let network = match &self.management.network {
                Some(network_name) => {
                    if !self.network.contains_key(network_name) {
                        let available_networks: Vec<&String> = self.network.keys().collect();
                        return Err(ConfigError::InvalidManagement {
                            reason: format!(
                                "Management network '{}' not found in configuration. Available networks: {}",
                                network_name,
                                if available_networks.is_empty() {
                                    "(none)".to_string()
                                } else {
                                    available_networks.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
                                }
                            )
                        });
                    }
                    network_name.clone()
                }
                None => {
                    // Auto-generate default management network on localhost:9090
                    tracing::info!("Management API enabled without network specified, creating default management network on 127.0.0.1:9090");

                    let default_network = NetworkConfig {
                        enable_wireguard: false,
                        interface: "wg0".to_string(),
                        tcp_config: Some(crate::models::network::config::TcpConfig {
                            bind_address: "127.0.0.1".to_string(),
                            bind_port: 9090,
                            cert_path: None,
                            key_path: None,
                            force_https: false,
                        }),
                        http3: None,
                    };

                    self.network
                        .insert("management".to_string(), default_network);
                    self.management.network = Some("management".to_string());

                    "management".to_string()
                }
            };

            self.pipelines.insert(
                "management".to_string(),
                Pipeline {
                    description: "Management API pipeline".to_string(),
                    networks: vec![network],
                    endpoints: vec!["management".to_string()],
                    backends: vec!["management".to_string()],
                    middleware: crate::models::pipelines::config::PipelineMiddleware::default(),
                    mesh: crate::models::pipelines::config::PipelineMesh::default(),
                },
            );
        }

        // Ensure management service is registered
        if !self.services.contains_key("management") {
            self.services.insert(
                "management".to_string(),
                ServiceConfig {
                    id: None,
                    module: "".to_string(),
                },
            );
        }

        Ok(())
    }

    /// Get provider configuration by name.
    /// Falls back to legacy [runbeam] config if name is "runbeam" and no explicit provider exists.
    pub fn get_provider(&self, name: &str) -> Option<ProviderConfig> {
        // Check explicit provider first
        if let Some(provider) = self.provider.get(name) {
            return Some(provider.clone());
        }

        // Fallback for "runbeam" to legacy config (only if enabled)
        if name == "runbeam" && self.runbeam.enabled {
            return Some(ProviderConfig {
                api: self.runbeam.cloud_api_base_url.clone(),
                poll_interval_secs: self.runbeam.poll_interval_secs,
            });
        }

        // Local provider is always available (implicitly, no polling)
        if name == "local" {
            return Some(ProviderConfig {
                api: None,
                poll_interval_secs: 0,
            });
        }

        None
    }

    /// Get the primary provider configuration.
    /// Defaults to "runbeam" if not specified.
    pub fn get_primary_provider(&self) -> Option<ProviderConfig> {
        self.get_provider(&self.proxy.primary_provider)
    }

    /// Get the poll interval from the primary provider.
    /// Returns None if the primary provider doesn't exist or polling is disabled.
    pub fn primary_poll_interval(&self) -> Option<std::time::Duration> {
        self.get_primary_provider().and_then(|p| {
            if p.polling_enabled() {
                Some(std::time::Duration::from_secs(p.poll_interval_secs))
            } else {
                None
            }
        })
    }

    /// Get the API base URL from the primary provider.
    /// Falls back to the default Runbeam Cloud URL if not specified.
    pub fn primary_api_base_url(&self) -> String {
        self.get_primary_provider()
            .and_then(|p| p.api)
            .unwrap_or_else(|| "https://api.runbeam.cloud".to_string())
    }

    /// Check if the primary provider is enabled and has cloud polling configured.
    pub fn is_cloud_enabled(&self) -> bool {
        // For backward compatibility: check legacy [runbeam] section first
        if self.runbeam.enabled {
            return true;
        }
        // Then check primary provider
        self.get_primary_provider()
            .map(|p| p.is_remote() && p.polling_enabled())
            .unwrap_or(false)
    }

    /// Load configuration from a file path without exiting on error.
    pub fn load(config_path: &str) -> Result<Self, ConfigError> {
        let path = Path::new(config_path);

        // Verify extension
        if path.extension().and_then(|ext| ext.to_str()) != Some("toml") {
            return Err(ConfigError::InvalidProxy {
                name: "config".to_string(),
                reason: format!(
                    "Configuration file must have a .toml extension: {}",
                    config_path
                ),
            });
        }

        // Read file
        let contents = std::fs::read_to_string(path).map_err(|e| ConfigError::InvalidProxy {
            name: "config".to_string(),
            reason: format!("Failed to read config file '{}': {}", config_path, e),
        })?;

        // Parse and substitute env vars
        let (contents_substituted, _audit) = substitute_env_vars(&contents);
        let mut config: Config =
            toml::from_str(&contents_substituted).map_err(|e| ConfigError::InvalidProxy {
                name: "config".to_string(),
                reason: format!("Failed to parse config file '{}': {}", config_path, e),
            })?;
        config.record_endpoint_sources(config_path);

        // Resolve paths
        let base_dir = path.parent().ok_or_else(|| ConfigError::InvalidProxy {
            name: "config".to_string(),
            reason: "Failed to get config file directory".to_string(),
        })?;

        let transforms_path = base_dir.join(&config.proxy.transforms_path);
        config.resolved_transforms_path = Some(transforms_path.to_string_lossy().to_string());

        let mesh_path = base_dir.join(&config.proxy.mesh_path);
        config.resolved_mesh_path = Some(mesh_path.to_string_lossy().to_string());

        // Load additional configs
        let additional_configs = Self::load_additional_configs(&config, config_path)?;
        config = Self::merge_configs(config, config_path, additional_configs)?;

        // Resolve references
        match resolve_references(&mut config) {
            Ok(unresolved) => {
                config.unresolved_backends = unresolved;
            }
            Err(e) => {
                return Err(ConfigError::InvalidProxy {
                    name: "config".to_string(),
                    reason: format!("Configuration reference resolution failed: {}", e),
                });
            }
        }

        // Inject management service
        config.inject_management_service()?;

        // Initialize registries
        config.initialize_service_registry();
        config.initialize_middleware_registry();

        // Validate
        config.validate()?;

        Ok(config)
    }

    /// Record `file` as the source of every endpoint defined in this config.
    fn record_endpoint_sources(&mut self, file: &str) {
        for name in self.endpoints.keys() {
            self.endpoint_sources.insert(name.clone(), file.to_string());
        }
    }

    pub fn from_args(cli: Cli) -> Self {
        match Self::load(&cli.config_path) {
            Ok(config) => config,
            Err(e) => {
                let msg = match e {
                    ConfigError::InvalidProxy { reason, .. } => reason,
                    ConfigError::InvalidNetwork { name, reason } => {
                        format!("Invalid network '{}': {}", name, reason)
                    }
                    ConfigError::InvalidPipeline { name, reason } => {
                        format!("Invalid pipeline '{}': {}", name, reason)
                    }
                    _ => format!("{:?}", e),
                };
                eprintln!("ERROR: {}", msg);
                std::process::exit(1);
            }
        }
    }

    fn initialize_service_registry(&self) {
        initialise_service_registry(self);
    }

    fn initialize_middleware_registry(&self) {
        initialise_middleware_registry(self);
    }

    /// Loads all additional configuration files from pipelines_path,
    /// transforms_path and mesh_path, each paired with its file path.
    fn load_additional_configs(
        config: &Config,
        base_config_path: &str,
    ) -> Result<Vec<(String, Config)>, ConfigError> {
        let base_dir =
            Path::new(base_config_path)
                .parent()
                .ok_or_else(|| ConfigError::InvalidProxy {
                    name: "config".to_string(),
                    reason: format!(
                        "Failed to retrieve base directory of config file '{}'",
                        base_config_path
                    ),
                })?;

        let mut configs = Vec::new();

        // Load configurations from `pipelines_path`
        let pipelines_path = base_dir.join(&config.proxy.pipelines_path);
        configs.extend(Self::load_from_directory(&pipelines_path)?);

        // Load configurations from `transforms_path`
        let transforms_path = base_dir.join(&config.proxy.transforms_path);
        configs.extend(Self::load_from_directory(&transforms_path)?);

        // Load configurations from `mesh_path`
        let mesh_path = base_dir.join(&config.proxy.mesh_path);
        configs.extend(Self::load_from_directory(&mesh_path)?);

        Ok(configs)
    }

    /// Loads configuration files from a directory, each paired with its file path
    fn load_from_directory(dir: &Path) -> Result<Vec<(String, Config)>, ConfigError> {
        if !dir.exists() {
            return Ok(vec![]); // Skip if the directory doesn't exist
        }

        let mut configs = Vec::new();
        let read_error = |e: std::io::Error| ConfigError::InvalidProxy {
            name: "config".to_string(),
            reason: format!("Failed to read config directory '{}': {}", dir.display(), e),
        };
        for entry in fs::read_dir(dir).map_err(read_error)? {
            let entry = entry.map_err(read_error)?;
            let path = entry.path();
            if path.is_file() && path.extension().is_some_and(|ext| ext == "toml") {
                // A file that cannot be used would leave its routes missing
                // while startup succeeds, so every failure here aborts the load.
                let contents =
                    fs::read_to_string(&path).map_err(|e| ConfigError::InvalidProxy {
                        name: "config".to_string(),
                        reason: format!("Failed to read config file '{}': {}", path.display(), e),
                    })?;
                let (contents_substituted, _audit) = substitute_env_vars(&contents);
                let mut config = toml::from_str::<Config>(&contents_substituted).map_err(|e| {
                    ConfigError::InvalidProxy {
                        name: "config".to_string(),
                        reason: format!("Failed to parse config file '{}': {}", path.display(), e),
                    }
                })?;
                let file = path.to_string_lossy().to_string();
                config.record_endpoint_sources(&file);
                configs.push((file, config));
            }
        }

        Ok(configs)
    }

    /// Merges multiple configurations into a single base configuration
    ///
    /// Fails if two files define the same `[authentications]` key. A later
    /// file silently replacing a credential would send the wrong one upstream.
    fn merge_configs(
        mut base: Config,
        base_path: &str,
        additional: Vec<(String, Config)>,
    ) -> Result<Config, ConfigError> {
        let mut authentication_sources: HashMap<String, String> = base
            .authentications
            .keys()
            .map(|key| (key.clone(), base_path.to_string()))
            .collect();
        for (file, config) in additional {
            Self::merge_authentications(
                &mut base.authentications,
                &mut authentication_sources,
                &file,
                config.authentications,
            )?;
            // Extend fields loaded from per-file configs
            base.provider.extend(config.provider);
            base.network.extend(config.network);
            base.endpoints.extend(config.endpoints);
            base.endpoint_sources.extend(config.endpoint_sources);
            base.backends.extend(config.backends);
            // Debug log pipelines being merged
            for (name, pipeline) in &config.pipelines {
                tracing::debug!(
                    "Merging pipeline '{}': left_chain={:?}, right_chain={:?}",
                    name,
                    pipeline.middleware.left_chain(),
                    pipeline.middleware.right_chain()
                );
            }
            base.pipelines.extend(config.pipelines);
            // base.transforms.extend(config.transforms);
            base.targets.extend(config.targets);
            base.peers.extend(config.peers);
            // Merge middleware instances
            base.middleware.extend(config.middleware);
            // Merge middleware registries if provided
            base.middleware_types.extend(config.middleware_types);
            // Merge services if provided
            base.services.extend(config.services);
            // Merge policies and rules
            base.policies.extend(config.policies);
            base.rules.extend(config.rules);
            // Merge mesh configurations
            base.mesh.extend(config.mesh);
            base.ingress.extend(config.ingress);
            base.egress.extend(config.egress);
            base.remote_ingress.extend(config.remote_ingress);
        }

        // Extract nested mesh ingress/egress from pipelines to top-level
        base.extract_pipeline_mesh();

        Ok(base)
    }

    /// Adds one file's authentication definitions, failing on a key that an
    /// earlier file already defined. `sources` maps each key to its file.
    fn merge_authentications(
        authentications: &mut HashMap<String, AuthenticationDefinition>,
        sources: &mut HashMap<String, String>,
        file: &str,
        incoming: HashMap<String, AuthenticationDefinition>,
    ) -> Result<(), ConfigError> {
        for (key, auth_def) in incoming {
            if let Some(existing_file) = sources.get(&key) {
                // Overlapping folder settings (for example pipelines_path and
                // transforms_path naming the same folder) read a file twice.
                // That is the same definition, not a second one.
                if Self::is_same_file(existing_file, file) {
                    continue;
                }
                return Err(ConfigError::InvalidProxy {
                    name: "config".to_string(),
                    reason: format!(
                        "Authentication '{}' is defined in both '{}' and '{}'. Each key in [authentications] must be defined once",
                        escape_control_chars(&key),
                        escape_control_chars(existing_file),
                        escape_control_chars(file)
                    ),
                });
            }
            sources.insert(key.clone(), file.to_string());
            authentications.insert(key, auth_def);
        }
        Ok(())
    }

    /// True when two paths name the same file. Falls back to comparing the
    /// strings when a path cannot be resolved.
    fn is_same_file(first: &str, second: &str) -> bool {
        match (fs::canonicalize(first), fs::canonicalize(second)) {
            (Ok(first), Ok(second)) => first == second,
            _ => first == second,
        }
    }

    /// Extract nested mesh ingress/egress definitions from pipelines to top-level config.
    /// This allows the DSL format `[pipelines.my_pipeline.mesh.ingress.my_ingress]` to be
    /// promoted to the top-level `ingress` and `egress` maps for validation and routing.
    fn extract_pipeline_mesh(&mut self) {
        for (pipeline_name, pipeline) in &self.pipelines {
            // Extract ingress definitions
            let extracted_ingress = pipeline.extract_ingress(pipeline_name);
            for (name, ingress) in extracted_ingress {
                if self.ingress.contains_key(&name) {
                    tracing::warn!(
                        "Ingress '{}' from pipeline '{}' conflicts with existing ingress, skipping",
                        name,
                        pipeline_name
                    );
                } else {
                    tracing::debug!(
                        "Extracted ingress '{}' from pipeline '{}'",
                        name,
                        pipeline_name
                    );
                    self.ingress.insert(name, ingress);
                }
            }

            // Extract egress definitions
            let extracted_egress = pipeline.extract_egress(pipeline_name);
            for (name, egress) in extracted_egress {
                if self.egress.contains_key(&name) {
                    tracing::warn!(
                        "Egress '{}' from pipeline '{}' conflicts with existing egress, skipping",
                        name,
                        pipeline_name
                    );
                } else {
                    tracing::debug!(
                        "Extracted egress '{}' from pipeline '{}'",
                        name,
                        pipeline_name
                    );
                    self.egress.insert(name, egress);
                }
            }
        }
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        self.validate_proxy()?;
        self.validate_logging()?;
        self.validate_providers()?;
        self.validate_runbeam()?;
        self.validate_networks()?;
        self.validate_management()?;
        self.validate_services()?;
        self.validate_middleware_types()?;
        self.validate_middleware()?;
        self.validate_pipelines()?;
        self.validate_endpoints()?;
        self.validate_routes()?;
        self.validate_backends()?;
        self.validate_dimse_dcmtk_listeners()?;
        self.validate_dimse_study_collection()?;
        self.validate_targets()?;
        self.validate_peers()?;
        self.validate_storage()?;
        self.validate_mesh()?;

        Ok(())
    }

    fn validate_proxy(&self) -> Result<(), ConfigError> {
        // Validate basic proxy config
        self.proxy
            .validate()
            .map_err(|e| ConfigError::InvalidProxy {
                name: self.proxy.effective_id().to_string(),
                reason: e,
            })?;

        // Enforce required environment variables (Harmony DSL 1.9.0)
        for var in &self.proxy.required_env_vars {
            if std::env::var(var).is_err() {
                return Err(ConfigError::InvalidProxy {
                    name: self.proxy.effective_id().to_string(),
                    reason: format!("Missing required environment variable: {}", var),
                });
            }
        }
        Ok(())
    }

    fn validate_logging(&self) -> Result<(), ConfigError> {
        self.logging
            .validate()
            .map_err(|e| ConfigError::InvalidProxy {
                name: "logging".to_string(),
                reason: e,
            })
    }

    fn validate_providers(&self) -> Result<(), ConfigError> {
        for (name, provider) in &self.provider {
            provider
                .validate(name)
                .map_err(|e| ConfigError::InvalidProvider {
                    name: name.clone(),
                    reason: e,
                })?;
        }
        Ok(())
    }

    fn validate_runbeam(&self) -> Result<(), ConfigError> {
        // Log deprecation warning if legacy [runbeam] section is used
        if self.runbeam.enabled && !self.provider.contains_key("runbeam") {
            tracing::warn!(
                "Deprecated [runbeam] section in config. Migrate to [provider.runbeam] format."
            );
        }

        self.runbeam
            .validate()
            .map_err(|e| ConfigError::InvalidProxy {
                name: "runbeam".to_string(),
                reason: e,
            })
    }

    fn validate_networks(&self) -> Result<(), ConfigError> {
        use crate::models::network::config::TcpConfig;

        for (name, network) in &self.network {
            if network.interface.trim().is_empty() {
                return Err(ConfigError::InvalidNetwork {
                    name: name.clone(),
                    reason: "interface is empty".to_string(),
                });
            }

            // When WireGuard is enabled, ensure there is a valid TCP bind port configured.
            if network.enable_wireguard {
                let effective_tcp: TcpConfig = network.tcp_config.clone().unwrap_or_default();
                if effective_tcp.bind_port == 0 {
                    return Err(ConfigError::InvalidNetwork {
                        name: name.clone(),
                        reason: "invalid bind port for Wireguard".to_string(),
                    });
                }
            }

            // Basic sanity checks for HTTP/3 configuration, if present.
            if let Some(http3) = &network.http3 {
                if http3.bind_address.trim().is_empty() {
                    return Err(ConfigError::InvalidNetwork {
                        name: name.clone(),
                        reason: "http3.bind_address is empty".to_string(),
                    });
                }
                if http3.bind_port == 0 {
                    return Err(ConfigError::InvalidNetwork {
                        name: name.clone(),
                        reason: "http3.bind_port must be non-zero".to_string(),
                    });
                }
                if http3.cert_path.trim().is_empty() {
                    return Err(ConfigError::InvalidNetwork {
                        name: name.clone(),
                        reason: "http3.cert_path is empty".to_string(),
                    });
                }
                if http3.key_path.trim().is_empty() {
                    return Err(ConfigError::InvalidNetwork {
                        name: name.clone(),
                        reason: "http3.key_path is empty".to_string(),
                    });
                }

                // Validate cert file exists and is readable
                let cert_path = std::path::Path::new(&http3.cert_path);
                if !cert_path.exists() {
                    return Err(ConfigError::InvalidNetwork {
                        name: name.clone(),
                        reason: format!("http3.cert_path '{}' does not exist", http3.cert_path),
                    });
                }
                if !cert_path.is_file() {
                    return Err(ConfigError::InvalidNetwork {
                        name: name.clone(),
                        reason: format!("http3.cert_path '{}' is not a file", http3.cert_path),
                    });
                }

                // Validate key file exists and is readable
                let key_path = std::path::Path::new(&http3.key_path);
                if !key_path.exists() {
                    return Err(ConfigError::InvalidNetwork {
                        name: name.clone(),
                        reason: format!("http3.key_path '{}' does not exist", http3.key_path),
                    });
                }
                if !key_path.is_file() {
                    return Err(ConfigError::InvalidNetwork {
                        name: name.clone(),
                        reason: format!("http3.key_path '{}' is not a file", http3.key_path),
                    });
                }
            }
        }
        Ok(())
    }

    fn validate_pipelines(&self) -> Result<(), ConfigError> {
        for (name, pipeline) in &self.pipelines {
            // Warn and skip if networks are empty or do not match
            if pipeline.networks.is_empty() {
                tracing::warn!(
                    "Pipeline '{}' has no associated networks, skipping validation",
                    name
                );
                continue;
            }
            let is_network_matched = pipeline
                .networks
                .iter()
                .any(|network| self.network.contains_key(network));
            if !is_network_matched {
                tracing::warn!(
                    "Pipeline '{}' does not match any network, skipping validation",
                    name
                );
                continue;
            }

            // Warn and skip if backends are unresolved
            let unresolved_pipeline_backends: Vec<&String> = pipeline
                .backends
                .iter()
                .filter(|b| self.unresolved_backends.contains(*b))
                .collect();
            if !unresolved_pipeline_backends.is_empty() {
                tracing::warn!(
                    "Pipeline '{}' references unresolved backends {:?}, skipping pipeline",
                    name,
                    unresolved_pipeline_backends
                );
                continue;
            }

            // Warn and skip if endpoints are empty or do not match
            if pipeline.endpoints.is_empty() {
                tracing::warn!(
                    "Pipeline '{}' has no endpoints defined, skipping validation",
                    name
                );
                continue;
            }
            for endpoint in &pipeline.endpoints {
                if !self.endpoints.contains_key(endpoint) {
                    return Err(ConfigError::InvalidPipeline {
                        name: name.clone(),
                        reason: format!("unknown endpoint '{}'", endpoint),
                    });
                }
            }

            // Warn if middleware is empty
            if pipeline.middleware.is_empty() {
                tracing::warn!("Pipeline '{}' has no middleware configured", name);
            }
        }
        Ok(())
    }

    /// Reject DIMSE ports served by DCMTK `storescp` when any pipeline on
    /// that port has `ip_allow` or `ip_deny` rules.
    ///
    /// `storescp` binds every interface and runs no admission check, so it
    /// takes the port for every listener on it, in any network, and would
    /// admit peers the rules refuse.
    fn validate_dimse_dcmtk_listeners(&self) -> Result<(), ConfigError> {
        use crate::adapters::dimse::{all_listener_groups, dcmtk_ip_rule_conflict};

        for dcmtk in &all_listener_groups(self) {
            let Some((trigger, _)) = dcmtk.dcmtk_trigger() else {
                continue;
            };
            if let Some(reason) = dcmtk_ip_rule_conflict(self, dcmtk) {
                return Err(match &trigger.backend_name {
                    Some(backend) => ConfigError::InvalidBackend {
                        name: backend.clone(),
                        reason,
                    },
                    None => ConfigError::InvalidEndpoint {
                        name: trigger.endpoint_name.clone(),
                        reason,
                    },
                });
            }
        }
        Ok(())
    }

    /// Check the C-STORE study collection settings (ADR 0002).
    ///
    /// - DCMTK `storescp` must not serve a port with a `store_unit = "study"`
    ///   endpoint, because it runs no pipeline and collects nothing.
    /// - A pipeline has at most one study-mode endpoint, because the
    ///   collector folder is per pipeline.
    /// - A pipeline that uses `dimse_to_jmix` needs a study-mode endpoint.
    ///   The middleware packages a collected study, and no other request
    ///   carries one.
    fn validate_dimse_study_collection(&self) -> Result<(), ConfigError> {
        use crate::adapters::dimse::study_collector::root_name;
        use crate::adapters::dimse::{
            all_listener_groups, dcmtk_study_conflict, study_store_route_conflict,
        };
        use crate::models::services::types::dicom_scp::{parse_store_unit, StoreUnit};

        for group in &all_listener_groups(self) {
            if let Some(reason) = dcmtk_study_conflict(self, group) {
                let name = group
                    .dcmtk_trigger()
                    .map(|(trigger, _)| trigger.endpoint_name.clone())
                    .unwrap_or_default();
                return Err(ConfigError::InvalidEndpoint { name, reason });
            }
            if let Some(reason) = study_store_route_conflict(group) {
                let name = group
                    .endpoints
                    .iter()
                    .find(|ep| ep.store_unit_is_study())
                    .map(|ep| ep.endpoint_name.clone())
                    .unwrap_or_default();
                return Err(ConfigError::InvalidEndpoint { name, reason });
            }
        }

        // Study pipelines whose collector folders would be the same folder.
        let mut roots: HashMap<String, &String> = HashMap::new();

        let mut names: Vec<&String> = self.pipelines.keys().collect();
        names.sort();
        for name in names {
            let pipeline = &self.pipelines[name];
            let study_endpoints: Vec<&String> = pipeline
                .endpoints
                .iter()
                .filter(|ep| {
                    self.endpoints.get(*ep).is_some_and(|endpoint| {
                        endpoint.service.eq_ignore_ascii_case("dicom_scp")
                            && matches!(
                                parse_store_unit(
                                    endpoint.options.as_ref().unwrap_or(&DEFAULT_OPTIONS)
                                ),
                                Ok(StoreUnit::Study(_))
                            )
                    })
                })
                .collect();
            if study_endpoints.len() > 1 {
                return Err(ConfigError::InvalidPipeline {
                    name: name.clone(),
                    reason: format!(
                        "endpoints {:?} both set store_unit = \"study\". A pipeline can collect studies \
                         from one dicom_scp endpoint only",
                        study_endpoints
                    ),
                });
            }

            let uses_middleware = |wanted: &str| {
                pipeline
                    .middleware
                    .left_chain()
                    .into_iter()
                    .chain(pipeline.middleware.right_chain())
                    .any(|mw| {
                        let middleware_type = self
                            .middleware
                            .get(&mw)
                            .map_or(mw.as_str(), |m| m.middleware_type.as_str());
                        middleware_type.eq_ignore_ascii_case(wanted)
                    })
            };
            let uses_dimse_to_jmix = uses_middleware("dimse_to_jmix");

            if !study_endpoints.is_empty() {
                let root = root_name(name).map_err(|e| ConfigError::InvalidPipeline {
                    name: name.clone(),
                    reason: format!("the study collection folder cannot be named: {}", e),
                })?;
                if let Some(other) = roots.insert(root.clone(), name) {
                    return Err(ConfigError::InvalidPipeline {
                        name: name.clone(),
                        reason: format!(
                            "pipelines '{}' and '{}' would share the study collection folder \
                             dimse-studies/{}. Rename one of them",
                            other, name, root
                        ),
                    });
                }

                // A study run carries the study folder, not one instance, so a
                // consumer of the local instance would have nothing to read.
                let part10_storage = pipeline.backends.iter().any(|b| {
                    self.backends.get(b).is_some_and(|backend| {
                        backend.service.eq_ignore_ascii_case("storage")
                            && backend
                                .options
                                .as_ref()
                                .and_then(|o| o.get("content"))
                                .and_then(|v| v.as_str())
                                .is_some_and(|c| c.eq_ignore_ascii_case("dicom_part10"))
                    })
                });
                if part10_storage || uses_middleware("dicom_to_dicomweb") {
                    return Err(ConfigError::InvalidPipeline {
                        name: name.clone(),
                        reason: "a store_unit = \"study\" pipeline runs once per study, so it \
                                 has no single C-STORE instance. A storage backend with \
                                 content = \"dicom_part10\" and dicom_to_dicomweb need one. \
                                 Use store_unit = \"instance\" for this pipeline"
                            .to_string(),
                    });
                }
            }
            if uses_dimse_to_jmix && study_endpoints.is_empty() {
                return Err(ConfigError::InvalidPipeline {
                    name: name.clone(),
                    reason: "middleware dimse_to_jmix packages a collected study, so the pipeline \
                             needs a dicom_scp endpoint with store_unit = \"study\" and \
                             enable_store = true. See docs/migrations/20261122-dimse-to-jmix-study-collection.md"
                        .to_string(),
                });
            }
        }
        Ok(())
    }

    fn validate_endpoints(&self) -> Result<(), ConfigError> {
        for (name, endpoint) in &self.endpoints {
            // Check if service type is allowed as endpoint
            match endpoint.service.to_lowercase().as_str() {
                "dicom_scu" => {
                    return Err(ConfigError::InvalidEndpoint {
                        name: name.clone(),
                        reason: "Service 'dicom_scu' cannot be used as an endpoint. Use 'dicom_scp' for DICOM endpoints.".to_string(),
                    });
                }
                // "dicom" is allowed for backward compatibility (maps to dicom_scu)
                // but should only be used as a backend, not endpoint
                "dicom" => {
                    return Err(ConfigError::InvalidEndpoint {
                        name: name.clone(),
                        reason: "Service 'dicom' (legacy name) cannot be used as an endpoint. Use 'dicom_scp' for DICOM endpoints.".to_string(),
                    });
                }
                _ => {}
            }

            if let Some(limit) = endpoint.max_body_size {
                if limit < crate::config::proxy_config::MIN_MAX_BODY_SIZE {
                    return Err(ConfigError::InvalidEndpoint {
                        name: name.clone(),
                        reason: format!(
                            "max_body_size must be at least {} bytes, got {}",
                            crate::config::proxy_config::MIN_MAX_BODY_SIZE,
                            limit
                        ),
                    });
                }
            }

            let service =
                endpoint
                    .resolve_service()
                    .map_err(|err| ConfigError::InvalidEndpoint {
                        name: name.clone(),
                        reason: err,
                    })?;

            let options = endpoint.options.as_ref().unwrap_or(&DEFAULT_OPTIONS);
            service
                .validate(options)
                .map_err(|err| ConfigError::InvalidEndpoint {
                    name: name.clone(),
                    reason: format!("Service validation failed: {:?}", err),
                })?;
        }
        Ok(())
    }

    /// Reject networks whose HTTP routes cannot all be served.
    ///
    /// Endpoints may overlap; the most specific one wins (see
    /// `router::route_table`). Two endpoints with routes of the same shape,
    /// whatever their methods, or a path that is not a valid route pattern,
    /// fail the load here so the router never meets them at startup or on
    /// reload.
    fn validate_routes(&self) -> Result<(), ConfigError> {
        let mut networks: Vec<&String> = self.network.keys().collect();
        networks.sort();
        for network in networks {
            let (_, problems) = RouteTable::build(self, network);
            if !problems.is_empty() {
                // Report each endpoint (or pair of endpoints) once, not once
                // for each of its routes.
                let mut reported = Vec::new();
                let mut messages = Vec::new();
                for problem in &problems {
                    let owners = problem.owners();
                    if !reported.contains(&owners) {
                        reported.push(owners);
                        messages.push(problem.to_string());
                    }
                }
                let reason = messages.join("; ");
                return Err(ConfigError::InvalidNetwork {
                    name: network.clone(),
                    reason,
                });
            }
        }
        Ok(())
    }

    fn validate_backends(&self) -> Result<(), ConfigError> {
        for (name, backend) in &self.backends {
            // Checked before any skip below. A backend that fails `validate`
            // only logs a WARN, which would leave a broken operation limit
            // loaded and failing every request (AURA-2757).
            Self::validate_allowed_operations(name, backend)?;

            // Skip validation for backends with unresolved targets
            if self.unresolved_backends.contains(name) {
                tracing::debug!("Skipping validation for unresolved backend '{}'", name);
                continue;
            }

            // Check if service type is allowed as backend
            match backend.service.to_lowercase().as_str() {
                "dicom_scp" => {
                    return Err(ConfigError::InvalidBackend {
                        name: name.clone(),
                        reason: "Service 'dicom_scp' cannot be used as a backend. Use 'dicom_scu' for DICOM backends.".to_string(),
                    });
                }
                _ => {}
            }

            // Try to resolve the backend service; if it fails, warn and skip validation
            let service = match backend.resolve_service() {
                Ok(svc) => svc,
                Err(err) => {
                    tracing::warn!(
                        "Skipping backend '{}' due to service resolution error: {}",
                        name,
                        err
                    );
                    continue;
                }
            };

            let options = backend.options.as_ref().unwrap_or(&DEFAULT_OPTIONS);
            if let Err(err) = service.validate(options) {
                tracing::warn!(
                    "Skipping backend '{}' due to validation error: {:?}",
                    name,
                    err
                );
                continue;
            }
        }
        Ok(())
    }

    /// Rejects an invalid `allowed_operations` option on a DICOM backend.
    ///
    /// The option limits which DIMSE operations a client can run, so a
    /// mistake in it fails the load instead of being skipped.
    fn validate_allowed_operations(
        name: &str,
        backend: &crate::models::backends::backends::Backend,
    ) -> Result<(), ConfigError> {
        use crate::models::services::types::dicom::{
            parse_allowed_operations, supported_operations,
        };
        let Some(supported) = supported_operations(&backend.service) else {
            return Ok(());
        };
        let options = backend.options.as_ref().unwrap_or(&DEFAULT_OPTIONS);
        match parse_allowed_operations(options, &backend.service, supported) {
            Ok(_) => Ok(()),
            Err(ConfigError::InvalidEndpoint { reason, .. }) => Err(ConfigError::InvalidBackend {
                name: name.to_string(),
                reason,
            }),
            Err(other) => Err(other),
        }
    }

    /// Rejects middleware instances that cannot be built from their options.
    ///
    /// Middleware are built per request, so without this check a bad instance
    /// passes load and reload and then fails every request.
    fn validate_middleware(&self) -> Result<(), ConfigError> {
        use crate::models::middleware::middleware::{
            validate_middleware_instance, validate_middleware_type_reference,
        };

        for (name, instance) in &self.middleware {
            validate_middleware_instance(name, instance, self).map_err(|reason| {
                ConfigError::InvalidMiddleware {
                    name: name.clone(),
                    reason,
                }
            })?;
        }

        // Pipeline names with no [middleware.<name>] block are built by type
        // name with empty options; check those the same way.
        let type_references: std::collections::BTreeSet<String> = self
            .pipelines
            .values()
            .flat_map(|p| {
                p.middleware
                    .left_chain()
                    .into_iter()
                    .chain(p.middleware.right_chain())
            })
            .filter(|name| !self.middleware.contains_key(name))
            .collect();
        for name in &type_references {
            validate_middleware_type_reference(name, self).map_err(|reason| {
                ConfigError::InvalidMiddleware {
                    name: name.clone(),
                    reason,
                }
            })?;
        }
        self.validate_request_only_middleware_placement()
    }

    /// Rejects split pipelines that list a request-only middleware only in
    /// the `right` chain.
    ///
    /// Each type in [`REQUEST_ONLY_MIDDLEWARE_TYPES`] enforces something in
    /// `left()` and does nothing in `right()`. Listed only in `right`, it
    /// would load and then enforce nothing: no authentication, path filter,
    /// policy or mesh token check.
    fn validate_request_only_middleware_placement(&self) -> Result<(), ConfigError> {
        // Sorted so the same bad config always reports the same pipeline.
        let mut pipeline_names: Vec<&String> = self.pipelines.keys().collect();
        pipeline_names.sort();

        for pipeline_name in pipeline_names {
            let PipelineMiddleware::Split { left, right } =
                &self.pipelines[pipeline_name].middleware
            else {
                continue;
            };
            for name in right.iter().filter(|name| !left.contains(name)) {
                let resolved = self.resolve_middleware_type(name).map_err(|reason| {
                    ConfigError::InvalidPipeline {
                        name: pipeline_name.clone(),
                        reason,
                    }
                })?;
                let Some(type_name) = resolved else {
                    continue;
                };
                if REQUEST_ONLY_MIDDLEWARE_TYPES
                    .iter()
                    .any(|request_only| type_name.eq_ignore_ascii_case(request_only))
                {
                    return Err(ConfigError::InvalidPipeline {
                        name: pipeline_name.clone(),
                        reason: format!(
                            "middleware '{}' (type '{}') works only on requests and is listed \
                             only in the right (response) chain, where it has no effect. List \
                             it in the left chain so it runs before the backend is called",
                            name, type_name
                        ),
                    });
                }
            }
        }
        Ok(())
    }

    /// Returns the canonical type of the middleware a pipeline name builds.
    ///
    /// A name resolves to its `[middleware.<name>]` block when one exists.
    /// Otherwise it is built as a type, so a bare `path_filter` counts. The
    /// type is looked up in the extension registry, as request handling does,
    /// so case differences such as `Mesh_Auth` and aliases such as
    /// `jwt_auth` resolve the same way here as at runtime. Returns `None`
    /// when no middleware factory matches. Such a name is skipped here and
    /// fails when request handling builds the pipeline. An extension
    /// `AuthProvider`, which request handling falls back to, also returns
    /// `None` and so is not checked.
    fn resolve_middleware_type(&self, name: &str) -> Result<Option<String>, String> {
        let type_name = self
            .middleware
            .get(name)
            .map(|instance| instance.middleware_type.as_str())
            .unwrap_or(name);

        crate::extensions::registry::initialize_builtin_factories_sync();
        let registry = crate::extensions::get_registry();
        let reg = registry
            .read()
            .map_err(|e| format!("Failed to acquire read lock on registry: {}", e))?;
        Ok(reg
            .find_middleware_factory(type_name)
            .map(|factory| factory.type_name().to_string()))
    }

    fn validate_targets(&self) -> Result<(), ConfigError> {
        for (name, target) in &self.targets {
            target.validate().map_err(|e| ConfigError::InvalidTarget {
                name: name.clone(),
                reason: e,
            })?;
        }
        Ok(())
    }

    fn validate_peers(&self) -> Result<(), ConfigError> {
        for (name, peer) in &self.peers {
            peer.validate().map_err(|e| ConfigError::InvalidPeer {
                name: name.clone(),
                reason: e,
            })?;
        }
        Ok(())
    }

    fn validate_services(&self) -> Result<(), ConfigError> {
        // @todo
        Ok(())
    }

    fn validate_middleware_types(&self) -> Result<(), ConfigError> {
        use crate::models::middleware::middleware::builtin_middleware_types;

        for (name, middleware_config) in &self.middleware_types {
            // Basic validation - could be extended
            if middleware_config.module.is_empty() {
                // Built-in middleware, validate that it exists
                let name_lower = name.to_lowercase();
                if !builtin_middleware_types().contains(&name_lower.as_str()) {
                    return Err(ConfigError::InvalidMiddleware {
                        name: name.clone(),
                        reason: format!("Unknown built-in middleware type: {}", name),
                    });
                }
            }
        }
        Ok(())
    }

    fn validate_management(&self) -> Result<(), ConfigError> {
        self.management
            .validate()
            .map_err(|err| ConfigError::InvalidManagement { reason: err })
    }

    fn validate_storage(&self) -> Result<(), ConfigError> {
        match self.storage.backend.as_str() {
            "filesystem" => {
                // Validate filesystem backend options
                if let Some(path) = self.storage.options.get("path") {
                    if let Some(path_str) = path.as_str() {
                        if path_str.trim().is_empty() {
                            return Err(ConfigError::InvalidStorage {
                                backend: self.storage.backend.clone(),
                                reason: "Storage path cannot be empty".to_string(),
                            });
                        }
                    } else {
                        return Err(ConfigError::InvalidStorage {
                            backend: self.storage.backend.clone(),
                            reason: "Storage path must be a string".to_string(),
                        });
                    }
                }
                // Path is optional and defaults to "./tmp"
                Ok(())
            }
            _ => Err(ConfigError::InvalidStorage {
                backend: self.storage.backend.clone(),
                reason: format!("Unsupported storage backend: {}", self.storage.backend),
            }),
        }
    }

    fn validate_mesh(&self) -> Result<(), ConfigError> {
        // Validate mesh ingress definitions
        for (name, ingress) in &self.ingress {
            ingress
                .validate()
                .map_err(|e| ConfigError::InvalidMeshIngress {
                    name: name.clone(),
                    reason: e,
                })?;

            // Verify ingress references a valid pipeline
            let pipeline = self.pipelines.get(&ingress.pipeline).ok_or_else(|| {
                ConfigError::InvalidMeshIngress {
                    name: name.clone(),
                    reason: format!("Ingress references unknown pipeline '{}'", ingress.pipeline),
                }
            })?;

            // If endpoint override is specified, verify it belongs to the pipeline
            if let Some(ref ep) = ingress.endpoint {
                if !pipeline.endpoints.contains(ep) {
                    return Err(ConfigError::InvalidMeshIngress {
                        name: name.clone(),
                        reason: format!(
                            "Ingress endpoint override '{}' not in pipeline '{}'",
                            ep, ingress.pipeline
                        ),
                    });
                }
            } else if pipeline.endpoints.is_empty() {
                return Err(ConfigError::InvalidMeshIngress {
                    name: name.clone(),
                    reason: format!(
                        "Pipeline '{}' has no endpoints for ingress fallback",
                        ingress.pipeline
                    ),
                });
            }
        }

        // Validate mesh egress definitions
        for (name, egress) in &self.egress {
            egress
                .validate()
                .map_err(|e| ConfigError::InvalidMeshEgress {
                    name: name.clone(),
                    reason: e,
                })?;

            // Verify egress references a valid pipeline
            let pipeline = self.pipelines.get(&egress.pipeline).ok_or_else(|| {
                ConfigError::InvalidMeshEgress {
                    name: name.clone(),
                    reason: format!("Egress references unknown pipeline '{}'", egress.pipeline),
                }
            })?;

            // If backend override is specified, verify it belongs to the pipeline
            if let Some(ref be) = egress.backend {
                if !pipeline.backends.contains(be) {
                    return Err(ConfigError::InvalidMeshEgress {
                        name: name.clone(),
                        reason: format!(
                            "Egress backend override '{}' not in pipeline '{}'",
                            be, egress.pipeline
                        ),
                    });
                }
            } else if pipeline.backends.is_empty() {
                return Err(ConfigError::InvalidMeshEgress {
                    name: name.clone(),
                    reason: format!(
                        "Pipeline '{}' has no backends for egress fallback",
                        egress.pipeline
                    ),
                });
            }
        }

        // Validate mesh definitions
        for (name, mesh) in &self.mesh {
            mesh.validate().map_err(|e| ConfigError::InvalidMesh {
                name: name.clone(),
                reason: e,
            })?;

            // For Runbeam provider, mesh id should be explicitly set
            if mesh.provider == crate::models::mesh::config::MeshProvider::Runbeam
                && mesh.id.is_none()
            {
                tracing::warn!(
                    "Runbeam mesh '{}' does not have 'id' field set. Sync config from Runbeam Cloud to populate the id.",
                    name
                );
            }

            // Verify all mesh ingress references
            for ingress_ref in &mesh.ingress {
                self.validate_mesh_ingress_reference(name, ingress_ref)?;
            }

            // Verify all mesh egress references
            for egress_ref in &mesh.egress {
                self.validate_mesh_egress_reference(name, egress_ref)?;
            }
        }

        Ok(())
    }

    /// Validate a mesh ingress reference.
    /// Supports both local names and provider-based references.
    /// Missing ingress items are logged as warnings and do not cause validation to fail.
    fn validate_mesh_ingress_reference(
        &self,
        mesh_name: &str,
        reference: &str,
    ) -> Result<(), ConfigError> {
        use crate::config::resource_reference::ParsedReference;

        // Parse the reference
        let parsed = match ParsedReference::parse(reference) {
            Ok(p) => p,
            Err(e) => {
                return Err(ConfigError::InvalidMesh {
                    name: mesh_name.to_string(),
                    reason: format!("Invalid ingress reference '{}': {}", reference, e),
                });
            }
        };

        // For local references, verify the resource exists locally
        if parsed.is_local() {
            if let Some(local_name) = parsed.local_name() {
                // Check local ingress and remote_ingress maps
                if !self.ingress.contains_key(local_name)
                    && !self.remote_ingress.contains_key(local_name)
                {
                    tracing::warn!(
                        "Mesh '{}' references missing local ingress '{}' (not found in ingress or remote_ingress)",
                        mesh_name, local_name
                    );
                }
            }
        } else {
            // Remote reference - verify the provider exists
            if self.get_provider(&parsed.provider).is_none() {
                tracing::warn!(
                    "Mesh '{}' references missing remote ingress '{}' with unknown provider '{}'",
                    mesh_name,
                    reference,
                    parsed.provider
                );
            } else {
                // Remote references will be resolved at runtime
                tracing::debug!(
                    "Mesh '{}' has remote ingress reference '{}' (provider: {})",
                    mesh_name,
                    reference,
                    parsed.provider
                );
            }
        }

        Ok(())
    }

    /// Validate a mesh egress reference.
    /// Supports both local names and provider-based references.
    /// Missing egress items are logged as warnings and do not cause validation to fail.
    fn validate_mesh_egress_reference(
        &self,
        mesh_name: &str,
        reference: &str,
    ) -> Result<(), ConfigError> {
        use crate::config::resource_reference::ParsedReference;

        // Parse the reference
        let parsed = match ParsedReference::parse(reference) {
            Ok(p) => p,
            Err(e) => {
                return Err(ConfigError::InvalidMesh {
                    name: mesh_name.to_string(),
                    reason: format!("Invalid egress reference '{}': {}", reference, e),
                });
            }
        };

        // For local references, verify the resource exists locally
        if parsed.is_local() {
            if let Some(local_name) = parsed.local_name() {
                if !self.egress.contains_key(local_name) {
                    tracing::warn!(
                        "Mesh '{}' references missing local egress '{}'",
                        mesh_name,
                        local_name
                    );
                }
            }
        } else {
            // Remote reference - verify the provider exists
            if self.get_provider(&parsed.provider).is_none() {
                tracing::warn!(
                    "Mesh '{}' references missing remote egress '{}' with unknown provider '{}'",
                    mesh_name,
                    reference,
                    parsed.provider
                );
            } else {
                // Remote references will be resolved at runtime
                tracing::debug!(
                    "Mesh '{}' has remote egress reference '{}' (provider: {})",
                    mesh_name,
                    reference,
                    parsed.provider
                );
            }
        }

        Ok(())
    }
}

#[derive(Debug)]
pub enum ConfigError {
    InvalidProxy { name: String, reason: String },
    InvalidProvider { name: String, reason: String },
    InvalidTarget { name: String, reason: String },
    InvalidPeer { name: String, reason: String },
    InvalidManagement { reason: String },
    InvalidEndpoint { name: String, reason: String },
    InvalidBackend { name: String, reason: String },
    InvalidNetwork { name: String, reason: String },
    InvalidPipeline { name: String, reason: String },
    InvalidMiddleware { name: String, reason: String },
    InvalidStorage { backend: String, reason: String },
    InvalidMesh { name: String, reason: String },
    InvalidMeshIngress { name: String, reason: String },
    InvalidMeshEgress { name: String, reason: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_primary_provider_default() {
        // Default config has primary_provider = "runbeam"
        // but without explicit provider config, it falls back to legacy runbeam check
        let config = Config::default();
        assert_eq!(config.proxy.primary_provider, "runbeam");

        // Legacy runbeam is disabled by default, so get_primary_provider returns None
        // unless runbeam.enabled is true or explicit provider.runbeam exists
        let primary = config.get_primary_provider();
        assert!(primary.is_none());
    }

    #[test]
    fn test_get_primary_provider_with_explicit_provider() {
        let mut config = Config::default();
        config.provider.insert(
            "runbeam".to_string(),
            ProviderConfig {
                api: Some("https://api.runbeam.cloud".to_string()),
                poll_interval_secs: 60,
            },
        );

        let primary = config.get_primary_provider();
        assert!(primary.is_some());
        let p = primary.unwrap();
        assert_eq!(p.api, Some("https://api.runbeam.cloud".to_string()));
        assert_eq!(p.poll_interval_secs, 60);
    }

    #[test]
    fn test_get_primary_provider_local() {
        let mut config = Config::default();
        config.proxy.primary_provider = "local".to_string();

        // "local" is always available implicitly
        let primary = config.get_primary_provider();
        assert!(primary.is_some());
        let p = primary.unwrap();
        assert!(p.api.is_none());
        assert_eq!(p.poll_interval_secs, 0); // Local has no polling
    }

    #[test]
    fn test_primary_poll_interval() {
        let mut config = Config::default();
        config.provider.insert(
            "runbeam".to_string(),
            ProviderConfig {
                api: Some("https://api.runbeam.cloud".to_string()),
                poll_interval_secs: 45,
            },
        );

        let interval = config.primary_poll_interval();
        assert!(interval.is_some());
        assert_eq!(interval.unwrap(), std::time::Duration::from_secs(45));
    }

    #[test]
    fn test_primary_poll_interval_disabled() {
        let mut config = Config::default();
        config.provider.insert(
            "runbeam".to_string(),
            ProviderConfig {
                api: Some("https://api.runbeam.cloud".to_string()),
                poll_interval_secs: 0, // Polling disabled
            },
        );

        let interval = config.primary_poll_interval();
        assert!(interval.is_none());
    }

    #[test]
    fn test_primary_poll_interval_local() {
        let mut config = Config::default();
        config.proxy.primary_provider = "local".to_string();

        // Local provider has poll_interval_secs = 0
        let interval = config.primary_poll_interval();
        assert!(interval.is_none());
    }

    #[test]
    fn test_primary_api_base_url() {
        let mut config = Config::default();
        config.provider.insert(
            "runbeam".to_string(),
            ProviderConfig {
                api: Some("https://custom.api.com".to_string()),
                poll_interval_secs: 30,
            },
        );

        let url = config.primary_api_base_url();
        assert_eq!(url, "https://custom.api.com");
    }

    #[test]
    fn test_primary_api_base_url_fallback() {
        let config = Config::default();
        // No provider configured, falls back to default
        let url = config.primary_api_base_url();
        assert_eq!(url, "https://api.runbeam.cloud");
    }

    #[test]
    fn test_is_cloud_enabled_with_legacy_runbeam() {
        let mut config = Config::default();
        config.runbeam.enabled = true;

        assert!(config.is_cloud_enabled());
    }

    #[test]
    fn test_is_cloud_enabled_with_provider() {
        let mut config = Config::default();
        config.provider.insert(
            "runbeam".to_string(),
            ProviderConfig {
                api: Some("https://api.runbeam.cloud".to_string()),
                poll_interval_secs: 30,
            },
        );

        assert!(config.is_cloud_enabled());
    }

    #[test]
    fn test_is_cloud_enabled_local() {
        let mut config = Config::default();
        config.proxy.primary_provider = "local".to_string();

        // Local provider is not remote, so cloud is not enabled
        assert!(!config.is_cloud_enabled());
    }

    #[test]
    fn test_is_cloud_enabled_disabled_polling() {
        let mut config = Config::default();
        config.provider.insert(
            "runbeam".to_string(),
            ProviderConfig {
                api: Some("https://api.runbeam.cloud".to_string()),
                poll_interval_secs: 0, // Polling disabled
            },
        );

        // Has remote API but polling is disabled
        assert!(!config.is_cloud_enabled());
    }

    fn config_with_pipeline(middleware: PipelineMiddleware) -> Config {
        let mut config = Config::default();
        config.middleware.insert(
            "mesh_in".to_string(),
            MiddlewareInstance {
                middleware_type: "mesh_auth".to_string(),
                authentication: None,
                options: HashMap::new(),
            },
        );
        config.middleware.insert(
            "logger".to_string(),
            MiddlewareInstance {
                middleware_type: "log_dump".to_string(),
                authentication: None,
                options: HashMap::new(),
            },
        );
        config.pipelines.insert(
            "api".to_string(),
            Pipeline {
                description: String::new(),
                networks: vec![],
                endpoints: vec![],
                backends: vec![],
                middleware,
                mesh: crate::models::pipelines::config::PipelineMesh::default(),
            },
        );
        config
    }

    fn split(left: &[&str], right: &[&str]) -> PipelineMiddleware {
        PipelineMiddleware::Split {
            left: left.iter().map(|s| s.to_string()).collect(),
            right: right.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn assert_rejects_right_only(config: &Config, middleware_name: &str) {
        match config.validate_request_only_middleware_placement() {
            Err(ConfigError::InvalidPipeline { name, reason }) => {
                assert_eq!(name, "api");
                assert!(
                    reason.contains(&format!("'{}'", middleware_name))
                        && reason.contains("right (response) chain"),
                    "unexpected reason: {}",
                    reason
                );
            }
            other => panic!("expected InvalidPipeline, got {:?}", other),
        }
    }

    #[test]
    fn mesh_auth_instance_only_in_right_chain_is_rejected() {
        let config = config_with_pipeline(split(&["logger"], &["mesh_in"]));
        assert_rejects_right_only(&config, "mesh_in");
    }

    #[test]
    fn bare_mesh_auth_type_only_in_right_chain_is_rejected() {
        let config = config_with_pipeline(split(&[], &["mesh_auth"]));
        assert_rejects_right_only(&config, "mesh_auth");
    }

    #[test]
    fn mixed_case_mesh_auth_instance_type_only_in_right_chain_is_rejected() {
        // The registry looks types up case-insensitively, so "Mesh_Auth"
        // builds a mesh_auth at runtime and must be caught here too.
        let mut config = config_with_pipeline(split(&[], &["mesh_in"]));
        config
            .middleware
            .get_mut("mesh_in")
            .unwrap()
            .middleware_type = "Mesh_Auth".to_string();
        assert_rejects_right_only(&config, "mesh_in");
    }

    #[test]
    fn mixed_case_bare_mesh_auth_only_in_right_chain_is_rejected() {
        let config = config_with_pipeline(split(&[], &["MESH_AUTH"]));
        assert_rejects_right_only(&config, "MESH_AUTH");
    }

    #[test]
    fn mesh_auth_placement_reports_first_pipeline_by_name() {
        let mut config = config_with_pipeline(split(&[], &["mesh_in"]));
        let mut later = config.pipelines["api"].clone();
        later.middleware = split(&[], &["mesh_in"]);
        config.pipelines.insert("zz_later".to_string(), later);
        // "api" sorts before "zz_later", so it is always the one reported.
        for _ in 0..5 {
            assert_rejects_right_only(&config, "mesh_in");
        }
    }

    #[test]
    fn mesh_auth_in_both_chains_is_accepted() {
        let config = config_with_pipeline(split(&["mesh_in"], &["logger", "mesh_in"]));
        config
            .validate_request_only_middleware_placement()
            .expect("placement should be accepted");
    }

    #[test]
    fn mesh_auth_only_in_left_chain_is_accepted() {
        let config = config_with_pipeline(split(&["mesh_in"], &["logger"]));
        config
            .validate_request_only_middleware_placement()
            .expect("placement should be accepted");
    }

    #[test]
    fn mesh_auth_in_list_format_is_accepted() {
        let config = config_with_pipeline(PipelineMiddleware::List(vec!["mesh_in".to_string()]));
        config
            .validate_request_only_middleware_placement()
            .expect("placement should be accepted");
    }

    #[test]
    fn other_middleware_only_in_right_chain_is_accepted() {
        let config = config_with_pipeline(split(&[], &["logger"]));
        config
            .validate_request_only_middleware_placement()
            .expect("placement should be accepted");
    }

    #[test]
    fn instance_named_mesh_auth_with_other_type_is_accepted_in_right_chain() {
        // The name resolves to its block, so the block's type decides.
        let mut config = config_with_pipeline(split(&[], &["mesh_auth"]));
        config.middleware.insert(
            "mesh_auth".to_string(),
            MiddlewareInstance {
                middleware_type: "log_dump".to_string(),
                authentication: None,
                options: HashMap::new(),
            },
        );
        config
            .validate_request_only_middleware_placement()
            .expect("placement should be accepted");
    }

    fn with_instance(mut config: Config, name: &str, middleware_type: &str) -> Config {
        config.middleware.insert(
            name.to_string(),
            MiddlewareInstance {
                middleware_type: middleware_type.to_string(),
                authentication: None,
                options: HashMap::new(),
            },
        );
        config
    }

    fn assert_rejects_right_only_with_type(
        config: &Config,
        middleware_name: &str,
        type_name: &str,
    ) {
        assert_rejects_right_only(config, middleware_name);
        let Err(ConfigError::InvalidPipeline { reason, .. }) =
            config.validate_request_only_middleware_placement()
        else {
            unreachable!("assert_rejects_right_only checked the error variant");
        };
        assert!(
            reason.contains(&format!("type '{}'", type_name)),
            "reason should name type '{}': {}",
            type_name,
            reason
        );
    }

    #[test]
    fn request_only_instances_only_in_right_chain_are_rejected() {
        // (instance type as written, canonical registry type in the error)
        let cases = [
            ("path_filter", "path_filter"),
            ("policies", "policies"),
            ("basic_auth", "basic_auth"),
            ("jwt_auth", "jwtauth"),
            ("jwtauth", "jwtauth"),
            ("JWT_Auth", "jwtauth"),
            ("mesh_auth", "mesh_auth"),
        ];
        for (written, canonical) in cases {
            let config = with_instance(
                config_with_pipeline(split(&["logger"], &["guard"])),
                "guard",
                written,
            );
            assert_rejects_right_only_with_type(&config, "guard", canonical);
        }
    }

    // In a full load, these bare types fail their own option checks first
    // (for example a missing `rules`), so this covers the placement check on
    // its own. tests/request_only_middleware_placement.rs covers full loads.
    #[test]
    fn bare_request_only_types_only_in_right_chain_are_rejected() {
        for (bare, canonical) in [
            ("path_filter", "path_filter"),
            ("policies", "policies"),
            ("basic_auth", "basic_auth"),
            ("jwt_auth", "jwtauth"),
        ] {
            let config = config_with_pipeline(split(&[], &[bare]));
            assert_rejects_right_only_with_type(&config, bare, canonical);
        }
    }

    #[test]
    fn request_only_middleware_in_both_chains_is_accepted() {
        let config = with_instance(
            config_with_pipeline(split(&["guard"], &["logger", "guard"])),
            "guard",
            "path_filter",
        );
        config
            .validate_request_only_middleware_placement()
            .expect("placement should be accepted");
    }

    #[test]
    fn response_capable_middleware_only_in_right_chain_is_accepted() {
        for middleware_type in ["transform", "log_dump", "webhook", "dicom_to_dicomweb"] {
            let config = with_instance(
                config_with_pipeline(split(&[], &["resp"])),
                "resp",
                middleware_type,
            );
            config
                .validate_request_only_middleware_placement()
                .unwrap_or_else(|e| panic!("{} should be accepted: {:?}", middleware_type, e));
        }
    }

    #[test]
    fn unknown_middleware_type_only_in_right_chain_is_skipped() {
        let config = config_with_pipeline(split(&[], &["no_such_type"]));
        config
            .validate_request_only_middleware_placement()
            .expect("unknown types are skipped here and fail at request time");
    }
}
