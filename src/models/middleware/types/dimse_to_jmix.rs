//! DIMSE study → JMIX packaging middleware.
//!
//! The DIMSE adapter collects a study's C-STORE instances on disk for a
//! `dicom_scp` endpoint with `store_unit = "study"`, then runs the pipeline
//! once for the study (ADR 0002). This middleware turns that study into a
//! JMIX package. It holds no state and sends nothing. The pipeline's backend
//! (normally `jmix_backend`) streams the package's ZIP.
//!
//! `left()` on a `Store` request with `RequestInProcess::local_study`:
//!
//! 1. Builds the package with jmix_rs into the claim's package folder, then
//!    moves it to `<storage>/jmix-store/<jmix_id>/` and indexes it with
//!    `JmixIndex`. That is the layout `jmix_builder` serves packages from.
//! 2. Records the package in the claim, where
//!    `LocalStudyFolder::package_zip` finds the ZIP.
//! 3. Sets `content-type: application/zip` and the `jmix_package_id`
//!    metadata. It leaves the request body alone, so the executor keeps the
//!    study folder for the backend.
//!
//! A failed run keeps its claim, so a retry finds the package record and
//! reuses the package. A study is never built or indexed twice.

use crate::globals::get_storage;
use crate::models::envelope::command::Operation;
use crate::models::envelope::envelope::{
    LocalStudyFolder, RequestEnvelope, ResponseEnvelope, StudyPackage,
};
use crate::models::middleware::middleware::Middleware;
use crate::models::middleware::types::jmix_index::{
    current_timestamp, get_jmix_index, JmixPackageInfo,
};
use crate::utils::Error;
use async_trait::async_trait;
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
        let jmix_id = tokio::task::spawn_blocking(move || prepare_package(&study, &cfg))
            .await
            .map_err(|e| Error::from(format!("dimse_to_jmix: packaging stopped: {}", e)))?
            .map_err(|e| Error::from(format!("dimse_to_jmix: {}", e)))?;
        tracing::debug!("dimse_to_jmix: package {} is ready to send", jmix_id);

        set_zip_content_type(&mut envelope.request_details.headers);
        if let Some(target) = envelope.target_details.as_mut() {
            set_zip_content_type(&mut target.headers);
        }
        envelope
            .request_details
            .metadata
            .insert("jmix_package_id".to_string(), jmix_id);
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

/// Build, store and index the package for `study`, or finish the one an
/// earlier run of the same claim started. Returns the package id.
fn prepare_package(study: &LocalStudyFolder, cfg: &DimseToJmixConfig) -> Result<String, String> {
    std::fs::create_dir_all(study.package_dir())
        .map_err(|e| format!("create the package folder: {}", e))?;
    let store_root = jmix_store_root()?;

    let mut package = match study.read_package()? {
        Some(package) => package,
        None => {
            let package = build_package(study, cfg)?;
            study.write_package(&package)?;
            package
        }
    };

    let stored = store_root.join(&package.jmix_id);
    if !stored.exists() {
        let built = study.package_dir().join(&package.jmix_id);
        std::fs::rename(&built, &stored).map_err(|e| {
            format!(
                "move package {} into the JMIX store: {}",
                package.jmix_id, e
            )
        })?;
    }
    let zip = stored.join(format!("{}.zip", package.jmix_id));
    if !zip.is_file() {
        return Err(format!("package {} has no ZIP", package.jmix_id));
    }
    if package.zip.as_deref() != Some(zip.as_path()) {
        package.zip = Some(zip);
        study.write_package(&package)?;
    }

    if !package.indexed {
        let index =
            get_jmix_index(&store_root).map_err(|e| format!("open the JMIX index: {}", e))?;
        index
            .index_package(&JmixPackageInfo {
                id: package.jmix_id.clone(),
                study_uid: package.study_uid.clone(),
                path: stored.to_string_lossy().to_string(),
                created_at: current_timestamp(),
            })
            .map_err(|e| format!("index package {}: {}", package.jmix_id, e))?;
        package.indexed = true;
        study.write_package(&package)?;
    }
    Ok(package.jmix_id)
}

/// Build the JMIX package for `study` into `<package_dir>/<jmix_id>/`.
fn build_package(
    study: &LocalStudyFolder,
    cfg: &DimseToJmixConfig,
) -> Result<StudyPackage, String> {
    // A folder here without a saved record is from a build that stopped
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
    Ok(StudyPackage {
        jmix_id,
        study_uid,
        zip: None,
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

    fn study_zip_is_in_store(storage: &FilesystemStorage, out: &RequestEnvelope<Value>) -> bool {
        let id = &out.request_details.metadata["jmix_package_id"];
        storage
            .subpath_str("jmix-store")
            .join(id)
            .join(format!("{}.zip", id))
            .is_file()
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

    #[tokio::test(flavor = "current_thread")]
    #[serial]
    async fn packages_the_study_and_leaves_the_body_alone() {
        reset_storage();
        let storage = create_test_storage("dtj-package");
        set_storage(storage.clone());
        let study = claimed_study(&storage);

        let envelope = store_envelope(Some(study.clone()));
        let body_before = envelope.original_data.clone();
        let out = DimseToJmixMiddleware::new(DimseToJmixConfig::default())
            .left(envelope)
            .await
            .expect("packaged");

        assert_eq!(out.original_data, body_before, "the body is not rewritten");
        let zip_path = study.package_zip().expect("the package ZIP is recorded");
        let zip = std::fs::read(&zip_path).unwrap();
        assert!(zip.starts_with(b"PK"), "the package is a ZIP");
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
        let second = mw.left(store_envelope(Some(study.clone()))).await.unwrap();

        assert_eq!(
            first.request_details.metadata["jmix_package_id"],
            second.request_details.metadata["jmix_package_id"]
        );
        assert!(study_zip_is_in_store(&storage, &first));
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
