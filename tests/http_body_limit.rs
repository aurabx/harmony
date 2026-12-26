//! The HTTP adapter enforces `proxy.content_limits.max_body_size`, and an
//! endpoint's own `max_body_size` overrides it.
//!
//! Bodies used to be read with no limit, so one large request could hold
//! gigabytes of memory. Linear: AURA-2664.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use harmony::config::config::Config;
use std::sync::Arc;
use tower::ServiceExt;

const GLOBAL_LIMIT: usize = 2048;
const BIG_ENDPOINT_LIMIT: usize = 8192;

/// Two echo endpoints: `/small` uses the global limit, `/big` overrides it.
fn config_toml(global_limit: usize) -> String {
    format!(
        r#"
        [proxy]
        id = "http-body-limit-test"

        [proxy.content_limits]
        max_body_size = {global_limit}

        [network.default]
        enable_wireguard = false
        interface = "wg0"

        [network.default.http]
        bind_address = "127.0.0.1"
        bind_port = 8080

        [pipelines.core]
        networks = ["default"]
        endpoints = ["small_in", "big_in"]
        backends = ["echo_backend"]
        middleware = []

        [endpoints.small_in]
        service = "http"
        [endpoints.small_in.options]
        path_prefix = "/small"

        [endpoints.big_in]
        service = "http"
        max_body_size = {BIG_ENDPOINT_LIMIT}
        [endpoints.big_in.options]
        path_prefix = "/big"

        [backends.echo_backend]
        service = "echo"

        [services.http]
        module = ""
        [services.echo]
        module = ""
        "#
    )
}

fn parse_config(toml: &str) -> Arc<Config> {
    let config: Config = toml::from_str(toml).expect("TOML parse error");
    config.validate().expect("valid config");
    Arc::new(config)
}

async fn build_app(global_limit: usize) -> Router {
    let config = parse_config(&config_toml(global_limit));
    harmony::globals::set_config(config.clone());
    harmony::router::build_network_router(config, "default").await
}

/// POST a body with a correct `Content-Length`.
async fn post_sized(app: &Router, path: &str, len: usize) -> StatusCode {
    let req = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/octet-stream")
        .header("content-length", len.to_string())
        .body(Body::from(vec![b'a'; len]))
        .unwrap();
    app.clone().oneshot(req).await.unwrap().status()
}

/// POST a body as a stream of chunks with no `Content-Length`, as a chunked
/// upload would arrive.
async fn post_chunked(app: &Router, path: &str, chunks: usize, chunk_len: usize) -> StatusCode {
    let parts: Vec<Result<Vec<u8>, std::io::Error>> =
        (0..chunks).map(|_| Ok(vec![b'a'; chunk_len])).collect();
    let req = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/octet-stream")
        .body(Body::from_stream(futures_util::stream::iter(parts)))
        .unwrap();
    app.clone().oneshot(req).await.unwrap().status()
}

#[tokio::test]
#[serial_test::serial]
async fn body_at_the_global_limit_is_accepted() {
    let app = build_app(GLOBAL_LIMIT).await;
    assert_eq!(
        post_sized(&app, "/small/x", GLOBAL_LIMIT).await,
        StatusCode::OK
    );
}

#[tokio::test]
#[serial_test::serial]
async fn body_over_the_global_limit_gets_413() {
    let app = build_app(GLOBAL_LIMIT).await;
    assert_eq!(
        post_sized(&app, "/small/x", GLOBAL_LIMIT + 1).await,
        StatusCode::PAYLOAD_TOO_LARGE
    );
}

#[tokio::test]
#[serial_test::serial]
async fn chunked_body_over_the_limit_gets_413_without_content_length() {
    let app = build_app(GLOBAL_LIMIT).await;
    assert_eq!(
        post_chunked(&app, "/small/x", 3, 1000).await,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(
        post_chunked(&app, "/small/x", 2, 1000).await,
        StatusCode::OK
    );
}

#[tokio::test]
#[serial_test::serial]
async fn endpoint_override_raises_the_limit_for_that_endpoint_only() {
    let app = build_app(GLOBAL_LIMIT).await;
    assert_eq!(post_sized(&app, "/big/x", 5000).await, StatusCode::OK);
    assert_eq!(
        post_sized(&app, "/big/x", BIG_ENDPOINT_LIMIT + 1).await,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(
        post_sized(&app, "/small/x", 5000).await,
        StatusCode::PAYLOAD_TOO_LARGE
    );
}

#[tokio::test]
#[serial_test::serial]
async fn reloaded_global_limit_applies_to_the_next_request() {
    let app = build_app(GLOBAL_LIMIT).await;
    assert_eq!(
        post_sized(&app, "/small/x", 4000).await,
        StatusCode::PAYLOAD_TOO_LARGE
    );

    // A reload publishes a new config; the running router reads it per request.
    harmony::globals::set_config(parse_config(&config_toml(4096)));
    assert_eq!(post_sized(&app, "/small/x", 4000).await, StatusCode::OK);
}

/// A streaming pipeline also buffers the request body, so it is held to the
/// same limit. The upstream is never reached.
#[tokio::test]
#[serial_test::serial]
async fn streaming_pipeline_body_over_the_limit_gets_413() {
    let toml = config_toml(GLOBAL_LIMIT)
        .replace(
            "[backends.echo_backend]\n        service = \"echo\"",
            "[backends.echo_backend]\n        service = \"http_streaming_backend\"\n        [backends.echo_backend.options]\n        base_url = \"http://127.0.0.1:9\"",
        )
        .replace(
            "[services.echo]",
            "[services.http_streaming_backend]\n        module = \"\"\n        [services.echo]",
        );
    assert!(
        toml.contains("http_streaming_backend\"\n"),
        "streaming backend not substituted"
    );
    let config = parse_config(&toml);
    harmony::globals::set_config(config.clone());
    let app = harmony::router::build_network_router(config, "default").await;
    assert_eq!(
        post_sized(&app, "/small/x", GLOBAL_LIMIT + 1).await,
        StatusCode::PAYLOAD_TOO_LARGE
    );
}

#[test]
fn global_limit_below_the_minimum_is_rejected() {
    let config: Config = toml::from_str(&config_toml(1023)).expect("TOML parse error");
    let err = config.validate().expect_err("1023 bytes must be rejected");
    assert!(
        format!("{err:?}").contains("max_body_size must be at least 1024"),
        "unexpected error: {err:?}"
    );
}

#[test]
fn endpoint_limit_below_the_minimum_is_rejected() {
    let toml = config_toml(GLOBAL_LIMIT).replace(
        &format!("max_body_size = {BIG_ENDPOINT_LIMIT}"),
        "max_body_size = 100",
    );
    let config: Config = toml::from_str(&toml).expect("TOML parse error");
    let err = config.validate().expect_err("100 bytes must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("big_in") && msg.contains("max_body_size must be at least 1024"),
        "unexpected error: {msg}"
    );
}
