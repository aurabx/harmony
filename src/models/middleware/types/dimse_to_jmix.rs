//! DIMSE study → JMIX packaging middleware.
//!
//! The DIMSE adapter collects a study's C-STORE instances on disk for a
//! `dicom_scp` endpoint with `store_unit = "study"`, then runs the pipeline
//! once for the study (ADR 0002). This middleware turns that study into a
//! JMIX ZIP and makes the ZIP the request body, so the pipeline's backend
//! (normally `jmix_backend`) sends it. It holds no state and sends nothing.
//!
//! `left()` on a `Store` request with `RequestInProcess::local_study`:
//!
//! 1. Builds the package with jmix_rs into the claim's package folder, then
//!    moves it to `<storage>/jmix-store/<jmix_id>/` and indexes it with
//!    `JmixIndex`. That is the layout `jmix_builder` serves packages from.
//! 2. Sets the ZIP as the request body (`original_data = {"body_b64": ...}`)
//!    with `content-type: application/zip`.
//!
//! A failed run keeps its claim, so a retry finds `package.json` in the
//! package folder and reuses the package. A study is never built or indexed
//! twice.

use crate::globals::get_storage;
use crate::models::envelope::command::Operation;
use crate::models::envelope::envelope::{LocalStudyFolder, RequestEnvelope, ResponseEnvelope};
use crate::models::middleware::middleware::Middleware;
use crate::models::middleware::types::jmix_index::{
    current_timestamp, get_jmix_index, JmixPackageInfo,
};
use crate::utils::Error;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Options that sent the ZIP from the middleware before AURA-2419. The
/// backend sends it now, and the DIMSE adapter times the study.
const REMOVED_OPTIONS: [&str; 4] = [
    "upstream_path",
    "idle_ms",
    "sweep_interval_ms",
    "staging_subdir",
];

/// Where the removed options are explained.
const MIGRATION_NOTE: &str = "docs/migrations/20261122-dimse-to-jmix-study-collection.md";

/// The record of a package in the claim's package folder.
const PACKAGE_STATE_FILE: &str = "package.json";

/// Configuration parsed from middleware options.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DimseToJmixConfig {
    /// Skip SHA256 hashing when building the JMIX envelope.
    pub skip_hashing: bool,
    /// Skip file-listing generation when building the JMIX envelope.
    pub skip_listing: bool,
}

/// Parse middleware options into a typed config.
///
/// The options removed in AURA-2419 fail with a pointer to the migration
/// note, so an old config never loads with its upload settings ignored.
pub fn parse_config(options: &HashMap<String, Value>) -> Result<DimseToJmixConfig, String> {
    if let Some(option) = REMOVED_OPTIONS.iter().find(|o| options.contains_key(**o)) {
        return Err(format!(
            "dimse_to_jmix option '{}' was removed: the pipeline's backend now sends the \
             package, and the dicom_scp endpoint's store_unit = \"study\" collects the study. \
             See {}",
            option, MIGRATION_NOTE
        ));
    }
    Ok(DimseToJmixConfig {
        skip_hashing: bool_option(options, "skip_hashing")?,
        skip_listing: bool_option(options, "skip_listing")?,
    })
}

fn bool_option(options: &HashMap<String, Value>, name: &str) -> Result<bool, String> {
    match options.get(name) {
        None => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(other) => Err(format!("{} must be true or false, got {}", name, other)),
    }
}

/// Middleware entry point.
pub struct DimseToJmixMiddleware {
    cfg: DimseToJmixConfig,
}

impl DimseToJmixMiddleware {
    pub fn new(cfg: DimseToJmixConfig) -> Self {
        Self { cfg }
    }
}

#[async_trait]
impl Middleware for DimseToJmixMiddleware {
    async fn left(
        &self,
        mut envelope: RequestEnvelope<Value>,
    ) -> Result<RequestEnvelope<Value>, Error> {
        // Only a Store carries a study. Anything else passes through, so the
        // middleware can sit in a pipeline that also answers queries.
        let is_store = envelope
            .command
            .as_ref()
            .is_some_and(|c| c.operation == Operation::Store);
        if !is_store {
            return Ok(envelope);
        }

        // Only the DIMSE adapter's study run sets the study folder, so no
        // request body can name the folder packaged here.
        let study = envelope.in_process.local_study.clone().ok_or_else(|| {
            Error::from(
                "dimse_to_jmix: the Store request has no collected study. dimse_to_jmix needs \
                 a dicom_scp endpoint with store_unit = \"study\"",
            )
        })?;

        let cfg = self.cfg.clone();
        let package = tokio::task::spawn_blocking(move || prepare_package(&study, &cfg))
            .await
            .map_err(|e| Error::from(format!("dimse_to_jmix: packaging stopped: {}", e)))?
            .map_err(|e| Error::from(format!("dimse_to_jmix: {}", e)))?;

        let zip = tokio::fs::read(&package.zip).await.map_err(|e| {
            Error::from(format!(
                "dimse_to_jmix: read the ZIP of package {}: {}",
                package.id, e
            ))
        })?;
        tracing::debug!(
            "dimse_to_jmix: package {} is the request body ({} bytes)",
            package.id,
            zip.len()
        );

        use base64::Engine;
        envelope.original_data = serde_json::json!({
            "body_b64": base64::engine::general_purpose::STANDARD.encode(&zip),
        });
        set_zip_content_type(&mut envelope.request_details.headers);
        if let Some(target) = envelope.target_details.as_mut() {
            set_zip_content_type(&mut target.headers);
        }
        envelope
            .request_details
            .metadata
            .insert("jmix_package_id".to_string(), package.id);
        Ok(envelope)
    }

    async fn right(
        &self,
        envelope: ResponseEnvelope<Value>,
    ) -> Result<ResponseEnvelope<Value>, Error> {
        Ok(envelope)
    }
}

/// Replace any Content-Type, in any letter case, with `application/zip`.
/// The backend sends the target's headers, so the type goes there too.
fn set_zip_content_type(headers: &mut HashMap<String, String>) {
    headers.retain(|name, _| !name.eq_ignore_ascii_case("content-type"));
    headers.insert("content-type".to_string(), "application/zip".to_string());
}

/// A JMIX package in the store, ready to send.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PackageRef {
    id: String,
    zip: PathBuf,
}

/// How far packaging got for one claim. Saved in the claim's package
/// folder, so a retry continues where the last run stopped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PackageState {
    jmix_id: String,
    study_uid: String,
    indexed: bool,
}

/// Build, store and index the package for `study`, or reuse the one an
/// earlier run of the same claim made.
fn prepare_package(
    study: &LocalStudyFolder,
    cfg: &DimseToJmixConfig,
) -> Result<PackageRef, String> {
    let package_dir = study.package_dir();
    std::fs::create_dir_all(package_dir)
        .map_err(|e| format!("create the package folder: {}", e))?;
    let state_path = package_dir.join(PACKAGE_STATE_FILE);
    let store_root = jmix_store_root()?;

    let mut state = match read_state(&state_path)? {
        Some(state) => state,
        None => {
            let state = build_package(study, cfg)?;
            write_state(&state_path, &state)?;
            state
        }
    };

    let stored = store_root.join(&state.jmix_id);
    if !stored.exists() {
        let built = package_dir.join(&state.jmix_id);
        std::fs::rename(&built, &stored)
            .map_err(|e| format!("move package {} into the JMIX store: {}", state.jmix_id, e))?;
    }

    if !state.indexed {
        let index =
            get_jmix_index(&store_root).map_err(|e| format!("open the JMIX index: {}", e))?;
        index
            .index_package(&JmixPackageInfo {
                id: state.jmix_id.clone(),
                study_uid: state.study_uid.clone(),
                path: stored.to_string_lossy().to_string(),
                created_at: current_timestamp(),
            })
            .map_err(|e| format!("index package {}: {}", state.jmix_id, e))?;
        state.indexed = true;
        write_state(&state_path, &state)?;
    }

    let zip = stored.join(format!("{}.zip", state.jmix_id));
    if !zip.is_file() {
        return Err(format!("package {} has no ZIP", state.jmix_id));
    }
    Ok(PackageRef {
        id: state.jmix_id,
        zip,
    })
}

/// Build the JMIX package for `study` into `<package_dir>/<jmix_id>/`.
fn build_package(
    study: &LocalStudyFolder,
    cfg: &DimseToJmixConfig,
) -> Result<PackageState, String> {
    // A folder here without a saved state is from a build that stopped
    // before it finished. It was never stored or indexed.
    clear_unfinished_builds(study.package_dir())?;

    let mut jcfg = jmix_rs::config::Config::default();
    jcfg.sender.name = "Harmony Proxy".to_string();
    jcfg.sender.id = "org:harmony-proxy".to_string();
    jcfg.requester.name = "Harmony Proxy".to_string();
    jcfg.requester.id = "org:harmony-proxy".to_string();

    let instances = study.instances_dir().to_string_lossy().to_string();
    let builder = jmix_rs::builder::JmixBuilder::new();
    let (built, dicom_files) = builder
        .build_from_dicom_with_options(&instances, &jcfg, cfg.skip_hashing, cfg.skip_listing)
        .map_err(|e| format!("jmix_rs build: {}", e))?;

    let jmix_id = built.manifest.id.clone();
    if !is_safe_package_id(&jmix_id) {
        return Err("jmix_rs gave a package id that is not a usable folder name".to_string());
    }
    let package = study.package_dir().join(&jmix_id);
    std::fs::create_dir_all(&package)
        .map_err(|e| format!("create the folder of package {}: {}", jmix_id, e))?;
    builder
        .save_to_files_with_options(
            &built,
            &dicom_files,
            &package,
            cfg.skip_hashing,
            cfg.skip_listing,
        )
        .map_err(|e| format!("jmix_rs save: {}", e))?;

    let study_uid = built
        .metadata
        .studies
        .as_ref()
        .and_then(|s| s.study_uid.clone())
        .unwrap_or_default();
    Ok(PackageState {
        jmix_id,
        study_uid,
        indexed: false,
    })
}

/// A package id names folders in the store, so it must not hold a path.
fn is_safe_package_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn clear_unfinished_builds(package_dir: &Path) -> Result<(), String> {
    let entries =
        std::fs::read_dir(package_dir).map_err(|e| format!("list the package folder: {}", e))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("list the package folder: {}", e))?;
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            std::fs::remove_dir_all(entry.path())
                .map_err(|e| format!("remove an unfinished package build: {}", e))?;
        }
    }
    Ok(())
}

fn read_state(path: &Path) -> Result<Option<PackageState>, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| format!("decode the package state: {}", e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("read the package state: {}", e)),
    }
}

/// Replace the package state with a rename, so a crash never leaves half a
/// file.
fn write_state(path: &Path, state: &PackageState) -> Result<(), String> {
    let json = serde_json::to_vec(state).map_err(|e| format!("encode the package state: {}", e))?;
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, json).map_err(|e| format!("write the package state: {}", e))?;
    std::fs::rename(&temp, path).map_err(|e| format!("save the package state: {}", e))
}

fn jmix_store_root() -> Result<PathBuf, String> {
    let root = match get_storage() {
        Some(storage) => storage.subpath_str("jmix-store"),
        None => PathBuf::from("./tmp/jmix-store"),
    };
    std::fs::create_dir_all(&root).map_err(|e| format!("create the JMIX store: {}", e))?;
    Ok(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::globals::{reset_storage, set_storage};
    use crate::models::envelope::command::Command;
    use crate::models::envelope::envelope::TargetDetails;
    use crate::storage::{FilesystemStorage, StorageBackend};
    use serial_test::serial;
    use std::sync::Arc;

    fn create_test_storage(prefix: &str) -> Arc<FilesystemStorage> {
        let path = format!("./tmp/{}-{}", prefix, uuid::Uuid::new_v4());
        Arc::new(FilesystemStorage::new(&path).expect("test storage"))
    }

    /// A claim folder with the sample instance, as the study collector makes.
    fn claimed_study(storage: &FilesystemStorage) -> LocalStudyFolder {
        let claim = storage
            .ensure_dir_str(&format!("claims/{}", uuid::Uuid::new_v4()))
            .expect("claim dir");
        let instances = claim.join("instances");
        std::fs::create_dir_all(&instances).expect("instances dir");
        let sample =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("samples/dicom/study_1/series_1/CT.1.1.dcm");
        std::fs::copy(sample, instances.join("CT.1.1.dcm")).expect("copy sample dcm");
        LocalStudyFolder::new(instances, claim.join("package"))
    }

    fn store_envelope(study: Option<LocalStudyFolder>) -> RequestEnvelope<Value> {
        let body = serde_json::json!({"store_unit": "study", "instance_count": 1});
        let mut headers = HashMap::new();
        headers.insert("Content-Type".to_string(), "application/json".to_string());
        let mut envelope = RequestEnvelope::builder()
            .method("store")
            .uri("dimse://scp/store")
            .headers(headers.clone())
            .target_details(Some(TargetDetails {
                headers,
                ..TargetDetails::default()
            }))
            .command(Some(Command::new(Operation::Store).with_source("test")))
            .original_data(body.clone())
            .normalized_data(Some(body))
            .build()
            .expect("build envelope");
        envelope.in_process.local_study = study;
        envelope
    }

    fn package_dirs(storage: &FilesystemStorage) -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(storage.subpath_str("jmix-store")) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.path())
            .collect()
    }

    fn body_bytes(envelope: &RequestEnvelope<Value>) -> Vec<u8> {
        use base64::Engine;
        let b64 = envelope.original_data["body_b64"]
            .as_str()
            .expect("body_b64");
        base64::engine::general_purpose::STANDARD
            .decode(b64)
            .expect("base64")
    }

    #[tokio::test(flavor = "current_thread")]
    #[serial]
    async fn packages_the_study_as_a_zip_body_and_indexes_it() {
        reset_storage();
        let storage = create_test_storage("dtj-package");
        set_storage(storage.clone());
        let study = claimed_study(&storage);

        let out = DimseToJmixMiddleware::new(DimseToJmixConfig::default())
            .left(store_envelope(Some(study)))
            .await
            .expect("packaged");

        let zip = body_bytes(&out);
        assert!(zip.starts_with(b"PK"), "the body is a ZIP");
        let id = out.request_details.metadata["jmix_package_id"].clone();
        let content_types: Vec<_> = out
            .request_details
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            .collect();
        assert_eq!(content_types.len(), 1);
        assert_eq!(content_types[0].1, "application/zip");
        assert_eq!(
            out.target_details
                .as_ref()
                .unwrap()
                .headers
                .get("content-type"),
            Some(&"application/zip".to_string())
        );

        let stored = storage.subpath_str("jmix-store").join(&id);
        assert_eq!(package_dirs(&storage), vec![stored.clone()]);
        assert_eq!(
            std::fs::read(stored.join(format!("{}.zip", id))).unwrap(),
            zip
        );
        let index = get_jmix_index(&storage.subpath_str("jmix-store")).expect("index");
        assert!(index.get_by_id(&id).expect("lookup").is_some(), "indexed");
    }

    #[tokio::test(flavor = "current_thread")]
    #[serial]
    async fn a_retry_reuses_the_package() {
        reset_storage();
        let storage = create_test_storage("dtj-retry");
        set_storage(storage.clone());
        let study = claimed_study(&storage);
        let mw = DimseToJmixMiddleware::new(DimseToJmixConfig::default());

        let first = mw.left(store_envelope(Some(study.clone()))).await.unwrap();
        let second = mw.left(store_envelope(Some(study))).await.unwrap();

        assert_eq!(
            first.request_details.metadata["jmix_package_id"],
            second.request_details.metadata["jmix_package_id"]
        );
        assert_eq!(body_bytes(&first), body_bytes(&second));
        assert_eq!(package_dirs(&storage).len(), 1, "built once");
    }

    /// A request from an HTTP endpoint can carry a `Store` command and any
    /// JSON body. Without the adapter's study, nothing is packaged.
    #[tokio::test(flavor = "current_thread")]
    #[serial]
    async fn a_store_without_a_collected_study_fails() {
        reset_storage();
        let storage = create_test_storage("dtj-no-study");
        set_storage(storage.clone());

        let err = DimseToJmixMiddleware::new(DimseToJmixConfig::default())
            .left(store_envelope(None))
            .await
            .expect_err("no study");

        assert!(err.to_string().contains("no collected study"), "{err}");
        assert!(package_dirs(&storage).is_empty());
    }

    #[tokio::test]
    async fn other_operations_pass_through() {
        let mut envelope = store_envelope(None);
        envelope.command = Some(Command::new(Operation::Query));
        let before = envelope.original_data.clone();

        let out = DimseToJmixMiddleware::new(DimseToJmixConfig::default())
            .left(envelope)
            .await
            .expect("pass through");

        assert_eq!(out.original_data, before);
    }

    #[test]
    fn parse_config_rejects_the_removed_options() {
        for option in REMOVED_OPTIONS {
            let options = HashMap::from([(option.to_string(), serde_json::json!("x"))]);
            let error = parse_config(&options).expect_err("removed");
            assert!(error.contains(option), "{error}");
            assert!(error.contains(MIGRATION_NOTE), "{error}");
        }
    }

    #[test]
    fn parse_config_reads_the_build_flags() {
        let options = HashMap::from([
            ("skip_hashing".to_string(), serde_json::json!(true)),
            ("skip_listing".to_string(), serde_json::json!(false)),
        ]);
        assert_eq!(
            parse_config(&options),
            Ok(DimseToJmixConfig {
                skip_hashing: true,
                skip_listing: false,
            })
        );
        let bad = HashMap::from([("skip_hashing".to_string(), serde_json::json!("yes"))]);
        assert!(parse_config(&bad).unwrap_err().contains("skip_hashing"));
    }
}
