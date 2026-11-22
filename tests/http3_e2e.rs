//! End-to-end HTTP/3 test
//!
//! This test spins up Harmony with both HTTP and HTTP/3 listeners, generates
//! self-signed test certificates, and uses quinn + h3 client APIs to perform
//! real HTTP/3 requests.
//!
//! The test is marked #[ignore] by default since QUIC handshake timing can be
//! flaky in CI. Run it locally with: `cargo test http3_e2e -- --ignored`

use bytes::Buf;
use harmony::adapters::registry::AdapterRegistry;
use harmony::config::config::Config;
use harmony::config::Cli;
use std::fs;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;

/// Install the rustls crypto provider. Must be called before any TLS operations.
/// This is needed because multiple crypto providers (ring, aws-lc-rs) are present
/// in the dependency tree, so rustls cannot auto-select one.
fn install_crypto_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

/// Generate a self-signed certificate and private key for testing.
/// Returns (cert_pem, key_pem) as strings.
fn generate_self_signed_cert() -> (String, String) {
    // Use rcgen to generate a self-signed cert
    let subject_alt_names = vec!["localhost".to_string(), "127.0.0.1".to_string()];
    let cert = rcgen::generate_simple_self_signed(subject_alt_names)
        .expect("failed to generate self-signed cert");

    let cert_pem = cert.serialize_pem().expect("failed to serialize cert");
    let key_pem = cert.serialize_private_key_pem();

    (cert_pem, key_pem)
}

/// Create test config with HTTP and HTTP/3 listeners
fn create_http3_test_config(
    dir: &TempDir,
    http_port: u16,
    http3_port: u16,
    cert_path: &str,
    key_path: &str,
) -> String {
    create_http3_test_config_with_middleware(
        dir, http_port, http3_port, cert_path, key_path, "", "",
    )
}

/// Same as `create_http3_test_config`, but the echo pipeline runs the
/// middleware named in `middleware_list` (a TOML array body such as
/// `"ip_gate"`). `extra_toml` holds the definitions those names need.
fn create_http3_test_config_with_middleware(
    dir: &TempDir,
    http_port: u16,
    http3_port: u16,
    cert_path: &str,
    key_path: &str,
    middleware_list: &str,
    extra_toml: &str,
) -> String {
    let config_content = format!(
        r#"
[proxy]
id = "http3-test-proxy"
log_level = "debug"
pipelines_path = "pipelines"
transforms_path = "transforms"

[logging]
log_to_file = false
log_file_path = ""

[storage]
backend = "filesystem"

[storage.options]
path = "./tmp"

[network.test]
interface = "lo0"
enable_wireguard = false

[network.test.http]
bind_address = "127.0.0.1"
bind_port = {}

[network.test.http3]
bind_address = "127.0.0.1"
bind_port = {}
cert_path = "{}"
key_path = "{}"

[pipelines.echo_pipeline]
description = "Echo pipeline for HTTP/3 testing"
networks = ["test"]
endpoints = ["http_endpoint"]
backends = ["echo_backend"]
middleware = [{}]

[endpoints.http_endpoint]
service = "http"
[endpoints.http_endpoint.options]
path_prefix = "/api"

[backends.echo_backend]
service = "echo"

[services.http]
module = ""

[services.echo]
module = ""

[management]
enabled = false

{}
"#,
        http_port, http3_port, cert_path, key_path, middleware_list, extra_toml
    );

    let config_path = dir.path().join("http3-test-config.toml");
    fs::write(&config_path, config_content).expect("Failed to write test config");

    // Create required directories
    fs::create_dir_all(dir.path().join("pipelines")).ok();
    fs::create_dir_all(dir.path().join("transforms")).ok();
    fs::create_dir_all(dir.path().join("tmp")).ok();

    config_path.to_string_lossy().to_string()
}

/// Build a quinn client config that trusts our self-signed cert
fn build_client_config(cert_pem: &str) -> quinn::ClientConfig {
    use rustls::pki_types::CertificateDer;
    use rustls::RootCertStore;

    // Parse the PEM certificate
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut cert_pem.as_bytes())
        .collect::<Result<_, _>>()
        .expect("failed to parse cert PEM");

    // Create root cert store with our self-signed cert
    let mut roots = RootCertStore::empty();
    for cert in &certs {
        roots
            .add(cert.clone())
            .expect("failed to add cert to roots");
    }

    // Build rustls client config with ALPN set to h3
    let mut tls_config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls_config.alpn_protocols = vec![b"h3".to_vec()];

    // Build quinn client config
    quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls_config)
            .expect("failed to create QUIC client config"),
    ))
}

/// Perform an HTTP/3 GET request using quinn + h3
async fn http3_get(
    client_config: quinn::ClientConfig,
    addr: SocketAddr,
    path: &str,
) -> anyhow::Result<(u16, Vec<u8>)> {
    use http::{Method, Request, Version};

    // Create QUIC endpoint
    let mut endpoint = quinn::Endpoint::client("0.0.0.0:0".parse()?)?;
    endpoint.set_default_client_config(client_config);

    // Connect to server
    let connection = endpoint.connect(addr, "localhost")?.await?;

    // Create HTTP/3 connection
    let (mut driver, mut send_request) =
        h3::client::new(h3_quinn::Connection::new(connection)).await?;

    // Spawn driver task - poll_close returns ConnectionError directly on close
    let driver_handle = tokio::spawn(async move {
        let _ = futures_util::future::poll_fn(|cx| driver.poll_close(cx)).await;
    });

    // Build request
    let req = Request::builder()
        .method(Method::GET)
        .uri(format!("https://localhost{}", path))
        .version(Version::HTTP_3)
        .body(())?;

    // Send request
    let mut stream = send_request.send_request(req).await?;
    stream.finish().await?;

    // Receive response
    let resp = stream.recv_response().await?;
    let status = resp.status().as_u16();

    // Read body
    let mut body = Vec::new();
    while let Some(mut chunk) = stream.recv_data().await? {
        body.extend_from_slice(chunk.chunk());
        chunk.advance(chunk.remaining());
    }

    // Clean up
    drop(send_request);
    driver_handle.abort();
    endpoint.wait_idle().await;

    Ok((status, body))
}

/// Perform an HTTP/3 POST request with a body
async fn http3_post(
    client_config: quinn::ClientConfig,
    addr: SocketAddr,
    path: &str,
    body: &[u8],
) -> anyhow::Result<(u16, Vec<u8>)> {
    use bytes::Bytes;
    use http::{Method, Request, Version};

    // Create QUIC endpoint
    let mut endpoint = quinn::Endpoint::client("0.0.0.0:0".parse()?)?;
    endpoint.set_default_client_config(client_config);

    // Connect to server
    let connection = endpoint.connect(addr, "localhost")?.await?;

    // Create HTTP/3 connection
    let (mut driver, mut send_request) =
        h3::client::new(h3_quinn::Connection::new(connection)).await?;

    // Spawn driver task - poll_close returns ConnectionError directly on close
    let driver_handle = tokio::spawn(async move {
        let _ = futures_util::future::poll_fn(|cx| driver.poll_close(cx)).await;
    });

    // Build request
    let req = Request::builder()
        .method(Method::POST)
        .uri(format!("https://localhost{}", path))
        .version(Version::HTTP_3)
        .header("content-type", "application/json")
        .body(())?;

    // Send request with body
    let mut stream = send_request.send_request(req).await?;
    stream.send_data(Bytes::copy_from_slice(body)).await?;
    stream.finish().await?;

    // Receive response
    let resp = stream.recv_response().await?;
    let status = resp.status().as_u16();

    // Read response body
    let mut resp_body = Vec::new();
    while let Some(mut chunk) = stream.recv_data().await? {
        resp_body.extend_from_slice(chunk.chunk());
        chunk.advance(chunk.remaining());
    }

    // Clean up
    drop(send_request);
    driver_handle.abort();
    endpoint.wait_idle().await;

    Ok((status, resp_body))
}

#[tokio::test]
#[serial_test::serial]
async fn test_http3_get_request() {
    install_crypto_provider();

    // Generate self-signed cert
    let (cert_pem, key_pem) = generate_self_signed_cert();

    // Create temp directory and write cert/key
    let temp_dir = TempDir::new().unwrap();
    let cert_path = temp_dir.path().join("cert.pem");
    let key_path = temp_dir.path().join("key.pem");
    fs::write(&cert_path, &cert_pem).unwrap();
    fs::write(&key_path, &key_pem).unwrap();

    // Create config
    let http_port = 19080;
    let http3_port = 19443;
    let config_path = create_http3_test_config(
        &temp_dir,
        http_port,
        http3_port,
        cert_path.to_str().unwrap(),
        key_path.to_str().unwrap(),
    );

    // Load config and start network
    let cli = Cli::new(config_path);
    let config = Config::from_args(cli);
    let config_arc = Arc::new(config);
    harmony::globals::set_config(config_arc.clone());

    let registry = Arc::new(AdapterRegistry::new());
    registry
        .start_network("test".to_string(), config_arc.clone())
        .await
        .expect("failed to start network");

    // Give adapters time to bind
    tokio::time::sleep(Duration::from_millis(500)).await;

    // Build client config
    let client_config = build_client_config(&cert_pem);

    // Perform HTTP/3 GET request
    let addr: SocketAddr = format!("127.0.0.1:{}", http3_port).parse().unwrap();
    let result = http3_get(client_config, addr, "/api/ping").await;

    // Stop network
    registry.stop_all().await.ok();

    // Assert result
    let (status, body) = result.expect("HTTP/3 request failed");
    assert_eq!(status, 200, "Expected 200 OK");

    // Parse response body (echo backend returns JSON)
    let json: serde_json::Value = serde_json::from_slice(&body).expect("response should be JSON");
    assert_eq!(json["path"], "ping");
    assert_eq!(json["full_path"], "/api/ping");
}

#[tokio::test]
#[serial_test::serial]
async fn test_http3_post_request_with_body() {
    install_crypto_provider();

    // Generate self-signed cert
    let (cert_pem, key_pem) = generate_self_signed_cert();

    // Create temp directory and write cert/key
    let temp_dir = TempDir::new().unwrap();
    let cert_path = temp_dir.path().join("cert.pem");
    let key_path = temp_dir.path().join("key.pem");
    fs::write(&cert_path, &cert_pem).unwrap();
    fs::write(&key_path, &key_pem).unwrap();

    // Create config
    let http_port = 19081;
    let http3_port = 19444;
    let config_path = create_http3_test_config(
        &temp_dir,
        http_port,
        http3_port,
        cert_path.to_str().unwrap(),
        key_path.to_str().unwrap(),
    );

    // Load config and start network
    let cli = Cli::new(config_path);
    let config = Config::from_args(cli);
    let config_arc = Arc::new(config);
    harmony::globals::set_config(config_arc.clone());

    let registry = Arc::new(AdapterRegistry::new());
    registry
        .start_network("test".to_string(), config_arc.clone())
        .await
        .expect("failed to start network");

    // Give adapters time to bind
    tokio::time::sleep(Duration::from_millis(500)).await;

    // Build client config
    let client_config = build_client_config(&cert_pem);

    // Prepare POST body
    let post_body = serde_json::json!({"message": "hello http3"});
    let body_bytes = serde_json::to_vec(&post_body).unwrap();

    // Perform HTTP/3 POST request
    let addr: SocketAddr = format!("127.0.0.1:{}", http3_port).parse().unwrap();
    let result = http3_post(client_config, addr, "/api/echo", &body_bytes).await;

    // Stop network
    registry.stop_all().await.ok();

    // Assert result
    let (status, resp_body) = result.expect("HTTP/3 POST request failed");
    assert_eq!(status, 200, "Expected 200 OK");

    // Parse response body
    let json: serde_json::Value =
        serde_json::from_slice(&resp_body).expect("response should be JSON");
    assert_eq!(json["path"], "echo");
    assert_eq!(json["full_path"], "/api/echo");
    // The echo backend should return information about the request
    assert!(json["headers"].is_object());
}

#[tokio::test]
#[serial_test::serial]
async fn test_http3_not_found() {
    install_crypto_provider();

    // Generate self-signed cert
    let (cert_pem, key_pem) = generate_self_signed_cert();

    // Create temp directory and write cert/key
    let temp_dir = TempDir::new().unwrap();
    let cert_path = temp_dir.path().join("cert.pem");
    let key_path = temp_dir.path().join("key.pem");
    fs::write(&cert_path, &cert_pem).unwrap();
    fs::write(&key_path, &key_pem).unwrap();

    // Create config
    let http_port = 19082;
    let http3_port = 19445;
    let config_path = create_http3_test_config(
        &temp_dir,
        http_port,
        http3_port,
        cert_path.to_str().unwrap(),
        key_path.to_str().unwrap(),
    );

    // Load config and start network
    let cli = Cli::new(config_path);
    let config = Config::from_args(cli);
    let config_arc = Arc::new(config);
    harmony::globals::set_config(config_arc.clone());

    let registry = Arc::new(AdapterRegistry::new());
    registry
        .start_network("test".to_string(), config_arc.clone())
        .await
        .expect("failed to start network");

    // Give adapters time to bind
    tokio::time::sleep(Duration::from_millis(500)).await;

    // Build client config
    let client_config = build_client_config(&cert_pem);

    // Perform HTTP/3 GET request to non-existent path
    let addr: SocketAddr = format!("127.0.0.1:{}", http3_port).parse().unwrap();
    let result = http3_get(client_config, addr, "/nonexistent/path").await;

    // Stop network
    registry.stop_all().await.ok();

    // Assert result - should get 404
    let (status, _body) = result.expect("HTTP/3 request failed");
    assert_eq!(status, 404, "Expected 404 Not Found");
}

/// Policies middleware with a single `ip_allow` rule over `cidr`.
fn ip_gate_middleware_toml(cidr: &str) -> String {
    format!(
        r#"
[middleware.ip_gate]
type = "policies"
[middleware.ip_gate.options]
policies = ["ip_policy"]

[policies.ip_policy]
id = "ip_policy"
enabled = true
rules = ["ip_allow_rule"]

[rules.ip_allow_rule]
id = "ip_allow_rule"
type = "ip_allow"
weight = 100
enabled = true
[rules.ip_allow_rule.options]
ip_addresses = ["{}"]

[middleware_types.policies]
module = ""
"#,
        cidr
    )
}

/// Start a network whose pipeline is gated by an `ip_allow` rule over `cidr`,
/// send one HTTP/3 GET from 127.0.0.1, and return the status code.
async fn http3_status_behind_ip_gate(http_port: u16, http3_port: u16, cidr: &str) -> u16 {
    install_crypto_provider();

    let (cert_pem, key_pem) = generate_self_signed_cert();
    let temp_dir = TempDir::new().unwrap();
    let cert_path = temp_dir.path().join("cert.pem");
    let key_path = temp_dir.path().join("key.pem");
    fs::write(&cert_path, &cert_pem).unwrap();
    fs::write(&key_path, &key_pem).unwrap();

    let config_path = create_http3_test_config_with_middleware(
        &temp_dir,
        http_port,
        http3_port,
        cert_path.to_str().unwrap(),
        key_path.to_str().unwrap(),
        "\"ip_gate\"",
        &ip_gate_middleware_toml(cidr),
    );

    let cli = Cli::new(config_path);
    let config = Config::from_args(cli);
    let config_arc = Arc::new(config);
    harmony::globals::set_config(config_arc.clone());

    let registry = Arc::new(AdapterRegistry::new());
    registry
        .start_network("test".to_string(), config_arc.clone())
        .await
        .expect("failed to start network");

    tokio::time::sleep(Duration::from_millis(500)).await;

    let client_config = build_client_config(&cert_pem);
    let addr: SocketAddr = format!("127.0.0.1:{}", http3_port).parse().unwrap();
    let result = http3_get(client_config, addr, "/api/ping").await;

    registry.stop_all().await.ok();

    let (status, _body) = result.expect("HTTP/3 request failed");
    status
}

/// AURA-2417: the QUIC peer address reaches `remote_addr`, so a loopback
/// client passes an allowlist that contains it. Before the fix every HTTP/3
/// request failed the gate with 403 because the client IP was unknown.
#[tokio::test]
#[serial_test::serial]
async fn test_http3_ip_allow_admits_client_in_allowlist() {
    let status = http3_status_behind_ip_gate(19087, 19446, "127.0.0.1/32").await;
    assert_eq!(
        status, 200,
        "loopback client should pass a 127.0.0.1/32 allowlist"
    );
}

/// AURA-2417: the gate compares the real peer address, so a loopback client
/// is still denied by an allowlist that does not contain it.
#[tokio::test]
#[serial_test::serial]
async fn test_http3_ip_allow_denies_client_outside_allowlist() {
    let status = http3_status_behind_ip_gate(19088, 19447, "10.0.0.0/8").await;
    assert_eq!(
        status, 403,
        "loopback client should fail a 10.0.0.0/8 allowlist"
    );
}

/// Send HTTP/3 GETs to `path` until one returns `expected` or `within`
/// passes. Returns the last status seen; 0 means the request failed.
async fn poll_http3_status(
    cert_pem: &str,
    addr: SocketAddr,
    path: &str,
    expected: u16,
    within: Duration,
) -> u16 {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        let status = http3_get(build_client_config(cert_pem), addr, path)
            .await
            .map(|(status, _)| status)
            .unwrap_or(0);
        if status == expected || tokio::time::Instant::now() >= deadline {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// A reload that changes only an IP rule needs no adapter restart, so the
/// running HTTP/3 adapter must apply the new rule to the next request.
#[tokio::test]
#[serial_test::serial]
async fn test_http3_reload_applies_policy_change() {
    install_crypto_provider();
    let (http_port, http3_port) = (19089, 19448);

    let (cert_pem, key_pem) = generate_self_signed_cert();
    let temp_dir = TempDir::new().unwrap();
    let cert_path = temp_dir.path().join("cert.pem");
    let key_path = temp_dir.path().join("key.pem");
    fs::write(&cert_path, &cert_pem).unwrap();
    fs::write(&key_path, &key_pem).unwrap();
    let write_config = |cidr: &str| {
        create_http3_test_config_with_middleware(
            &temp_dir,
            http_port,
            http3_port,
            cert_path.to_str().unwrap(),
            key_path.to_str().unwrap(),
            "\"ip_gate\"",
            &ip_gate_middleware_toml(cidr),
        )
    };

    let config_path = write_config("127.0.0.1/32");
    let config = Config::from_args(Cli::new(config_path.clone()));
    let server = tokio::spawn(harmony::run_with_reload(config, Some(config_path)));
    let addr: SocketAddr = format!("127.0.0.1:{}", http3_port).parse().unwrap();

    let before = poll_http3_status(&cert_pem, addr, "/api/ping", 200, Duration::from_secs(5)).await;

    write_config("10.0.0.0/8");
    let after = poll_http3_status(&cert_pem, addr, "/api/ping", 403, Duration::from_secs(10)).await;

    server.abort();
    if let Some(registry) = harmony::globals::get_adapter_registry() {
        registry.stop_all().await.ok();
    }
    assert_eq!(
        before, 200,
        "127.0.0.1 should pass the 127.0.0.1/32 allowlist"
    );
    assert_eq!(
        after, 403,
        "after reload, 127.0.0.1 should fail the 10.0.0.0/8 allowlist"
    );
}

/// POST over HTTP/3 and return only the status. `content_length` sets the
/// header when given. Send errors are ignored: the server may answer 413 and
/// ask the client to stop before the whole body is sent.
async fn http3_post_status(
    client_config: quinn::ClientConfig,
    addr: SocketAddr,
    path: &str,
    body: &[u8],
    content_length: Option<usize>,
) -> anyhow::Result<u16> {
    use bytes::Bytes;
    use http::{Method, Request, Version};

    let mut endpoint = quinn::Endpoint::client("0.0.0.0:0".parse()?)?;
    endpoint.set_default_client_config(client_config);
    let connection = endpoint.connect(addr, "localhost")?.await?;
    let (mut driver, mut send_request) =
        h3::client::new(h3_quinn::Connection::new(connection)).await?;
    let driver_handle = tokio::spawn(async move {
        let _ = futures_util::future::poll_fn(|cx| driver.poll_close(cx)).await;
    });

    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(format!("https://localhost{}", path))
        .version(Version::HTTP_3)
        .header("content-type", "application/octet-stream");
    if let Some(len) = content_length {
        builder = builder.header("content-length", len.to_string());
    }
    let mut stream = send_request.send_request(builder.body(())?).await?;
    if stream.send_data(Bytes::copy_from_slice(body)).await.is_ok() {
        let _ = stream.finish().await;
    }
    let status = stream.recv_response().await?.status().as_u16();

    drop(send_request);
    driver_handle.abort();
    endpoint.wait_idle().await;
    Ok(status)
}

/// Global limit 2048; `/big` has its own 8192 limit. Linear: AURA-2664.
const H3_BODY_LIMIT_TOML: &str = r#"
[proxy.content_limits]
max_body_size = 2048

[pipelines.big_pipeline]
networks = ["test"]
endpoints = ["big_endpoint"]
backends = ["echo_backend"]
middleware = []

[endpoints.big_endpoint]
service = "http"
max_body_size = 8192
[endpoints.big_endpoint.options]
path_prefix = "/big"
"#;

#[tokio::test]
#[serial_test::serial]
async fn test_http3_enforces_max_body_size() {
    install_crypto_provider();
    let (cert_pem, key_pem) = generate_self_signed_cert();
    let temp_dir = TempDir::new().unwrap();
    let cert_path = temp_dir.path().join("cert.pem");
    let key_path = temp_dir.path().join("key.pem");
    fs::write(&cert_path, &cert_pem).unwrap();
    fs::write(&key_path, &key_pem).unwrap();

    let http_port = 19086;
    let http3_port = 19449;
    let config_path = create_http3_test_config_with_middleware(
        &temp_dir,
        http_port,
        http3_port,
        cert_path.to_str().unwrap(),
        key_path.to_str().unwrap(),
        "",
        H3_BODY_LIMIT_TOML,
    );
    let config_arc = Arc::new(Config::from_args(Cli::new(config_path)));
    assert_eq!(config_arc.proxy.content_limits.max_body_size, 2048);
    harmony::globals::set_config(config_arc.clone());

    let registry = Arc::new(AdapterRegistry::new());
    registry
        .start_network("test".to_string(), config_arc.clone())
        .await
        .expect("failed to start network");
    tokio::time::sleep(Duration::from_millis(500)).await;

    let addr: SocketAddr = format!("127.0.0.1:{}", http3_port).parse().unwrap();
    let client = || build_client_config(&cert_pem);
    let at_limit = http3_post_status(client(), addr, "/api/x", &[b'a'; 2048], None).await;
    let over_no_length = http3_post_status(client(), addr, "/api/x", &[b'a'; 4096], None).await;
    let over_declared =
        http3_post_status(client(), addr, "/api/x", &[b'a'; 4096], Some(4096)).await;
    let big_override = http3_post_status(client(), addr, "/big/x", &[b'a'; 4096], None).await;
    // The declared length alone must trigger 413: the body sent is small.
    let declared_only = http3_post_status(client(), addr, "/api/x", &[b'a'; 100], Some(4096)).await;
    // A body sent to an unknown path is not read, and the 404 still arrives.
    let unknown_path = http3_post_status(client(), addr, "/nowhere", &[b'a'; 4096], None).await;

    registry.stop_all().await.ok();

    assert_eq!(at_limit.expect("at-limit request failed"), 200);
    assert_eq!(over_no_length.expect("over-limit request failed"), 413);
    assert_eq!(
        over_declared.expect("declared over-limit request failed"),
        413
    );
    assert_eq!(big_override.expect("override request failed"), 200);
    assert_eq!(declared_only.expect("declared-length request failed"), 413);
    assert_eq!(unknown_path.expect("unknown-path request failed"), 404);
}
