//! C-STORE study collection for `dicom_scp` endpoints with
//! `store_unit = "study"` (ADR 0002).
//!
//! Each C-STORE writes its instance into a per-study folder on disk and is
//! answered once the file is there. A sweep task claims a study once no
//! instance has arrived for the idle time, and runs the endpoint's pipeline
//! once for the whole study. The pipeline sees the study through
//! `RequestInProcess::local_study`.
//!
//! Layout under `<storage>/dimse-studies/<pipeline>/`:
//!
//! ```text
//! incoming/<uuid>.dcm             the adapter's copy while a C-STORE runs
//! staging/<study>/study.json      peer metadata and the StudyInstanceUID
//! staging/<study>/instances/      one <sop>.dcm per instance
//! .claimed/<claim>/               a claimed study, with attempts.json
//! .claimed/<claim>/package/       where middleware may build its package
//! failed/<claim>/                 a study whose runs all failed
//! ```
//!
//! Everything lives on disk, so a restart resumes staged and claimed
//! studies. A claim is named by a random id. Logs name that id, never a
//! StudyInstanceUID or a SOP Instance UID, because those identify a
//! patient's study.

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
const INSTANCES: &str = "instances";
const PACKAGE: &str = "package";
const STUDY_FILE: &str = "study.json";
const ATTEMPTS_FILE: &str = "attempts.json";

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
/// Messages never hold a UID or a path, because study folder names come
/// from StudyInstanceUIDs.
#[derive(Debug, thiserror::Error)]
pub(crate) enum StudyCollectionError {
    #[error("{0} is not a usable folder name")]
    UnusableName(&'static str),
    #[error("a different instance with the same SOP Instance UID is already staged")]
    ConflictingInstance,
    #[error("the staged instance is not a regular file")]
    NotARegularFile,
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

/// Runs the pipeline for a claimed study. `Ok` means the study reached its
/// destination and its claim may be removed.
#[async_trait]
pub(crate) trait StudyRunner: Send + Sync {
    async fn run_study(&self, run: StudyRun) -> Result<(), String>;
}

/// What to do with a claim after a failed run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AfterFailure {
    /// Run again at this time, in milliseconds since the Unix epoch.
    RetryAt(u64),
    /// Move the claim to `failed/`.
    GiveUp,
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

/// Collects C-STORE instances per study for one `(pipeline, endpoint)` and
/// runs the pipeline once per study.
pub(crate) struct StudyCollector {
    root: PathBuf,
    settings: StudyCollectionSettings,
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

impl StudyCollector {
    /// The collector root for `pipeline`: under global storage when set,
    /// otherwise under `./tmp`.
    pub(crate) fn root_for(pipeline: &str) -> Result<PathBuf, StudyCollectionError> {
        let name = uid_dir_name(pipeline, "the pipeline name")?;
        let base = match crate::globals::get_storage() {
            Some(storage) => storage.subpath_str("dimse-studies"),
            None => PathBuf::from("./tmp/dimse-studies"),
        };
        Ok(base.join(name))
    }

    /// A collector for `root`. Call `prepare` before staging into it.
    pub(crate) fn new(root: PathBuf, settings: StudyCollectionSettings) -> Self {
        Self { root, settings }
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

    /// Create the collector folders and remove copies left by C-STOREs that
    /// never finished. Those were never acknowledged, so the sender still
    /// holds them.
    pub(crate) fn prepare(&self) -> Result<(), StudyCollectionError> {
        for dir in [INCOMING, STAGING, CLAIMED, FAILED] {
            std::fs::create_dir_all(self.root.join(dir))
                .map_err(io_error("create the study collection folders"))?;
        }
        let leftovers =
            std::fs::read_dir(self.incoming_dir()).map_err(io_error("list the incoming folder"))?;
        for entry in leftovers {
            let entry = entry.map_err(io_error("list the incoming folder"))?;
            if let Err(e) = std::fs::remove_file(entry.path()) {
                tracing::warn!(
                    "dimse study collection: could not remove an unfinished copy: {}",
                    e
                );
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

    /// Put the instance at `instance` into its study folder.
    ///
    /// The instance is hard linked into place, so the folder never shows a
    /// half-written file. A resend with identical bytes counts as stored. A
    /// different file under the same SOP Instance UID fails, and nothing at
    /// the destination is followed or replaced. `instance` is left for the
    /// caller to remove.
    pub(crate) fn stage(
        &self,
        instance: &Path,
        study_uid: &str,
        sop_uid: &str,
        peer: HashMap<String, String>,
    ) -> Result<(), StudyCollectionError> {
        let study_dir = self
            .staging_dir()
            .join(uid_dir_name(study_uid, "the StudyInstanceUID")?);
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
        self.write_record_if_missing(study_dir, record)?;
        link_instance(instance, &instances.join(file_name))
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
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(io_error("save the study record")(e)),
        }
    }

    /// Claim each staged study that has been idle long enough, by renaming
    /// its folder into `.claimed/`. Returns the new claim ids.
    pub(crate) fn claim_idle(&self, now: SystemTime) -> Result<Vec<String>, StudyCollectionError> {
        let mut claimed = Vec::new();
        let entries =
            std::fs::read_dir(self.staging_dir()).map_err(io_error("list the staging folder"))?;
        for entry in entries {
            let entry = entry.map_err(io_error("list the staging folder"))?;
            // `file_type` does not follow symlinks, so only real folders count.
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let Some(newest) = newest_instance_time(&entry.path().join(INSTANCES))? else {
                continue;
            };
            if !is_idle(newest, now, self.settings.idle) {
                continue;
            }
            let claim_id = uuid::Uuid::new_v4().to_string();
            let claim = self.claimed_dir().join(&claim_id);
            match std::fs::rename(entry.path(), &claim) {
                Ok(()) => {}
                // Another sweep got there first.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(io_error("claim a staged study")(e)),
            }
            write_claim_state(&claim, ClaimState::default())?;
            tracing::info!(
                "dimse study collection: claimed study as claim {}",
                claim_id
            );
            claimed.push(claim_id);
        }
        Ok(claimed)
    }

    /// Run every claimed study that is due, one at a time.
    pub(crate) async fn run_due(&self, runner: &dyn StudyRunner, now: SystemTime) {
        let entries = match std::fs::read_dir(self.claimed_dir()) {
            Ok(entries) => entries,
            Err(e) => {
                tracing::error!(
                    "dimse study collection: could not list claimed studies: {}",
                    e
                );
                return;
            }
        };
        let mut claims: Vec<String> = entries
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect();
        claims.sort();
        for claim_id in claims {
            self.attempt(&claim_id, runner, now).await;
        }
    }

    /// Run one claimed study if it is due, then remove, keep or fail it.
    async fn attempt(&self, claim_id: &str, runner: &dyn StudyRunner, now: SystemTime) {
        let claim = self.claimed_dir().join(claim_id);
        let now_ms = millis_since_epoch(now);
        let mut state = match read_claim_state(&claim) {
            Ok(state) => state,
            Err(e) => {
                tracing::error!(
                    "dimse study collection: claim {} has an unreadable attempts file: {}",
                    claim_id,
                    e
                );
                self.move_to_failed(claim_id);
                return;
            }
        };
        if !is_due(state, now_ms) {
            return;
        }
        let record = match read_record(&claim) {
            Ok(record) => record,
            Err(e) => {
                tracing::error!(
                    "dimse study collection: claim {} has no usable study record: {}",
                    claim_id,
                    e
                );
                self.move_to_failed(claim_id);
                return;
            }
        };
        let instance_count = match count_instances(&claim.join(INSTANCES)) {
            Ok(count) => count,
            Err(e) => {
                tracing::error!(
                    "dimse study collection: could not list the instances of claim {}: {}",
                    claim_id,
                    e
                );
                return;
            }
        };
        if instance_count == 0 {
            // A study record whose first instance never arrived holds no data.
            tracing::warn!(
                "dimse study collection: claim {} holds no instance; removing it",
                claim_id
            );
            remove_claim(&claim, claim_id);
            return;
        }

        // Counted before the run, so a crash during the run still uses up
        // an attempt.
        state.attempts += 1;
        if let Err(e) = write_claim_state(&claim, state) {
            tracing::error!(
                "dimse study collection: could not save the attempts of claim {}: {}",
                claim_id,
                e
            );
            return;
        }

        let mut meta = record.peer;
        meta.insert("StudyInstanceUID".to_string(), record.study_instance_uid);
        let run = StudyRun {
            claim_id: claim_id.to_string(),
            meta,
            instance_count,
            local_study: LocalStudyFolder::new(claim.join(INSTANCES), claim.join(PACKAGE)),
        };
        match runner.run_study(run).await {
            Ok(()) => {
                tracing::info!(
                    "dimse study collection: claim {} ({} instance(s)) completed",
                    claim_id,
                    instance_count
                );
                remove_claim(&claim, claim_id);
            }
            Err(reason) => self.record_failure(claim_id, &claim, state, now_ms, &reason),
        }
    }

    fn record_failure(
        &self,
        claim_id: &str,
        claim: &Path,
        mut state: ClaimState,
        now_ms: u64,
        reason: &str,
    ) {
        match after_failure(state, &self.settings, now_ms) {
            AfterFailure::RetryAt(at) => {
                state.next_attempt_at_ms = at;
                tracing::warn!(
                    "dimse study collection: run {} of {} for claim {} failed; retrying in {} ms: {}",
                    state.attempts,
                    self.settings.max_attempts,
                    claim_id,
                    at.saturating_sub(now_ms),
                    reason
                );
                if let Err(e) = write_claim_state(claim, state) {
                    tracing::error!(
                        "dimse study collection: could not save the retry time of claim {}: {}",
                        claim_id,
                        e
                    );
                }
            }
            AfterFailure::GiveUp => {
                tracing::error!(
                    "dimse study collection: claim {} failed {} run(s); moving it to failed/: {}",
                    claim_id,
                    state.attempts,
                    reason
                );
                self.move_to_failed(claim_id);
            }
        }
    }

    /// Move a claim to `failed/`. The study is never deleted, so an operator
    /// can inspect or resend it.
    fn move_to_failed(&self, claim_id: &str) {
        let from = self.claimed_dir().join(claim_id);
        let to = self.failed_dir().join(claim_id);
        if let Err(e) = std::fs::rename(&from, &to) {
            tracing::error!(
                "dimse study collection: could not move claim {} to failed/: {}",
                claim_id,
                e
            );
        }
    }

    /// Claim idle studies, then run the claims that are due.
    pub(crate) async fn sweep(&self, runner: &dyn StudyRunner, now: SystemTime) {
        if let Err(e) = self.claim_idle(now) {
            tracing::error!(
                "dimse study collection: claiming idle studies failed: {}",
                e
            );
        }
        self.run_due(runner, now).await;
    }

    /// The pause between sweeps.
    fn sweep_interval(&self) -> Duration {
        self.settings.idle.min(MAX_SWEEP_INTERVAL)
    }

    /// Sweep until `shutdown` fires. A run in progress finishes first, unless
    /// the adapter aborts the task after its stop timeout. Its claim then
    /// stays in `.claimed/` and runs again after a restart.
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
                self.sweep(runner.as_ref(), SystemTime::now()).await;
            }
        })
    }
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

/// The newest modification time of the instances in `dir`, or `None` when
/// it holds none.
fn newest_instance_time(dir: &Path) -> Result<Option<SystemTime>, StudyCollectionError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_error("list a study's instances")(e)),
    };
    let mut newest = None;
    for entry in entries {
        let entry = entry.map_err(io_error("list a study's instances"))?;
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .map_err(io_error("read an instance's modification time"))?;
        newest = Some(newest.map_or(modified, |n: SystemTime| n.max(modified)));
    }
    Ok(newest)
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

fn remove_claim(claim: &Path, claim_id: &str) {
    if let Err(e) = std::fs::remove_dir_all(claim) {
        tracing::warn!(
            "dimse study collection: could not remove claim {}: {}",
            claim_id,
            e
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn settings() -> StudyCollectionSettings {
        StudyCollectionSettings {
            idle: Duration::from_millis(100),
            max_attempts: 3,
            retry_base: Duration::from_millis(1000),
        }
    }

    fn collector(dir: &Path) -> StudyCollector {
        let collector = StudyCollector::new(dir.join("root"), settings());
        collector.prepare().expect("prepare");
        collector
    }

    /// Write an instance file into the incoming folder, as the adapter does.
    fn received(collector: &StudyCollector, bytes: &[u8]) -> PathBuf {
        let path = collector
            .incoming_dir()
            .join(format!("{}.dcm", uuid::Uuid::new_v4()));
        std::fs::write(&path, bytes).expect("write instance");
        path
    }

    fn peer() -> HashMap<String, String> {
        HashMap::from([
            ("remote_addr".to_string(), "127.0.0.1".to_string()),
            ("remote_port".to_string(), "4242".to_string()),
        ])
    }

    fn stage(
        collector: &StudyCollector,
        study: &str,
        sop: &str,
        bytes: &[u8],
    ) -> Result<(), StudyCollectionError> {
        let path = received(collector, bytes);
        let result = collector.stage(&path, study, sop, peer());
        let _ = std::fs::remove_file(&path);
        result
    }

    fn later() -> SystemTime {
        SystemTime::now() + Duration::from_secs(60)
    }

    fn dirs_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(|e| e.ok())
                    .filter_map(|e| e.file_name().into_string().ok())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    /// A runner that records each run and answers from a fixed result.
    struct FakeRunner {
        runs: Mutex<Vec<StudyRun>>,
        fail: bool,
        calls: AtomicUsize,
    }

    impl FakeRunner {
        fn new(fail: bool) -> Self {
            Self {
                runs: Mutex::new(Vec::new()),
                fail,
                calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl StudyRunner for FakeRunner {
        async fn run_study(&self, run: StudyRun) -> Result<(), String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.runs.lock().unwrap().push(run);
            if self.fail {
                Err("upstream refused the study".to_string())
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn stages_an_instance_with_its_study_record() {
        let dir = tempfile::tempdir().unwrap();
        let c = collector(dir.path());

        stage(&c, "1.2.3", "1.2.3.1", b"instance").expect("staged");

        let study = c.staging_dir().join("1.2.3");
        assert_eq!(
            std::fs::read(study.join(INSTANCES).join("1.2.3.1.dcm")).unwrap(),
            b"instance"
        );
        let record = read_record(&study).expect("record");
        assert_eq!(record.study_instance_uid, "1.2.3");
        assert_eq!(record.peer, peer());
        assert!(
            dirs_in(&c.incoming_dir()).is_empty(),
            "no temporary file is left"
        );
    }

    #[test]
    fn an_identical_resend_counts_as_stored() {
        let dir = tempfile::tempdir().unwrap();
        let c = collector(dir.path());

        stage(&c, "1.2.3", "1.2.3.1", b"instance").expect("first");
        stage(&c, "1.2.3", "1.2.3.1", b"instance").expect("identical resend");

        assert_eq!(
            dirs_in(&c.staging_dir().join("1.2.3").join(INSTANCES)),
            vec!["1.2.3.1.dcm"]
        );
    }

    #[test]
    fn a_resend_with_different_bytes_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let c = collector(dir.path());

        stage(&c, "1.2.3", "1.2.3.1", b"instance").expect("first");
        let error = stage(&c, "1.2.3", "1.2.3.1", b"tampered").expect_err("different bytes");

        assert!(
            matches!(error, StudyCollectionError::ConflictingInstance),
            "{error}"
        );
        let kept = c
            .staging_dir()
            .join("1.2.3")
            .join(INSTANCES)
            .join("1.2.3.1.dcm");
        assert_eq!(std::fs::read(kept).unwrap(), b"instance");
    }

    #[test]
    fn two_studies_stay_apart() {
        let dir = tempfile::tempdir().unwrap();
        let c = collector(dir.path());

        stage(&c, "1.study.A", "1.a.1", b"a1").unwrap();
        stage(&c, "1.study.B", "1.b.1", b"b1").unwrap();
        stage(&c, "1.study.A", "1.a.2", b"a2").unwrap();

        assert_eq!(dirs_in(&c.staging_dir()), vec!["1.study.A", "1.study.B"]);
        assert_eq!(
            dirs_in(&c.staging_dir().join("1.study.A").join(INSTANCES)),
            vec!["1.a.1.dcm", "1.a.2.dcm"]
        );
        assert_eq!(
            dirs_in(&c.staging_dir().join("1.study.B").join(INSTANCES)),
            vec!["1.b.1.dcm"]
        );
    }

    #[test]
    fn dot_uids_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let c = collector(dir.path());

        for uid in ["", ".", ".."] {
            let error = stage(&c, uid, "1.2.3.1", b"instance").expect_err("study uid");
            assert!(
                matches!(error, StudyCollectionError::UnusableName(_)),
                "{uid:?}"
            );
            let error = stage(&c, "1.2.3", uid, b"instance").expect_err("sop uid");
            assert!(
                matches!(error, StudyCollectionError::UnusableName(_)),
                "{uid:?}"
            );
        }
        assert!(!dir.path().join("root").join("1.2.3.1.dcm").exists());
        assert!(!c.root.join(STUDY_FILE).exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_at_the_destination_is_never_followed_or_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let c = collector(dir.path());
        let target = dir.path().join("target.txt");
        std::fs::write(&target, b"instance").unwrap();
        let instances = c.staging_dir().join("1.2.3").join(INSTANCES);
        std::fs::create_dir_all(&instances).unwrap();
        let destination = instances.join("1.2.3.1.dcm");
        std::os::unix::fs::symlink(&target, &destination).unwrap();

        // Same bytes as the symlink's target, so following it would pass.
        let error = stage(&c, "1.2.3", "1.2.3.1", b"instance").expect_err("symlink");

        assert!(
            matches!(error, StudyCollectionError::NotARegularFile),
            "{error}"
        );
        assert!(std::fs::symlink_metadata(&destination)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(&target).unwrap(), b"instance");
    }

    #[test]
    fn claims_only_studies_that_are_idle() {
        let dir = tempfile::tempdir().unwrap();
        let c = collector(dir.path());
        stage(&c, "1.2.3", "1.2.3.1", b"instance").unwrap();

        assert!(
            c.claim_idle(SystemTime::now()).unwrap().is_empty(),
            "too recent"
        );

        let claims = c.claim_idle(later()).unwrap();
        assert_eq!(claims.len(), 1);
        assert!(dirs_in(&c.staging_dir()).is_empty());
        let claim = c.claimed_dir().join(&claims[0]);
        assert!(claim.join(INSTANCES).join("1.2.3.1.dcm").exists());
        assert_eq!(read_claim_state(&claim).unwrap(), ClaimState::default());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_successful_run_removes_the_claim() {
        let dir = tempfile::tempdir().unwrap();
        let c = collector(dir.path());
        stage(&c, "1.2.3", "1.2.3.1", b"one").unwrap();
        stage(&c, "1.2.3", "1.2.3.2", b"two").unwrap();
        let runner = FakeRunner::new(false);

        c.sweep(&runner, later()).await;

        let runs = runner.runs.lock().unwrap();
        assert_eq!(runs.len(), 1, "one run for the study");
        assert_eq!(runs[0].instance_count, 2);
        assert_eq!(
            runs[0].meta.get("StudyInstanceUID").map(String::as_str),
            Some("1.2.3")
        );
        assert_eq!(
            runs[0].meta.get("remote_addr").map(String::as_str),
            Some("127.0.0.1")
        );
        assert!(runs[0]
            .local_study
            .package_dir()
            .starts_with(c.claimed_dir()));
        assert!(dirs_in(&c.claimed_dir()).is_empty());
        assert!(dirs_in(&c.failed_dir()).is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_failing_study_is_retried_with_backoff_then_moved_to_failed() {
        let dir = tempfile::tempdir().unwrap();
        let c = collector(dir.path());
        stage(&c, "1.2.3", "1.2.3.1", b"one").unwrap();
        let runner = FakeRunner::new(true);
        let start = later();

        c.sweep(&runner, start).await;
        assert_eq!(runner.calls.load(Ordering::SeqCst), 1);
        let claim_id = dirs_in(&c.claimed_dir()).pop().expect("claim kept");
        let state = read_claim_state(&c.claimed_dir().join(&claim_id)).unwrap();
        assert_eq!(state.attempts, 1);
        assert_eq!(state.next_attempt_at_ms, millis_since_epoch(start) + 1000);

        // Not due yet.
        c.sweep(&runner, start + Duration::from_millis(500)).await;
        assert_eq!(runner.calls.load(Ordering::SeqCst), 1);

        c.sweep(&runner, start + Duration::from_millis(1000)).await;
        assert_eq!(runner.calls.load(Ordering::SeqCst), 2);
        let state = read_claim_state(&c.claimed_dir().join(&claim_id)).unwrap();
        assert_eq!(
            state.next_attempt_at_ms,
            millis_since_epoch(start) + 1000 + 2000,
            "the second wait doubles"
        );

        c.sweep(&runner, start + Duration::from_millis(3000)).await;
        assert_eq!(runner.calls.load(Ordering::SeqCst), 3);
        assert!(dirs_in(&c.claimed_dir()).is_empty());
        let failed = c.failed_dir().join(&claim_id);
        assert!(
            failed.join(INSTANCES).join("1.2.3.1.dcm").exists(),
            "the study is kept"
        );

        c.sweep(&runner, start + Duration::from_secs(3600)).await;
        assert_eq!(
            runner.calls.load(Ordering::SeqCst),
            3,
            "a failed study never runs again"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_restart_resumes_staged_and_claimed_studies() {
        let dir = tempfile::tempdir().unwrap();
        let first = collector(dir.path());
        stage(&first, "1.study.A", "1.a.1", b"a").unwrap();
        stage(&first, "1.study.B", "1.b.1", b"b").unwrap();
        // A and B are claimed before the stop, C is still staged.
        let claimed = first.claim_idle(later()).unwrap();
        assert_eq!(claimed.len(), 2);
        stage(&first, "1.study.C", "1.c.1", b"c").unwrap();
        // A copy from a C-STORE that never finished.
        received(&first, b"partial");
        drop(first);

        let second = collector(dir.path());
        assert!(
            dirs_in(&second.incoming_dir()).is_empty(),
            "unfinished copies are removed"
        );
        let runner = FakeRunner::new(false);
        second.sweep(&runner, later()).await;

        let mut studies: Vec<String> = runner
            .runs
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.meta["StudyInstanceUID"].clone())
            .collect();
        studies.sort();
        assert_eq!(studies, vec!["1.study.A", "1.study.B", "1.study.C"]);
        assert!(dirs_in(&second.claimed_dir()).is_empty());
        assert!(dirs_in(&second.staging_dir()).is_empty());
    }

    #[test]
    fn a_second_collector_cannot_use_the_same_root() {
        let dir = tempfile::tempdir().unwrap();
        let c = collector(dir.path());
        let registration = c.register("pipe").expect("first");

        let error = collector(dir.path())
            .register("pipe")
            .err()
            .expect("second");
        assert!(matches!(error, StudyCollectionError::RootInUse(_)));

        drop(registration);
        assert!(collector(dir.path()).register("pipe").is_ok());
    }

    #[test]
    fn retry_delay_doubles_and_is_capped() {
        let base = Duration::from_millis(1000);
        assert_eq!(retry_delay(base, 1), Duration::from_millis(1000));
        assert_eq!(retry_delay(base, 2), Duration::from_millis(2000));
        assert_eq!(retry_delay(base, 4), Duration::from_millis(8000));
        assert_eq!(retry_delay(base, 40), MAX_RETRY_DELAY);
    }

    /// The study UID identifies a patient's study. A failed run is logged at
    /// WARN and ERROR, the levels that reach production logs.
    #[tokio::test(flavor = "current_thread")]
    async fn logs_never_contain_the_study_uid() {
        let marker = "1.2.826.0.1.424242.987654";
        let dir = tempfile::tempdir().unwrap();
        let c = StudyCollector::new(
            dir.path().join("root"),
            StudyCollectionSettings {
                max_attempts: 1,
                ..settings()
            },
        );
        c.prepare().unwrap();
        stage(&c, marker, "1.2.826.0.1.424242.1", b"one").unwrap();
        let (log, _guard) = crate::logging::test_capture::capture_debug();

        c.sweep(&FakeRunner::new(true), later()).await;

        let text = log.contents();
        assert!(text.contains("moving it to failed/"), "log: {text}");
        assert!(!text.contains(marker), "study UID leaked: {text}");
        assert!(!text.contains("424242"), "a UID leaked: {text}");
    }
}
