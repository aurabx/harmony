//! A `dicom_scp` endpoint with `store_unit = "study"` collects a study's
//! C-STOREs, answers each one, then runs its pipeline once for the study:
//! `dimse_to_jmix` packages the study and `jmix_backend` sends the ZIP.
//!
//! The upstream is a local axum server. A `webhook` on the outgoing chain
//! reports to the same server, which proves the response travelled back
//! through the pipeline.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::routing::post;
use axum::Router;
use harmony::config::config::Config;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod helpers;
use helpers::ScpTestHarness;

fn dcmtk_available() -> bool {
    std::process::Command::new("storescu")
        .arg("--version")
        .output()
        .is_ok()
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind port");
    listener.local_addr().unwrap().port()
}

/// One request the upstream received.
#[derive(Clone)]
struct Received {
    path: String,
    headers: HeaderMap,
    body: Bytes,
    at: Instant,
}

#[derive(Clone, Default)]
struct Upstream {
    uploads: Arc<Mutex<Vec<Received>>>,
    hooks: Arc<Mutex<Vec<Instant>>>,
}

async fn upload(
    State(upstream): State<Upstream>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, &'static str) {
    upstream.uploads.lock().unwrap().push(Received {
        path: uri.path().to_string(),
        headers,
        body,
        at: Instant::now(),
    });
    (StatusCode::OK, "{\"id\":\"received\"}")
}

async fn hook(State(upstream): State<Upstream>) -> StatusCode {
    upstream.hooks.lock().unwrap().push(Instant::now());
    StatusCode::OK
}

async fn start_upstream() -> (u16, Upstream) {
    let upstream = Upstream::default();
    let app = Router::new()
        .route("/api/jmix", post(upload))
        .route("/hook", post(hook))
        .with_state(upstream.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (port, upstream)
}

fn config(storage: &Path, scp_port: u16, upstream_port: u16) -> Config {
    config_with(storage, scp_port, upstream_port, "")
}

/// The study pipeline config, with `extra_scp_options` added to the
/// `dicom_scp` endpoint.
fn config_with(
    storage: &Path,
    scp_port: u16,
    upstream_port: u16,
    extra_scp_options: &str,
) -> Config {
    let toml = format!(
        r#"
        [proxy]
        id = "dimse-study-jmix-test"

        [storage]
        backend = "filesystem"
        [storage.options]
        path = "{storage}"

        [network.default]
        enable_wireguard = false
        interface = "wg0"
        [network.default.http]
        bind_address = "127.0.0.1"
        bind_port = 0

        [authentications.upstream_token]
        id = "upstream_token"
        method = "bearer"
        [authentications.upstream_token.options]
        token = "study-test-token"

        [pipelines.study]
        networks = ["default"]
        endpoints = ["scp"]
        backends = ["upstream"]
        middleware.left = ["to_jmix"]
        middleware.right = ["report"]

        [endpoints.scp]
        service = "dicom_scp"
        [endpoints.scp.options]
        local_aet = "HARMONY_SCP"
        bind_addr = "127.0.0.1"
        port = {scp_port}
        enable_echo = true
        enable_store = true
        store_unit = "study"
        study_idle_ms = 500
        {extra_scp_options}

        [middleware.to_jmix]
        type = "dimse_to_jmix"
        [middleware.to_jmix.options]
        skip_hashing = true

        [middleware.report]
        type = "webhook"
        [middleware.report.options]
        endpoint = "http://127.0.0.1:{upstream_port}/hook"
        apply = "right"

        [backends.upstream]
        service = "jmix_backend"
        authentication = "upstream_token"
        [backends.upstream.options]
        base_url = "http://127.0.0.1:{upstream_port}"
        path_prefix = "/api"

        [services.dicom_scp]
        module = ""

        [services.jmix_backend]
        module = ""
        "#,
        storage = storage.display(),
    );
    let mut config: Config = toml::from_str(&toml).expect("TOML parse error");
    harmony::config::resolution::resolve_references(&mut config).expect("resolve references");
    config.validate().expect("valid config");
    config
}

fn sample_instance() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("samples/dicom/study_1/series_1/CT.1.1.dcm")
}

/// A copy of the sample instance in `dir` with a new SOP Instance UID, so
/// it is a second instance of the same study.
fn second_instance(dir: &Path) -> PathBuf {
    use dicom_core::{DataElement, PrimitiveValue, VR};
    use dicom_dictionary_std::tags;

    let uid = format!("2.25.{}", uuid::Uuid::new_v4().as_u128());
    let mut object = dicom_object::open_file(sample_instance()).expect("open the sample");
    object.put(DataElement::new(
        tags::SOP_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(uid.as_str()),
    ));
    object.update_meta(|meta| meta.media_storage_sop_instance_uid = uid.clone());
    let path = dir.join("second.dcm");
    object
        .write_to_file(&path)
        .expect("write the second instance");
    path
}

async fn storescu(port: u16, files: &[PathBuf]) -> std::process::ExitStatus {
    tokio::process::Command::new("storescu")
        .args(["-aet", "TEST_SCU", "-aec", "HARMONY_SCP", "127.0.0.1"])
        .arg(port.to_string())
        .args(files)
        .status()
        .await
        .expect("run storescu")
}

async fn wait_for<T>(timeout: Duration, mut check: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = check() {
            return Some(value);
        }
        if Instant::now() > deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
#[serial_test::serial]
async fn a_collected_study_is_sent_once_through_the_backend() {
    if !dcmtk_available() {
        eprintln!("Skipping test: storescu (DCMTK) not available");
        return;
    }

    let storage = tempfile::tempdir().expect("storage");
    let scp_port = free_port();
    let (upstream_port, upstream) = start_upstream().await;
    let mut harness =
        ScpTestHarness::new(config(storage.path(), scp_port, upstream_port), "default");
    harness.start().await.expect("start test harness");

    let status = storescu(scp_port, &[sample_instance()]).await;
    let answered_at = Instant::now();
    assert!(
        status.success(),
        "the C-STORE must be answered with success"
    );
    assert!(
        upstream.uploads.lock().unwrap().is_empty(),
        "the C-STORE is answered before the study is sent"
    );

    let received = wait_for(Duration::from_secs(20), || {
        upstream.uploads.lock().unwrap().first().cloned()
    })
    .await
    .expect("the study reaches the upstream");
    assert!(received.at > answered_at);
    assert_eq!(received.path, "/api/jmix");
    assert_eq!(
        received
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok()),
        Some("Bearer study-test-token")
    );
    assert_eq!(
        received
            .headers
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/zip")
    );
    let archive = zip::ZipArchive::new(std::io::Cursor::new(received.body.to_vec()))
        .expect("the body opens as a ZIP");
    assert!(archive.len() > 0, "the ZIP holds the package");

    wait_for(Duration::from_secs(10), || {
        (!upstream.hooks.lock().unwrap().is_empty()).then_some(())
    })
    .await
    .expect("the outgoing chain ran");

    // The claim is removed after the successful run.
    let claims = storage
        .path()
        .join("dimse-studies")
        .join("study")
        .join(".claimed");
    wait_for(Duration::from_secs(5), || {
        std::fs::read_dir(&claims)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(false)
            .then_some(())
    })
    .await
    .expect("the claim is removed");
    assert_eq!(upstream.uploads.lock().unwrap().len(), 1, "sent once");

    harness.shutdown().await.expect("shutdown harness");
}

/// Two instances of one study, sent in one association, become one upload.
#[tokio::test]
#[serial_test::serial]
async fn two_instances_of_a_study_become_one_upload() {
    if !dcmtk_available() {
        eprintln!("Skipping test: storescu (DCMTK) not available");
        return;
    }

    let storage = tempfile::tempdir().expect("storage");
    let input = tempfile::tempdir().expect("input");
    let scp_port = free_port();
    let (upstream_port, upstream) = start_upstream().await;
    let mut harness =
        ScpTestHarness::new(config(storage.path(), scp_port, upstream_port), "default");
    harness.start().await.expect("start test harness");

    let files = [sample_instance(), second_instance(input.path())];
    assert!(storescu(scp_port, &files).await.success());

    let received = wait_for(Duration::from_secs(20), || {
        upstream.uploads.lock().unwrap().first().cloned()
    })
    .await
    .expect("the study reaches the upstream");
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(received.body.to_vec()))
        .expect("the body opens as a ZIP");
    let dicom_entries = (0..archive.len())
        .filter(|&i| {
            archive
                .by_index(i)
                .map(|entry| entry.name().is_ok_and(|name| name.ends_with(".dcm")))
                .unwrap_or(false)
        })
        .count();
    assert_eq!(dicom_entries, 2, "both instances are in the one package");

    // Give a second upload time to show up, then check there is none.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(upstream.uploads.lock().unwrap().len(), 1, "one upload");

    harness.shutdown().await.expect("shutdown harness");
}

/// A study at `study_max_instances` refuses the next instance with 0xA700
/// (Refused: Out of Resources), and the sender keeps that instance.
#[tokio::test]
#[serial_test::serial]
async fn a_full_study_refuses_the_next_instance_with_out_of_resources() {
    if !dcmtk_available() {
        eprintln!("Skipping test: storescu (DCMTK) not available");
        return;
    }

    let storage = tempfile::tempdir().expect("storage");
    let input = tempfile::tempdir().expect("input");
    let scp_port = free_port();
    let (upstream_port, upstream) = start_upstream().await;
    let mut harness = ScpTestHarness::new(
        config_with(
            storage.path(),
            scp_port,
            upstream_port,
            "study_max_instances = 1",
        ),
        "default",
    );
    harness.start().await.expect("start test harness");

    let refused = second_instance(input.path());
    let output = tokio::process::Command::new("storescu")
        .args(["-d", "-aet", "TEST_SCU", "-aec", "HARMONY_SCP", "127.0.0.1"])
        .arg(scp_port.to_string())
        .arg(sample_instance())
        .arg(&refused)
        .output()
        .await
        .expect("run storescu");
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
    .to_lowercase();

    assert!(
        log.contains("0xa700"),
        "storescu should see 0xA700 for the second instance: {log}"
    );
    assert_eq!(
        log.matches("0xa700").count(),
        1,
        "only the second instance is refused: {log}"
    );

    // The sender was not told the instance is stored, so it keeps it, and
    // Harmony did not store it: the study goes upstream with one instance.
    assert!(refused.is_file(), "the sender keeps the refused instance");
    let received = wait_for(Duration::from_secs(20), || {
        upstream.uploads.lock().unwrap().first().cloned()
    })
    .await
    .expect("the study reaches the upstream");
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(received.body.to_vec()))
        .expect("the body opens as a ZIP");
    let dicom_entries = (0..archive.len())
        .filter(|&i| {
            archive
                .by_index(i)
                .is_ok_and(|entry| entry.name().is_ok_and(|name| name.ends_with(".dcm")))
        })
        .count();
    assert_eq!(dicom_entries, 1, "the refused instance is not in the study");

    harness.shutdown().await.expect("shutdown harness");
}
