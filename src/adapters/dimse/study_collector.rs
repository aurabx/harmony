//! C-STORE study collection for `dicom_scp` endpoints with
//! `store_unit = "study"` (ADR 0002).
//!
//! Each C-STORE writes its instance into a per-study folder on disk and is
//! answered once the file is synced. A sweep task claims a study once no
//! instance has arrived for the idle time, or once the study is older than
//! its maximum age, and runs the endpoint's pipeline once for the whole
//! study. The pipeline sees the study through `RequestInProcess::local_study`.
//!
//! Layout under `<storage>/dimse-studies/<pipeline>/`:
//!
//! ```text
//! incoming/<uuid>.dcm             the adapter's copy while a C-STORE runs
//! staging/<key>/study.json        peer metadata and the StudyInstanceUID
//! staging/<key>/instances/        one <sop>.dcm per instance
//! .claimed/<claim>/               a claimed study, with attempts.json
//! .claimed/<claim>/run.lock       held while the claim runs
//! .claimed/<claim>/package/       where middleware may build its package
//! failed/<claim>/                 a study whose runs all failed
//! done/<uuid>/                    a folder on its way to deletion
//! ```
//!
//! `<key>` is a hash of the StudyInstanceUID, the peer IP and the calling AE
//! title. Two peers that send the same study get separate studies, and no
//! folder name holds a UID.
//!
//! Everything lives on disk, so a restart resumes staged and claimed
//! studies. Logs name a claim id or a staging key, never a UID, because a
//! UID identifies a patient's study.

use crate::models::envelope::envelope::LocalStudyFolder;
use crate::models::services::types::dicom_scp::StudyCollectionSettings;
use async_trait::async_trait;
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const INCOMING: &str = "incoming";
const STAGING: &str = "staging";
const CLAIMED: &str = ".claimed";
const FAILED: &str = "failed";
const DONE: &str = "done";
const INSTANCES: &str = "instances";
const PACKAGE: &str = "package";
const STUDY_FILE: &str = "study.json";
const ATTEMPTS_FILE: &str = "attempts.json";
const LOCK_FILE: &str = "run.lock";

/// The longest wait between two runs of a failing study.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(3600);

/// The longest pause between two sweeps. A shorter idle time sweeps sooner.
const MAX_SWEEP_INTERVAL: Duration = Duration::from_millis(250);

/// How often a C-STORE retries when a sweep claims its study folder while
/// the instance is being linked into it.
const STAGE_TRIES: usize = 3;

/// Collector roots in use, so two collectors never sweep the same folder.
static ACTIVE_ROOTS: Lazy<Mutex<HashSet<PathBuf>>> = Lazy::new(|| Mutex::new(HashSet::new()));

/// Why a study could not be staged or a collector could not start.
///
/// Messages never hold a UID or a path.
#[derive(Debug, thiserror::Error)]
pub(crate) enum StudyCollectionError {
    #[error("{0} is not a usable folder name")]
    UnusableName(&'static str),
    #[error("a different instance with the same SOP Instance UID is already staged")]
    ConflictingInstance,
    #[error("the staged instance is not a regular file")]
    NotARegularFile,
    #[error("the study already holds its limit of {limit} instances")]
    StudyFull { limit: usize },
    #[error("another collector already uses the study folder of pipeline '{0}'")]
    RootInUse(String),
    #[error("could not {action}: {source}")]
    Io {
        action: &'static str,
        #[source]
        source: std::io::Error,
    },
}

fn io_error(action: &'static str) -> impl FnOnce(std::io::Error) -> StudyCollectionError {
    move |source| StudyCollectionError::Io { action, source }
}

/// The peer and study a staged study came from. Saved in the study folder,
/// so it survives a restart.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct StudyRecord {
    study_instance_uid: String,
    peer: HashMap<String, String>,
}

/// How often a claimed study has run, and when it may run next.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
struct ClaimState {
    attempts: u32,
    next_attempt_at_ms: u64,
    /// When the study was claimed, in milliseconds since the Unix epoch.
    /// 0 when unknown, for a claim made before this field existed.
    #[serde(default)]
    claimed_at_ms: u64,
}

/// One pipeline run for a claimed study.
#[derive(Debug, Clone)]
pub(crate) struct StudyRun {
    /// The claim's random id. Safe to log.
    pub(crate) claim_id: String,
    /// The saved peer metadata plus `StudyInstanceUID`.
    pub(crate) meta: HashMap<String, String>,
    pub(crate) instance_count: usize,
    pub(crate) local_study: LocalStudyFolder,
}

/// Why a study run did not deliver the study. It holds no text from the
/// receiver, so it is always safe to log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunFailure {
    /// The local `policies` middleware refused the study, with this HTTP
    /// status. A retry would only repeat the refusal, so the study moves
    /// straight to `failed/`. It is never deleted.
    Denied { status: u16 },
    /// Any other failure. The study is retried, then kept in `failed/`.
    Failed {
        kind: &'static str,
        status: Option<u16>,
    },
}

/// Runs the pipeline for a claimed study. `Ok` means the study reached its
/// destination and its claim may be removed.
#[async_trait]
pub(crate) trait StudyRunner: Send + Sync {
    async fn run_study(&self, run: StudyRun) -> Result<(), RunFailure>;
}

/// What to do with a claim after a failed run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AfterFailure {
    /// Run again at this time, in milliseconds since the Unix epoch.
    RetryAt(u64),
    /// Move the claim to `failed/`.
    GiveUp,
}

/// The instances of a staged study, as one scan saw them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InstanceScan {
    oldest: SystemTime,
    newest: SystemTime,
}

/// What one pass of `claim_idle` did. It names studies by staging key and
/// claims by claim id, so it is safe to log.
#[derive(Debug, Default)]
pub(crate) struct ClaimReport {
    pub(crate) claimed: Vec<String>,
    pub(crate) removed_empty: Vec<String>,
    pub(crate) errors: Vec<(String, StudyCollectionError)>,
}

/// Whether a study whose newest instance arrived at `newest` has been idle
/// for `idle` at `now`. A time in the future is not idle.
fn is_idle(newest: SystemTime, now: SystemTime, idle: Duration) -> bool {
    now.duration_since(newest).is_ok_and(|age| age >= idle)
}

/// The wait after the `failed_runs`-th failed run: `base`, doubled for each
/// earlier failure, and never more than `MAX_RETRY_DELAY`.
fn retry_delay(base: Duration, failed_runs: u32) -> Duration {
    let doublings = failed_runs.saturating_sub(1).min(31);
    base.checked_mul(1u32 << doublings)
        .unwrap_or(MAX_RETRY_DELAY)
        .min(MAX_RETRY_DELAY)
}

fn after_failure(
    state: ClaimState,
    settings: &StudyCollectionSettings,
    now_ms: u64,
) -> AfterFailure {
    if state.attempts >= settings.max_attempts {
        return AfterFailure::GiveUp;
    }
    let delay = retry_delay(settings.retry_base, state.attempts);
    AfterFailure::RetryAt(now_ms.saturating_add(delay.as_millis() as u64))
}

fn is_due(state: ClaimState, now_ms: u64) -> bool {
    state.next_attempt_at_ms <= now_ms
}

fn millis_since_epoch(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Turn a UID into a filesystem-safe name. UIDs are dotted decimals, but the
/// value comes from the peer, so anything outside `[0-9A-Za-z._-]` becomes
/// an underscore.
pub(crate) fn sanitise_uid(uid: &str) -> String {
    uid.chars()
        .map(|c| match c {
            '0'..='9' | 'A'..='Z' | 'a'..='z' | '.' | '_' | '-' => c,
            _ => '_',
        })
        .collect()
}

/// The folder or file name for `uid`. `sanitise_uid` removes separators,
/// but `.` and `..` would still name the parent folders, so they and the
/// empty name are rejected.
pub(crate) fn uid_dir_name(uid: &str, what: &'static str) -> Result<String, StudyCollectionError> {
    let name = sanitise_uid(uid);
    if name.is_empty() || name == "." || name == ".." {
        return Err(StudyCollectionError::UnusableName(what));
    }
    Ok(name)
}

/// The staging key of a study from one peer: the first 128 bits of
/// SHA-256 over the StudyInstanceUID, the peer IP and the calling AE title,
/// in hex. Each field is length-prefixed, so no two inputs share a key.
pub(crate) fn staging_key(study_uid: &str, peer_ip: &str, calling_ae: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for field in [study_uid, peer_ip, calling_ae] {
        hasher.update((field.len() as u64).to_be_bytes());
        hasher.update(field.as_bytes());
    }
    hasher.finalize()[..16]
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect()
}

/// The collector root name for `pipeline`, as used under `dimse-studies/`.
pub(crate) fn root_name(pipeline: &str) -> Result<String, StudyCollectionError> {
    uid_dir_name(pipeline, "the pipeline name")
}

/// Collects C-STORE instances per study for one `(pipeline, endpoint)` and
/// runs the pipeline once per study.
pub(crate) struct StudyCollector {
    root: PathBuf,
    settings: StudyCollectionSettings,
    /// C-STOREs in progress, by staging key.
    in_flight: Mutex<HashMap<String, usize>>,
    /// Makes the instance-limit check and the link one step.
    stage_lock: Mutex<()>,
    /// Claims already warned about as locked too long.
    long_locked: Mutex<HashSet<String>>,
    /// Runs between creating the study folder and linking the instance, so
    /// a test can claim the folder at that moment.
    #[cfg(test)]
    before_link: Mutex<Option<Box<dyn FnMut(&Path) + Send>>>,
    /// Runs after a sweep decides to claim or remove a staging folder and
    /// before it renames the folder.
    #[cfg(test)]
    before_claim: Mutex<Option<Box<dyn FnMut(&Path) + Send>>>,
}

/// Holds a collector root in `ACTIVE_ROOTS` until dropped.
pub(crate) struct RootRegistration(PathBuf);

impl Drop for RootRegistration {
    fn drop(&mut self) {
        ACTIVE_ROOTS
            .lock()
            .expect("collector root registry poisoned")
            .remove(&self.0);
    }
}

/// Counts one C-STORE in progress for a staging key, until dropped.
pub(crate) struct InFlightStore {
    collector: Arc<StudyCollector>,
    key: String,
}

impl Drop for InFlightStore {
    fn drop(&mut self) {
        let mut in_flight = self
            .collector
            .in_flight
            .lock()
            .expect("in-flight registry poisoned");
        if let Some(count) = in_flight.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                in_flight.remove(&self.key);
            }
        }
    }
}

/// An exclusive lock on a claim, released when dropped.
struct ClaimLock {
    _file: std::fs::File,
}

/// Try to lock `claim`. `Ok(None)` means another run holds it.
fn lock_claim(claim: &Path) -> Result<Option<ClaimLock>, StudyCollectionError> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(claim.join(LOCK_FILE))
        .map_err(io_error("open the claim lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(ClaimLock { _file: file })),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(io_error("lock the claim")(e)),
    }
}

/// How a claim stands before its run.
enum Prepared {
    NotDue,
    /// Another run holds the claim. The claim's age, if known, is in
    /// milliseconds.
    Locked {
        age_ms: Option<u64>,
    },
    /// The claim cannot run and moves to `failed/`.
    Unusable(StudyCollectionError),
    /// The claim held no instance and was removed.
    Empty,
    /// The instances could not be counted. This counts as a failed run.
    CountFailed(ClaimState, ClaimLock),
    Ready {
        state: ClaimState,
        lock: ClaimLock,
        record: StudyRecord,
        instance_count: usize,
    },
    /// Locking or saving the attempt failed, so the run is skipped.
    Skipped(StudyCollectionError),
}

/// Run `f` on the blocking pool. A panic in `f` is logged and gives `None`.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    match tokio::task::spawn_blocking(f).await {
        Ok(value) => Some(value),
        Err(e) => {
            tracing::error!("dimse study collection: a filesystem task stopped: {}", e);
            None
        }
    }
}

impl StudyCollector {
    /// The collector root for `pipeline`: under global storage when set,
    /// otherwise under `./tmp`.
    pub(crate) fn root_for(pipeline: &str) -> Result<PathBuf, StudyCollectionError> {
        let name = root_name(pipeline)?;
        let base = match crate::globals::get_storage() {
            Some(storage) => storage.subpath_str("dimse-studies"),
            None => PathBuf::from("./tmp/dimse-studies"),
        };
        Ok(base.join(name))
    }

    /// A collector for `root`. Call `prepare` before staging into it.
    pub(crate) fn new(root: PathBuf, settings: StudyCollectionSettings) -> Self {
        Self {
            root,
            settings,
            in_flight: Mutex::new(HashMap::new()),
            stage_lock: Mutex::new(()),
            long_locked: Mutex::new(HashSet::new()),
            #[cfg(test)]
            before_link: Mutex::new(None),
            #[cfg(test)]
            before_claim: Mutex::new(None),
        }
    }

    /// Claim `root` for this process, so no other collector sweeps it.
    pub(crate) fn register(
        &self,
        pipeline: &str,
    ) -> Result<RootRegistration, StudyCollectionError> {
        let mut roots = ACTIVE_ROOTS
            .lock()
            .expect("collector root registry poisoned");
        if !roots.insert(self.root.clone()) {
            return Err(StudyCollectionError::RootInUse(pipeline.to_string()));
        }
        Ok(RootRegistration(self.root.clone()))
    }

    /// Create the collector folders and clear what a stopped process left:
    /// copies from C-STOREs that never finished, which the sender still
    /// holds, and folders that were on their way to deletion.
    pub(crate) fn prepare(&self) -> Result<(), StudyCollectionError> {
        for dir in [INCOMING, STAGING, CLAIMED, FAILED, DONE] {
            std::fs::create_dir_all(self.root.join(dir))
                .map_err(io_error("create the study collection folders"))?;
        }
        for (dir, action) in [
            (INCOMING, "list the incoming folder"),
            (DONE, "list the done folder"),
        ] {
            let leftovers = std::fs::read_dir(self.root.join(dir)).map_err(io_error(action))?;
            for entry in leftovers {
                let entry = entry.map_err(io_error(action))?;
                let removed = if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    std::fs::remove_dir_all(entry.path())
                } else {
                    std::fs::remove_file(entry.path())
                };
                if let Err(e) = removed {
                    tracing::warn!(
                        "dimse study collection: could not clear a leftover in {}/: {}",
                        dir,
                        e
                    );
                }
            }
        }
        Ok(())
    }

    /// Where the adapter writes its copy of an instance during a C-STORE.
    /// It is on the same filesystem as the study folders, so `stage` can
    /// link the copy instead of copying it.
    pub(crate) fn incoming_dir(&self) -> PathBuf {
        self.root.join(INCOMING)
    }

    fn staging_dir(&self) -> PathBuf {
        self.root.join(STAGING)
    }

    fn claimed_dir(&self) -> PathBuf {
        self.root.join(CLAIMED)
    }

    fn failed_dir(&self) -> PathBuf {
        self.root.join(FAILED)
    }

    /// Count a C-STORE for `key` as in progress until the guard drops.
    pub(crate) fn begin_store(self: &Arc<Self>, key: &str) -> InFlightStore {
        *self
            .in_flight
            .lock()
            .expect("in-flight registry poisoned")
            .entry(key.to_string())
            .or_insert(0) += 1;
        InFlightStore {
            collector: Arc::clone(self),
            key: key.to_string(),
        }
    }

    fn in_flight(&self, key: &str) -> usize {
        self.in_flight
            .lock()
            .expect("in-flight registry poisoned")
            .get(key)
            .copied()
            .unwrap_or(0)
    }

    /// Delete `dir` by first renaming it into `done/`, so a crash during the
    /// delete never leaves a half-removed study where a sweep would find it.
    fn remove_safely(&self, dir: &Path) -> std::io::Result<()> {
        let parked = self.root.join(DONE).join(uuid::Uuid::new_v4().to_string());
        std::fs::rename(dir, &parked)?;
        std::fs::remove_dir_all(&parked)
    }

    /// Put the instance at `instance` into the study folder for `key`.
    ///
    /// The instance is hard linked into place, so the folder never shows a
    /// half-written file, then synced with its folder before this returns.
    /// A resend with identical bytes counts as stored. A different file
    /// under the same SOP Instance UID fails, and nothing at the destination
    /// is followed or replaced. A new instance past `max_instances` fails
    /// with `StudyFull`. `instance` is left for the caller to remove.
    pub(crate) fn stage(
        &self,
        instance: &Path,
        key: &str,
        study_uid: &str,
        sop_uid: &str,
        peer: HashMap<String, String>,
    ) -> Result<(), StudyCollectionError> {
        uid_dir_name(study_uid, "the StudyInstanceUID")?;
        let study_dir = self.staging_dir().join(key);
        let file_name = format!("{}.dcm", uid_dir_name(sop_uid, "the SOP Instance UID")?);
        let record = StudyRecord {
            study_instance_uid: study_uid.to_string(),
            peer,
        };

        let mut tries = 0;
        loop {
            tries += 1;
            let result = self.stage_once(instance, &study_dir, &file_name, &record);
            match result {
                // A sweep claimed the study folder between creating it and
                // linking the instance. A new folder takes the instance.
                Err(StudyCollectionError::Io { source, .. })
                    if source.kind() == std::io::ErrorKind::NotFound && tries < STAGE_TRIES => {}
                other => return other,
            }
        }
    }

    fn stage_once(
        &self,
        instance: &Path,
        study_dir: &Path,
        file_name: &str,
        record: &StudyRecord,
    ) -> Result<(), StudyCollectionError> {
        let instances = study_dir.join(INSTANCES);
        std::fs::create_dir_all(&instances).map_err(io_error("create the study folder"))?;
        // The study folder's entry lives in `staging/`. Without this sync a
        // crash could lose the folder, and the acknowledged instance in it.
        // It runs on every stage, because another C-STORE may have created
        // the folder and not yet synced it.
        sync_path(&self.staging_dir(), "sync the staging folder")?;
        self.write_record_if_missing(study_dir, record)?;
        #[cfg(test)]
        if let Some(hook) = self
            .before_link
            .lock()
            .expect("test hook poisoned")
            .as_mut()
        {
            hook(study_dir);
        }

        let destination = instances.join(file_name);
        // The link shares the received file's data, so syncing the received
        // file first makes the staged instance durable. It is synced before
        // the lock, so a large instance does not hold up other C-STOREs.
        sync_path(instance, "sync the received instance")?;
        {
            let _one_at_a_time = self.stage_lock.lock().expect("stage lock poisoned");
            let resend = std::fs::symlink_metadata(&destination).is_ok();
            if !resend && count_instances(&instances)? >= self.settings.max_instances {
                return Err(StudyCollectionError::StudyFull {
                    limit: self.settings.max_instances,
                });
            }
            link_instance(instance, &destination)?;
        }
        // Once linked, the instance is in the study, even if a sweep claims
        // the folder before its entry is synced. A retry would then stage it
        // twice, so a folder that moved away is not an error here.
        for folder in [instances.as_path(), study_dir] {
            match sync_path(folder, "sync the study folder") {
                Err(StudyCollectionError::Io { source, .. })
                    if source.kind() == std::io::ErrorKind::NotFound =>
                {
                    return Ok(())
                }
                other => other?,
            }
        }
        Ok(())
    }

    /// Save `record` as the study's `study.json` unless one exists. The
    /// first C-STORE of a study decides its peer metadata.
    fn write_record_if_missing(
        &self,
        study_dir: &Path,
        record: &StudyRecord,
    ) -> Result<(), StudyCollectionError> {
        let destination = study_dir.join(STUDY_FILE);
        if std::fs::symlink_metadata(&destination).is_ok() {
            return Ok(());
        }
        let json = serde_json::to_vec(record).map_err(|e| StudyCollectionError::Io {
            action: "encode the study record",
            source: std::io::Error::new(std::io::ErrorKind::InvalidData, e),
        })?;
        let temp = self
            .incoming_dir()
            .join(format!("{}.json", uuid::Uuid::new_v4()));
        std::fs::write(&temp, json).map_err(io_error("write the study record"))?;
        let linked = std::fs::hard_link(&temp, &destination);
        // The temporary name is unique to this call and no longer needed.
        let _ = std::fs::remove_file(&temp);
        match linked {
            Ok(()) => sync_path(&destination, "sync the study record"),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(io_error("save the study record")(e)),
        }
    }

    /// Claim each staged study that is idle, or older than `max_age`, by
    /// renaming its folder into `.claimed/`. A study with a C-STORE in
    /// progress waits, unless it is older than `max_age`. A folder with no
    /// instance and no C-STORE in progress is removed once it is idle.
    ///
    /// A problem with one study is recorded and the others go ahead.
    pub(crate) fn claim_idle(&self, now: SystemTime) -> Result<ClaimReport, StudyCollectionError> {
        let mut report = ClaimReport::default();
        let entries =
            std::fs::read_dir(self.staging_dir()).map_err(io_error("list the staging folder"))?;
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    report
                        .errors
                        .push((String::new(), io_error("list the staging folder")(e)));
                    continue;
                }
            };
            // `file_type` does not follow symlinks, so only real folders count.
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let key = entry.file_name().to_string_lossy().to_string();
            if let Err(e) = self.claim_one(&key, &entry.path(), now, &mut report) {
                report.errors.push((key, e));
            }
        }
        Ok(report)
    }

    /// Claim one staged study, or remove it when it holds no instance.
    ///
    /// The checks here only decide whether to try. The rename into
    /// `.claimed/` is the one step that takes the folder from the C-STOREs.
    /// After it no C-STORE can write into the folder: one that is linking
    /// fails and retries into a new staging folder. So emptiness is judged
    /// on the renamed copy, never on the staging folder, and a folder that
    /// gained an instance meanwhile is kept as a claim.
    fn claim_one(
        &self,
        key: &str,
        study_dir: &Path,
        now: SystemTime,
        report: &mut ClaimReport,
    ) -> Result<(), StudyCollectionError> {
        let in_flight = self.in_flight(key);
        match scan_instances(&study_dir.join(INSTANCES))? {
            None => {
                let modified = std::fs::metadata(study_dir)
                    .and_then(|m| m.modified())
                    .map_err(io_error("read a study folder's modification time"))?;
                if in_flight > 0 || !is_idle(modified, now, self.settings.idle) {
                    return Ok(());
                }
            }
            Some(scan) => {
                let too_old = is_idle(scan.oldest, now, self.settings.max_age);
                if !too_old && (in_flight > 0 || !is_idle(scan.newest, now, self.settings.idle)) {
                    return Ok(());
                }
            }
        }
        #[cfg(test)]
        if let Some(hook) = self
            .before_claim
            .lock()
            .expect("test hook poisoned")
            .as_mut()
        {
            hook(study_dir);
        }

        let claim_id = uuid::Uuid::new_v4().to_string();
        let claim = self.claimed_dir().join(&claim_id);
        // Staging links under the same lock, so no link can land between the
        // rename and the scan of the renamed copy. A link that started on
        // the old path before the rename finished is seen by the scan.
        let has_instances = {
            let _no_links = self.stage_lock.lock().expect("stage lock poisoned");
            match std::fs::rename(study_dir, &claim) {
                Ok(()) => {}
                // Another sweep got there first.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(io_error("claim a staged study")(e)),
            }
            scan_instances(&claim.join(INSTANCES))?.is_some()
        };
        // A crash here leaves a claim with no attempts file, which reads as
        // no attempt yet, so the claim still runs.
        if !has_instances {
            self.remove_safely(&claim)
                .map_err(io_error("remove an empty study folder"))?;
            report.removed_empty.push(key.to_string());
            return Ok(());
        }
        write_claim_state(
            &claim,
            ClaimState {
                claimed_at_ms: millis_since_epoch(now),
                ..ClaimState::default()
            },
        )?;
        report.claimed.push(claim_id);
        Ok(())
    }

    fn list_claims(&self) -> Result<Vec<String>, StudyCollectionError> {
        let entries =
            std::fs::read_dir(self.claimed_dir()).map_err(io_error("list claimed studies"))?;
        let mut claims: Vec<String> = entries
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect();
        claims.sort();
        Ok(claims)
    }

    /// Everything before a claim's run, on the blocking pool.
    fn prepare_attempt(&self, claim_id: &str, now_ms: u64) -> Prepared {
        let claim = self.claimed_dir().join(claim_id);
        let lock = match lock_claim(&claim) {
            Ok(Some(lock)) => lock,
            Ok(None) => {
                let age_ms = read_claim_state(&claim)
                    .ok()
                    .filter(|state| state.claimed_at_ms > 0)
                    .map(|state| now_ms.saturating_sub(state.claimed_at_ms));
                return Prepared::Locked { age_ms };
            }
            Err(e) => return Prepared::Skipped(e),
        };
        let mut state = match read_claim_state(&claim) {
            Ok(state) => state,
            Err(e) => return Prepared::Unusable(e),
        };
        if !is_due(state, now_ms) {
            return Prepared::NotDue;
        }
        let record = match read_record(&claim) {
            Ok(record) => record,
            Err(e) => return Prepared::Unusable(e),
        };
        let instance_count = match count_instances(&claim.join(INSTANCES)) {
            Ok(count) => count,
            Err(_) => return Prepared::CountFailed(state, lock),
        };
        if instance_count == 0 {
            return match self.remove_safely(&claim) {
                Ok(()) => Prepared::Empty,
                Err(e) => Prepared::Skipped(io_error("remove an empty claim")(e)),
            };
        }
        // Counted before the run, so a crash during the run still uses up
        // an attempt. A run stopped by shutdown gives it back.
        state.attempts += 1;
        if let Err(e) = write_claim_state(&claim, state) {
            return Prepared::Skipped(e);
        }
        Prepared::Ready {
            state,
            lock,
            record,
            instance_count,
        }
    }

    /// Run one claimed study if it is due and free, then remove, keep or
    /// fail it.
    async fn attempt(
        self: &Arc<Self>,
        claim_id: &str,
        runner: &dyn StudyRunner,
        now: SystemTime,
        cancel: &CancellationToken,
    ) {
        let now_ms = millis_since_epoch(now);
        let this = Arc::clone(self);
        let id = claim_id.to_string();
        let Some(prepared) = blocking(move || this.prepare_attempt(&id, now_ms)).await else {
            return;
        };
        let (state, lock, record, instance_count) = match prepared {
            Prepared::NotDue => return,
            Prepared::Locked { age_ms } => {
                tracing::debug!(
                    "dimse study collection: claim {} is running elsewhere; skipped",
                    claim_id
                );
                self.warn_if_locked_too_long(claim_id, age_ms);
                return;
            }
            Prepared::Skipped(e) => {
                tracing::error!("dimse study collection: claim {} skipped: {}", claim_id, e);
                return;
            }
            Prepared::Unusable(e) => {
                tracing::error!(
                    "dimse study collection: claim {} cannot run ({}); moving it to failed/",
                    claim_id,
                    e
                );
                self.move_to_failed(claim_id).await;
                return;
            }
            Prepared::Empty => {
                tracing::warn!(
                    "dimse study collection: claim {} held no instance; removed",
                    claim_id
                );
                return;
            }
            Prepared::CountFailed(mut state, lock) => {
                state.attempts += 1;
                let failure = RunFailure::Failed {
                    kind: "list instances",
                    status: None,
                };
                self.record_failure(claim_id, state, now_ms, failure).await;
                drop(lock);
                return;
            }
            Prepared::Ready {
                state,
                lock,
                record,
                instance_count,
            } => (state, Arc::new(lock), record, instance_count),
        };

        let claim = self.claimed_dir().join(claim_id);
        let mut meta = record.peer;
        meta.insert("StudyInstanceUID".to_string(), record.study_instance_uid);
        let run = StudyRun {
            claim_id: claim_id.to_string(),
            meta,
            instance_count,
            local_study: LocalStudyFolder::new(claim.join(INSTANCES), claim.join(PACKAGE))
                .holding(Arc::clone(&lock) as crate::models::envelope::envelope::ClaimHold),
        };
        let outcome = tokio::select! {
            outcome = runner.run_study(run) => Some(outcome),
            _ = cancel.cancelled() => None,
        };
        match outcome {
            None => self.give_back_attempt(claim_id, state).await,
            Some(Ok(())) => {
                tracing::info!(
                    "dimse study collection: claim {} ({} instance(s)) completed",
                    claim_id,
                    instance_count
                );
                self.remove_claim(claim_id).await;
            }
            Some(Err(RunFailure::Denied { status })) => {
                tracing::error!(
                    "dimse study collection: claim {} failed (denied, status {}); \
                     moving it to failed/ without a retry",
                    claim_id,
                    status
                );
                self.move_to_failed(claim_id).await;
            }
            Some(Err(failure)) => self.record_failure(claim_id, state, now_ms, failure).await,
        }
        drop(lock);
    }

    /// Warn, once per claim, when a claim has been locked by another run for
    /// longer than ten idle times since it was claimed. A run that holds its
    /// lock that long may be stuck.
    fn warn_if_locked_too_long(&self, claim_id: &str, age_ms: Option<u64>) {
        let limit = self.settings.idle.saturating_mul(10).as_millis() as u64;
        if !age_ms.is_some_and(|age| age > limit) {
            return;
        }
        let first_time = self
            .long_locked
            .lock()
            .expect("long-locked registry poisoned")
            .insert(claim_id.to_string());
        if first_time {
            tracing::warn!(
                "dimse study collection: claim {} has been locked by another run for longer \
                 than ten idle times",
                claim_id
            );
        }
    }

    /// A run stopped by shutdown does not count as an attempt.
    async fn give_back_attempt(self: &Arc<Self>, claim_id: &str, mut state: ClaimState) {
        state.attempts = state.attempts.saturating_sub(1);
        let claim = self.claimed_dir().join(claim_id);
        if let Some(Err(e)) = blocking(move || write_claim_state(&claim, state)).await {
            tracing::error!(
                "dimse study collection: could not give back the attempt of claim {}: {}",
                claim_id,
                e
            );
        }
        tracing::info!(
            "dimse study collection: claim {} stopped by shutdown; it runs again after a restart",
            claim_id
        );
    }

    async fn remove_claim(self: &Arc<Self>, claim_id: &str) {
        let this = Arc::clone(self);
        let claim = self.claimed_dir().join(claim_id);
        if let Some(Err(e)) = blocking(move || this.remove_safely(&claim)).await {
            tracing::warn!(
                "dimse study collection: could not remove claim {}: {}",
                claim_id,
                e
            );
        }
    }

    /// Keep a failed claim for a retry, or move it to `failed/` once it has
    /// used its attempts. Logs only the failure kind and status.
    async fn record_failure(
        self: &Arc<Self>,
        claim_id: &str,
        mut state: ClaimState,
        now_ms: u64,
        failure: RunFailure,
    ) {
        let (kind, status) = match failure {
            RunFailure::Failed { kind, status } => (kind, status),
            RunFailure::Denied { status } => ("denied", Some(status)),
        };
        let status = status.map_or_else(|| "none".to_string(), |s| s.to_string());
        match after_failure(state, &self.settings, now_ms) {
            AfterFailure::RetryAt(at) => {
                state.next_attempt_at_ms = at;
                tracing::warn!(
                    "dimse study collection: run {} of {} for claim {} failed ({}, status {}); \
                     retrying in {} ms",
                    state.attempts,
                    self.settings.max_attempts,
                    claim_id,
                    kind,
                    status,
                    at.saturating_sub(now_ms)
                );
                let claim = self.claimed_dir().join(claim_id);
                if let Some(Err(e)) = blocking(move || write_claim_state(&claim, state)).await {
                    tracing::error!(
                        "dimse study collection: could not save the retry time of claim {}: {}",
                        claim_id,
                        e
                    );
                }
            }
            AfterFailure::GiveUp => {
                tracing::error!(
                    "dimse study collection: claim {} failed {} run(s) ({}, status {}); \
                     moving it to failed/",
                    claim_id,
                    state.attempts,
                    kind,
                    status
                );
                self.move_to_failed(claim_id).await;
            }
        }
    }

    /// Move a claim to `failed/`. The study is never deleted, so an operator
    /// can inspect or resend it.
    async fn move_to_failed(self: &Arc<Self>, claim_id: &str) {
        let from = self.claimed_dir().join(claim_id);
        let to = self.failed_dir().join(claim_id);
        if let Some(Err(e)) = blocking(move || std::fs::rename(&from, &to)).await {
            tracing::error!(
                "dimse study collection: could not move claim {} to failed/: {}",
                claim_id,
                e
            );
        }
    }

    /// Claim idle studies, then run the claims that are due, one at a time.
    /// Stops starting runs once `cancel` fires.
    pub(crate) async fn sweep(
        self: &Arc<Self>,
        runner: &dyn StudyRunner,
        now: SystemTime,
        cancel: &CancellationToken,
    ) {
        let this = Arc::clone(self);
        match blocking(move || this.claim_idle(now)).await {
            Some(Ok(report)) => {
                for claim_id in &report.claimed {
                    tracing::info!(
                        "dimse study collection: claimed a study as claim {}",
                        claim_id
                    );
                }
                for key in &report.removed_empty {
                    tracing::info!(
                        "dimse study collection: removed staging folder {} with no instance",
                        key
                    );
                }
                for (key, e) in &report.errors {
                    tracing::error!(
                        "dimse study collection: staging folder {:?} could not be checked: {}",
                        key,
                        e
                    );
                }
            }
            Some(Err(e)) => tracing::error!(
                "dimse study collection: claiming idle studies failed: {}",
                e
            ),
            None => {}
        }

        let this = Arc::clone(self);
        let claims = match blocking(move || this.list_claims()).await {
            Some(Ok(claims)) => claims,
            Some(Err(e)) => {
                tracing::error!("dimse study collection: {}", e);
                return;
            }
            None => return,
        };
        for claim_id in claims {
            if cancel.is_cancelled() {
                return;
            }
            self.attempt(&claim_id, runner, now, cancel).await;
        }
    }

    /// The pause between sweeps.
    fn sweep_interval(&self) -> Duration {
        self.settings.idle.min(MAX_SWEEP_INTERVAL)
    }

    /// Sweep until `shutdown` fires. A run in progress is dropped when it
    /// fires. Its claim stays in `.claimed/`, the attempt is given back, and
    /// it runs again after a restart.
    pub(crate) fn spawn(
        self: Arc<Self>,
        registration: RootRegistration,
        runner: Arc<dyn StudyRunner>,
        shutdown: CancellationToken,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            let _registration = registration;
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(self.sweep_interval()) => {}
                }
                self.sweep(runner.as_ref(), SystemTime::now(), &shutdown)
                    .await;
            }
        })
    }
}

/// Flush `path`, a file or a folder, to disk.
fn sync_path(path: &Path, action: &'static str) -> Result<(), StudyCollectionError> {
    std::fs::File::open(path)
        .and_then(|f| f.sync_all())
        .map_err(io_error(action))
}

/// Link `src` to `dst` without replacing or following anything at `dst`.
fn link_instance(src: &Path, dst: &Path) -> Result<(), StudyCollectionError> {
    match std::fs::hard_link(src, dst) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => same_instance(src, dst),
        Err(e) => Err(io_error("stage the instance")(e)),
    }
}

/// `Ok` when the regular file at `dst` holds the same bytes as `src`.
fn same_instance(src: &Path, dst: &Path) -> Result<(), StudyCollectionError> {
    let existing =
        std::fs::symlink_metadata(dst).map_err(io_error("inspect the staged instance"))?;
    if !existing.file_type().is_file() {
        return Err(StudyCollectionError::NotARegularFile);
    }
    let incoming = std::fs::metadata(src).map_err(io_error("inspect the received instance"))?;
    if incoming.len() != existing.len() {
        return Err(StudyCollectionError::ConflictingInstance);
    }
    let open = |path: &Path| std::fs::File::open(path).map_err(io_error("read an instance"));
    let (mut a, mut b) = (open(src)?, open(dst)?);
    let (mut buf_a, mut buf_b) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    loop {
        let n = a.read(&mut buf_a).map_err(io_error("read an instance"))?;
        if n == 0 {
            return Ok(());
        }
        b.read_exact(&mut buf_b[..n])
            .map_err(io_error("read an instance"))?;
        if buf_a[..n] != buf_b[..n] {
            return Err(StudyCollectionError::ConflictingInstance);
        }
    }
}

/// The oldest and newest modification times of the instances in `dir`, or
/// `None` when it holds none.
fn scan_instances(dir: &Path) -> Result<Option<InstanceScan>, StudyCollectionError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_error("list a study's instances")(e)),
    };
    let mut scan: Option<InstanceScan> = None;
    for entry in entries {
        let entry = entry.map_err(io_error("list a study's instances"))?;
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .map_err(io_error("read an instance's modification time"))?;
        scan = Some(match scan {
            None => InstanceScan {
                oldest: modified,
                newest: modified,
            },
            Some(s) => InstanceScan {
                oldest: s.oldest.min(modified),
                newest: s.newest.max(modified),
            },
        });
    }
    Ok(scan)
}

fn count_instances(dir: &Path) -> Result<usize, StudyCollectionError> {
    match std::fs::read_dir(dir) {
        Ok(entries) => Ok(entries
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .count()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(io_error("list a study's instances")(e)),
    }
}

fn read_record(claim: &Path) -> Result<StudyRecord, StudyCollectionError> {
    let bytes = std::fs::read(claim.join(STUDY_FILE)).map_err(io_error("read the study record"))?;
    serde_json::from_slice(&bytes).map_err(|e| StudyCollectionError::Io {
        action: "decode the study record",
        source: std::io::Error::new(std::io::ErrorKind::InvalidData, e),
    })
}

/// The attempts file of `claim`. A claim made just before a crash may have
/// none yet, which means no run has started.
fn read_claim_state(claim: &Path) -> Result<ClaimState, StudyCollectionError> {
    match std::fs::read(claim.join(ATTEMPTS_FILE)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| StudyCollectionError::Io {
            action: "decode the attempts file",
            source: std::io::Error::new(std::io::ErrorKind::InvalidData, e),
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ClaimState::default()),
        Err(e) => Err(io_error("read the attempts file")(e)),
    }
}

/// Replace the attempts file of `claim` with a rename, so a crash never
/// leaves half a file.
fn write_claim_state(claim: &Path, state: ClaimState) -> Result<(), StudyCollectionError> {
    let json = serde_json::to_vec(&state).map_err(|e| StudyCollectionError::Io {
        action: "encode the attempts file",
        source: std::io::Error::new(std::io::ErrorKind::InvalidData, e),
    })?;
    let temp = claim.join(format!("{}.tmp", ATTEMPTS_FILE));
    std::fs::write(&temp, json).map_err(io_error("write the attempts file"))?;
    std::fs::rename(&temp, claim.join(ATTEMPTS_FILE)).map_err(io_error("save the attempts file"))
}

#[cfg(test)]
pub(crate) mod tests;
