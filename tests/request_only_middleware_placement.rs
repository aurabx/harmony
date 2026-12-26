//! Config-load tests for request-only middleware placement (AURA-2663).
//!
//! Each middleware here is fully configured, so it passes its own option
//! checks and the placement check is what decides the outcome.

use harmony::config::config::{Config, ConfigError};

fn load_config_from_str(toml: &str) -> Result<Config, ConfigError> {
    let config: Config = toml::from_str(toml).expect("TOML parse error");
    config.validate()?;
    Ok(config)
}

const BASE: &str = r#"
    [proxy]
    id = "request-only-placement-test"
    log_level = "info"
    store_dir = "/tmp"

    [network.default]
    enable_wireguard = false
    interface = "wg0"

    [network.default.http]
    bind_address = "127.0.0.1"
    bind_port = 8080

    [authentications.test-jwt]
    id = "test-jwt"
    method = "jwt"
    [authentications.test-jwt.options]
    use_hs256 = true
    hs256_secret = "test-secret-key"
    issuer = "https://auth.example.com/"
    audience = "test-api"
    leeway_secs = 60
    public_key_path = ""

    [endpoints.http_in]
    service = "http"
    [endpoints.http_in.options]
    path_prefix = "/api"

    [backends.echo_backend]
    service = "echo"
    [backends.echo_backend.options]
    path_prefix = "/echo"

    [services.http]
    module = ""

    [services.echo]
    module = ""

    [middleware.logger]
    type = "log_dump"

    [middleware.path_guard]
    type = "path_filter"
    [middleware.path_guard.options]
    rules = [{ allow = "/public" }, { deny = "/{*rest}" }]

    [middleware.basic_guard]
    type = "basic_auth"
    [middleware.basic_guard.options]
    username = "u1"
    password = "p1"

    [middleware.jwt_guard]
    type = "jwt_auth"
    authentication = "test-jwt"
"#;

fn config_with_middleware(middleware: &str) -> String {
    format!(
        r#"{}
    [pipelines.core]
    description = "placement test"
    networks = ["default"]
    endpoints = ["http_in"]
    backends = ["echo_backend"]
    middleware = {}
"#,
        BASE, middleware
    )
}

#[test]
fn fully_configured_middleware_in_left_chain_loads() {
    let toml = config_with_middleware(
        r#"{ left = ["path_guard", "basic_guard", "jwt_guard"], right = ["logger"] }"#,
    );
    load_config_from_str(&toml).expect("left placement should load");
}

#[test]
fn request_only_middleware_only_in_right_chain_fails_load() {
    for (name, type_name) in [
        ("path_guard", "path_filter"),
        ("basic_guard", "basic_auth"),
        ("jwt_guard", "jwtauth"),
    ] {
        let toml =
            config_with_middleware(&format!(r#"{{ left = ["logger"], right = ["{}"] }}"#, name));
        match load_config_from_str(&toml) {
            Err(ConfigError::InvalidPipeline {
                name: pipeline,
                reason,
            }) => {
                assert_eq!(pipeline, "core");
                assert!(
                    reason.contains(&format!("'{}'", name))
                        && reason.contains(&format!("type '{}'", type_name))
                        && reason.contains("right (response) chain"),
                    "unexpected reason for {}: {}",
                    name,
                    reason
                );
            }
            other => panic!(
                "expected InvalidPipeline for {}, got {:?}",
                name,
                other.map(|_| ())
            ),
        }
    }
}

#[test]
fn request_only_middleware_in_both_chains_loads() {
    let toml = config_with_middleware(r#"{ left = ["path_guard"], right = ["path_guard"] }"#);
    load_config_from_str(&toml).expect("placement in both chains should load");
}
