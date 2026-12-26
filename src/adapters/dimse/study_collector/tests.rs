use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

const PEER_IP: &str = "127.0.0.1";
const PEER_AE: &str = "TEST_SCU";

fn settings() -> StudyCollectionSettings {
    StudyCollectionSettings {
        idle: Duration::from_millis(100),
        max_attempts: 3,
        retry_base: Duration::from_millis(1000),
        max_instances: 10_000,
        max_age: Duration::from_secs(3600),
    }
}

fn collector_with(dir: &Path, settings: StudyCollectionSettings) -> Arc<StudyCollector> {
    let collector = StudyCollector::new(dir.join("root"), settings);
    collector.prepare().expect("prepare");
    Arc::new(collector)
}

fn collector(dir: &Path) -> Arc<StudyCollector> {
    collector_with(dir, settings())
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
        ("remote_addr".to_string(), PEER_IP.to_string()),
        ("remote_port".to_string(), "4242".to_string()),
    ])
}

fn key(study: &str) -> String {
    staging_key(study, PEER_IP, PEER_AE)
}

fn stage(
    collector: &StudyCollector,
    study: &str,
    sop: &str,
    bytes: &[u8],
) -> Result<(), StudyCollectionError> {
    let path = received(collector, bytes);
    let result = collector.stage(&path, &key(study), study, sop, peer());
    let _ = std::fs::remove_file(&path);
    result
}

fn later() -> SystemTime {
    SystemTime::now() + Duration::from_secs(60)
}

fn names_in(dir: &Path) -> Vec<String> {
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

/// A runner that records each run and answers with a fixed outcome.
struct FakeRunner {
    runs: Mutex<Vec<StudyRun>>,
    outcome: Result<(), RunFailure>,
    calls: AtomicUsize,
}

impl FakeRunner {
    fn answering(outcome: Result<(), RunFailure>) -> Self {
        Self {
            runs: Mutex::new(Vec::new()),
            outcome,
            calls: AtomicUsize::new(0),
        }
    }

    fn ok() -> Self {
        Self::answering(Ok(()))
    }

    fn failing() -> Self {
        Self::answering(Err(RunFailure::Failed {
            kind: "store rejected",
            status: Some(502),
        }))
    }
}

#[async_trait]
impl StudyRunner for FakeRunner {
    async fn run_study(&self, mut run: StudyRun) -> Result<(), RunFailure> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        // Keep the paths, not the claim's lock: a real run ends and drops it.
        run.local_study = LocalStudyFolder::new(
            run.local_study.instances_dir().to_path_buf(),
            run.local_study.package_dir().to_path_buf(),
        );
        self.runs.lock().unwrap().push(run);
        self.outcome
    }
}

async fn sweep(c: &Arc<StudyCollector>, runner: &dyn StudyRunner, now: SystemTime) {
    c.sweep(runner, now, &CancellationToken::new()).await;
}

#[test]
fn stages_an_instance_with_its_study_record() {
    let dir = tempfile::tempdir().unwrap();
    let c = collector(dir.path());

    stage(&c, "1.2.3", "1.2.3.1", b"instance").expect("staged");

    let study = c.staging_dir().join(key("1.2.3"));
    assert_eq!(
        std::fs::read(study.join(INSTANCES).join("1.2.3.1.dcm")).unwrap(),
        b"instance"
    );
    let record = read_record(&study).expect("record");
    assert_eq!(record.study_instance_uid, "1.2.3");
    assert_eq!(record.peer, peer());
    assert!(
        names_in(&c.incoming_dir()).is_empty(),
        "no temporary file is left"
    );
}

#[test]
fn the_staging_folder_is_keyed_by_peer_and_holds_no_uid() {
    let dir = tempfile::tempdir().unwrap();
    let c = collector(dir.path());
    let study = "1.2.826.0.1.424242";

    for (ip, ae) in [("10.0.0.1", "A"), ("10.0.0.2", "A"), ("10.0.0.1", "B")] {
        let path = received(&c, b"instance");
        c.stage(&path, &staging_key(study, ip, ae), study, "1.1", peer())
            .expect("staged");
    }

    let folders = names_in(&c.staging_dir());
    assert_eq!(folders.len(), 3, "each peer gets its own study");
    for folder in folders {
        assert!(!folder.contains("424242"), "{folder}");
        assert_eq!(folder.len(), 32);
    }
}

#[test]
fn an_identical_resend_counts_as_stored() {
    let dir = tempfile::tempdir().unwrap();
    let c = collector(dir.path());

    stage(&c, "1.2.3", "1.2.3.1", b"instance").expect("first");
    stage(&c, "1.2.3", "1.2.3.1", b"instance").expect("identical resend");

    assert_eq!(
        names_in(&c.staging_dir().join(key("1.2.3")).join(INSTANCES)),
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
        .join(key("1.2.3"))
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

    assert_eq!(names_in(&c.staging_dir()).len(), 2);
    assert_eq!(
        names_in(&c.staging_dir().join(key("1.study.A")).join(INSTANCES)),
        vec!["1.a.1.dcm", "1.a.2.dcm"]
    );
    assert_eq!(
        names_in(&c.staging_dir().join(key("1.study.B")).join(INSTANCES)),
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
    assert!(!c.root.join("1.2.3.1.dcm").exists());
    assert!(!c.staging_dir().join("1.2.3.1.dcm").exists());
}

#[cfg(unix)]
#[test]
fn a_symlink_at_the_destination_is_never_followed_or_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let c = collector(dir.path());
    let target = dir.path().join("target.txt");
    std::fs::write(&target, b"instance").unwrap();
    let instances = c.staging_dir().join(key("1.2.3")).join(INSTANCES);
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
fn a_study_at_its_instance_limit_refuses_new_instances() {
    let dir = tempfile::tempdir().unwrap();
    let c = collector_with(
        dir.path(),
        StudyCollectionSettings {
            max_instances: 2,
            ..settings()
        },
    );

    stage(&c, "1.2.3", "1.2.3.1", b"one").unwrap();
    stage(&c, "1.2.3", "1.2.3.2", b"two").unwrap();
    let error = stage(&c, "1.2.3", "1.2.3.3", b"three").expect_err("full");

    assert!(
        matches!(error, StudyCollectionError::StudyFull { limit: 2 }),
        "{error}"
    );
    stage(&c, "1.2.3", "1.2.3.2", b"two").expect("a resend is not a new instance");
    stage(&c, "1.other", "1.o.1", b"one").expect("another study has its own limit");
}

/// A sweep claims the folder between `create_dir_all` and the link. The
/// instance must land in a new folder for the same study.
#[test]
fn staging_retries_into_a_new_folder_when_a_sweep_claims_it() {
    let dir = tempfile::tempdir().unwrap();
    let c = collector(dir.path());
    let claimed = dir.path().join("claimed-meanwhile");
    let moved = claimed.clone();
    let mut fired = false;
    *c.before_link.lock().unwrap() = Some(Box::new(move |study_dir: &Path| {
        if !fired {
            fired = true;
            std::fs::rename(study_dir, &moved).expect("claim the folder");
        }
    }));

    stage(&c, "1.2.3", "1.2.3.1", b"instance").expect("staged on retry");

    let study = c.staging_dir().join(key("1.2.3"));
    assert!(study.join(INSTANCES).join("1.2.3.1.dcm").is_file());
    assert!(study.join(STUDY_FILE).is_file());
    assert!(names_in(&claimed.join(INSTANCES)).is_empty());
}

#[test]
fn claims_only_studies_that_are_idle() {
    let dir = tempfile::tempdir().unwrap();
    let c = collector(dir.path());
    stage(&c, "1.2.3", "1.2.3.1", b"instance").unwrap();

    assert!(
        c.claim_idle(SystemTime::now()).unwrap().claimed.is_empty(),
        "too recent"
    );

    let claims = c.claim_idle(later()).unwrap().claimed;
    assert_eq!(claims.len(), 1);
    assert!(names_in(&c.staging_dir()).is_empty());
    let claim = c.claimed_dir().join(&claims[0]);
    assert!(claim.join(INSTANCES).join("1.2.3.1.dcm").exists());
    let state = read_claim_state(&claim).unwrap();
    assert_eq!(state.attempts, 0);
    assert!(state.claimed_at_ms > 0, "the claim time is recorded");
}

#[test]
fn a_study_past_its_maximum_age_is_claimed_while_it_is_busy() {
    let dir = tempfile::tempdir().unwrap();
    let c = collector_with(
        dir.path(),
        StudyCollectionSettings {
            idle: Duration::from_secs(3600),
            max_age: Duration::from_secs(10),
            ..settings()
        },
    );
    stage(&c, "1.2.3", "1.2.3.1", b"instance").unwrap();
    let _in_flight = c.begin_store(&key("1.2.3"));

    assert!(c.claim_idle(SystemTime::now()).unwrap().claimed.is_empty());
    assert_eq!(c.claim_idle(later()).unwrap().claimed.len(), 1);
}

#[test]
fn a_store_in_progress_holds_back_the_claim() {
    let dir = tempfile::tempdir().unwrap();
    let c = collector(dir.path());
    stage(&c, "1.2.3", "1.2.3.1", b"instance").unwrap();

    let in_flight = c.begin_store(&key("1.2.3"));
    let second = c.begin_store(&key("1.2.3"));
    drop(second);
    assert!(c.claim_idle(later()).unwrap().claimed.is_empty());

    drop(in_flight);
    assert_eq!(c.in_flight(&key("1.2.3")), 0);
    assert_eq!(c.claim_idle(later()).unwrap().claimed.len(), 1);
}

#[test]
fn an_idle_staging_folder_with_no_instance_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let c = collector(dir.path());
    let empty = c.staging_dir().join("empty-study");
    std::fs::create_dir_all(empty.join(INSTANCES)).unwrap();
    std::fs::write(empty.join(STUDY_FILE), b"{}").unwrap();

    let busy = c.begin_store("empty-study");
    let report = c.claim_idle(later()).unwrap();
    assert!(report.removed_empty.is_empty(), "a store is in progress");
    drop(busy);

    let report = c.claim_idle(later()).unwrap();
    assert_eq!(report.removed_empty, vec!["empty-study".to_string()]);
    assert!(report.claimed.is_empty());
    assert!(names_in(&c.staging_dir()).is_empty());
    assert!(names_in(&c.root.join(DONE)).is_empty());
}

#[test]
fn one_bad_staging_folder_does_not_stop_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let c = collector(dir.path());
    stage(&c, "1.2.3", "1.2.3.1", b"instance").unwrap();
    // `instances` is a file, so listing it fails.
    let bad = c.staging_dir().join("bad-study");
    std::fs::create_dir_all(&bad).unwrap();
    std::fs::write(bad.join(INSTANCES), b"not a folder").unwrap();

    let report = c.claim_idle(later()).unwrap();

    assert_eq!(report.claimed.len(), 1);
    assert_eq!(report.errors.len(), 1);
    assert_eq!(report.errors[0].0, "bad-study");
}

#[tokio::test(flavor = "current_thread")]
async fn a_successful_run_removes_the_claim() {
    let dir = tempfile::tempdir().unwrap();
    let c = collector(dir.path());
    stage(&c, "1.2.3", "1.2.3.1", b"one").unwrap();
    stage(&c, "1.2.3", "1.2.3.2", b"two").unwrap();
    let runner = FakeRunner::ok();

    sweep(&c, &runner, later()).await;

    let runs = runner.runs.lock().unwrap();
    assert_eq!(runs.len(), 1, "one run for the study");
    assert_eq!(runs[0].instance_count, 2);
    assert_eq!(
        runs[0].meta.get("StudyInstanceUID").map(String::as_str),
        Some("1.2.3")
    );
    assert_eq!(
        runs[0].meta.get("remote_addr").map(String::as_str),
        Some(PEER_IP)
    );
    assert!(runs[0]
        .local_study
        .package_dir()
        .starts_with(c.claimed_dir()));
    assert!(names_in(&c.claimed_dir()).is_empty());
    assert!(names_in(&c.failed_dir()).is_empty());
    assert!(names_in(&c.root.join(DONE)).is_empty(), "removal finishes");
}

#[tokio::test(flavor = "current_thread")]
async fn a_local_access_denial_moves_the_study_to_failed_without_a_retry() {
    let dir = tempfile::tempdir().unwrap();
    let c = collector(dir.path());
    stage(&c, "1.2.3", "1.2.3.1", b"one").unwrap();
    let runner = FakeRunner::answering(Err(RunFailure::Denied { status: 403 }));

    sweep(&c, &runner, later()).await;
    sweep(&c, &runner, later() + Duration::from_secs(3600)).await;

    assert_eq!(runner.calls.load(Ordering::SeqCst), 1, "never retried");
    assert!(names_in(&c.claimed_dir()).is_empty());
    let failed = names_in(&c.failed_dir());
    assert_eq!(failed.len(), 1);
    assert_eq!(
        std::fs::read(
            c.failed_dir()
                .join(&failed[0])
                .join(INSTANCES)
                .join("1.2.3.1.dcm")
        )
        .unwrap(),
        b"one",
        "the instance is kept"
    );
}

/// A study run never deletes data. Only a successful run removes its
/// claim. Every failure, of any kind, ends with the study in `failed/`.
#[tokio::test(flavor = "current_thread")]
async fn no_run_failure_deletes_a_study() {
    for outcome in [
        Err(RunFailure::Denied { status: 403 }),
        Err(RunFailure::Denied { status: 429 }),
        Err(RunFailure::Failed {
            kind: "store rejected",
            status: Some(401),
        }),
        Err(RunFailure::Failed {
            kind: "pipeline error",
            status: None,
        }),
    ] {
        assert!(study_is_kept_after(outcome).await, "{outcome:?}");
    }
    assert!(!study_is_kept_after(Ok(())).await, "a success removes it");
}

#[tokio::test(flavor = "current_thread")]
async fn a_failing_study_is_retried_with_backoff_then_moved_to_failed() {
    let dir = tempfile::tempdir().unwrap();
    let c = collector(dir.path());
    stage(&c, "1.2.3", "1.2.3.1", b"one").unwrap();
    let runner = FakeRunner::failing();
    let start = later();

    sweep(&c, &runner, start).await;
    assert_eq!(runner.calls.load(Ordering::SeqCst), 1);
    let claim_id = names_in(&c.claimed_dir()).pop().expect("claim kept");
    let state = read_claim_state(&c.claimed_dir().join(&claim_id)).unwrap();
    assert_eq!(state.attempts, 1);
    assert_eq!(state.next_attempt_at_ms, millis_since_epoch(start) + 1000);

    // Not due yet.
    sweep(&c, &runner, start + Duration::from_millis(500)).await;
    assert_eq!(runner.calls.load(Ordering::SeqCst), 1);

    sweep(&c, &runner, start + Duration::from_millis(1000)).await;
    assert_eq!(runner.calls.load(Ordering::SeqCst), 2);
    let state = read_claim_state(&c.claimed_dir().join(&claim_id)).unwrap();
    assert_eq!(
        state.next_attempt_at_ms,
        millis_since_epoch(start) + 1000 + 2000,
        "the second wait doubles"
    );

    sweep(&c, &runner, start + Duration::from_millis(3000)).await;
    assert_eq!(runner.calls.load(Ordering::SeqCst), 3);
    assert!(names_in(&c.claimed_dir()).is_empty());
    let failed = c.failed_dir().join(&claim_id);
    assert!(
        failed.join(INSTANCES).join("1.2.3.1.dcm").exists(),
        "the study is kept"
    );

    sweep(&c, &runner, start + Duration::from_secs(3600)).await;
    assert_eq!(
        runner.calls.load(Ordering::SeqCst),
        3,
        "a failed study never runs again"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn an_instance_count_failure_counts_as_a_failed_run() {
    let dir = tempfile::tempdir().unwrap();
    let c = collector(dir.path());
    let claim = c.claimed_dir().join("claim-1");
    std::fs::create_dir_all(&claim).unwrap();
    std::fs::write(
        claim.join(STUDY_FILE),
        serde_json::to_vec(&StudyRecord {
            study_instance_uid: "1.2.3".to_string(),
            peer: peer(),
        })
        .unwrap(),
    )
    .unwrap();
    // `instances` is a file, so counting fails.
    std::fs::write(claim.join(INSTANCES), b"not a folder").unwrap();
    let runner = FakeRunner::ok();
    let now = later();

    sweep(&c, &runner, now).await;

    assert_eq!(runner.calls.load(Ordering::SeqCst), 0);
    let state = read_claim_state(&claim).unwrap();
    assert_eq!(state.attempts, 1);
    assert_eq!(state.next_attempt_at_ms, millis_since_epoch(now) + 1000);
}

#[tokio::test(flavor = "current_thread")]
async fn a_locked_claim_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let c = collector(dir.path());
    stage(&c, "1.2.3", "1.2.3.1", b"one").unwrap();
    let claim_id = c.claim_idle(later()).unwrap().claimed.pop().unwrap();
    let claim = c.claimed_dir().join(&claim_id);
    let held = lock_claim(&claim).unwrap().expect("first lock");
    let runner = FakeRunner::ok();

    sweep(&c, &runner, later()).await;
    assert_eq!(runner.calls.load(Ordering::SeqCst), 0);
    assert_eq!(read_claim_state(&claim).unwrap().attempts, 0);

    drop(held);
    sweep(&c, &runner, later()).await;
    assert_eq!(runner.calls.load(Ordering::SeqCst), 1);
}

/// A runner that waits until it is dropped.
struct HangingRunner {
    started: tokio::sync::Notify,
}

#[async_trait]
impl StudyRunner for HangingRunner {
    async fn run_study(&self, _run: StudyRun) -> Result<(), RunFailure> {
        self.started.notify_one();
        std::future::pending().await
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_shutdown_during_a_run_does_not_count_an_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let c = collector(dir.path());
    stage(&c, "1.2.3", "1.2.3.1", b"one").unwrap();
    let runner = HangingRunner {
        started: tokio::sync::Notify::new(),
    };
    let cancel = CancellationToken::new();

    tokio::join!(c.sweep(&runner, later(), &cancel), async {
        runner.started.notified().await;
        cancel.cancel();
    });

    let claim_id = names_in(&c.claimed_dir()).pop().expect("claim kept");
    let claim = c.claimed_dir().join(claim_id);
    assert_eq!(read_claim_state(&claim).unwrap().attempts, 0);
    assert!(
        lock_claim(&claim).unwrap().is_some(),
        "the lock is released"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_restart_resumes_staged_and_claimed_studies() {
    let dir = tempfile::tempdir().unwrap();
    let first = collector(dir.path());
    stage(&first, "1.study.A", "1.a.1", b"a").unwrap();
    stage(&first, "1.study.B", "1.b.1", b"b").unwrap();
    // A and B are claimed before the stop, C is still staged.
    let claimed = first.claim_idle(later()).unwrap().claimed;
    assert_eq!(claimed.len(), 2);
    stage(&first, "1.study.C", "1.c.1", b"c").unwrap();
    // A copy from a C-STORE that never finished, and a half-done removal.
    received(&first, b"partial");
    std::fs::create_dir_all(first.root.join(DONE).join("old")).unwrap();
    drop(first);

    let second = collector(dir.path());
    assert!(
        names_in(&second.incoming_dir()).is_empty(),
        "unfinished copies are removed"
    );
    assert!(names_in(&second.root.join(DONE)).is_empty());
    let runner = FakeRunner::ok();
    sweep(&second, &runner, later()).await;

    let mut studies: Vec<String> = runner
        .runs
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.meta["StudyInstanceUID"].clone())
        .collect();
    studies.sort();
    assert_eq!(studies, vec!["1.study.A", "1.study.B", "1.study.C"]);
    assert!(names_in(&second.claimed_dir()).is_empty());
    assert!(names_in(&second.staging_dir()).is_empty());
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
pub(crate) async fn failure_log(outcome: Result<(), RunFailure>, study_uid: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let c = collector_with(
        dir.path(),
        StudyCollectionSettings {
            max_attempts: 1,
            ..settings()
        },
    );
    stage(&c, study_uid, "1.2.826.0.1.424242.1", b"one").unwrap();
    let (log, _guard) = crate::logging::test_capture::capture_debug();

    sweep(&c, &FakeRunner::answering(outcome), later()).await;

    log.contents()
}

#[tokio::test(flavor = "current_thread")]
async fn logs_never_contain_the_study_uid() {
    let marker = "1.2.826.0.1.424242.987654";
    let text = failure_log(
        Err(RunFailure::Failed {
            kind: "store rejected",
            status: Some(200),
        }),
        marker,
    )
    .await;

    assert!(text.contains("moving it to failed/"), "log: {text}");
    assert!(text.contains("store rejected, status 200"), "log: {text}");
    assert!(!text.contains(marker), "study UID leaked: {text}");
    assert!(!text.contains("424242"), "a UID leaked: {text}");

    let text = failure_log(Err(RunFailure::Denied { status: 429 }), marker).await;
    assert!(
        text.contains("failed (denied, status 429); moving it to failed/"),
        "log: {text}"
    );
    assert!(!text.contains("424242"), "a UID leaked: {text}");
}

/// A C-STORE finishes linking after the sweep judged the folder empty and
/// before it moved it. The instance was acknowledged, so it must survive as
/// a claim.
#[test]
fn an_instance_staged_during_empty_folder_removal_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let c = collector(dir.path());
    let key = key("1.2.3");
    let study = c.staging_dir().join(&key);
    std::fs::create_dir_all(study.join(INSTANCES)).unwrap();
    std::fs::write(
        study.join(STUDY_FILE),
        serde_json::to_vec(&StudyRecord {
            study_instance_uid: "1.2.3".to_string(),
            peer: peer(),
        })
        .unwrap(),
    )
    .unwrap();
    *c.before_claim.lock().unwrap() = Some(Box::new(|study_dir: &Path| {
        std::fs::write(study_dir.join(INSTANCES).join("1.2.3.1.dcm"), b"acked").unwrap();
    }));

    let report = c.claim_idle(later()).unwrap();

    assert!(
        report.removed_empty.is_empty(),
        "{:?}",
        report.removed_empty
    );
    assert_eq!(report.claimed.len(), 1);
    let claim = c.claimed_dir().join(&report.claimed[0]);
    assert_eq!(
        std::fs::read(claim.join(INSTANCES).join("1.2.3.1.dcm")).unwrap(),
        b"acked"
    );
}

/// A 401, 403 or 429 from the upstream is a `Failed` run: the study is
/// retried, then kept in `failed/`, never deleted.
#[tokio::test(flavor = "current_thread")]
async fn an_upstream_denial_status_is_retried_then_kept() {
    for status in [401u16, 403, 429] {
        let dir = tempfile::tempdir().unwrap();
        let c = collector_with(
            dir.path(),
            StudyCollectionSettings {
                max_attempts: 2,
                ..settings()
            },
        );
        stage(&c, "1.2.3", "1.2.3.1", b"one").unwrap();
        let runner = FakeRunner::answering(Err(RunFailure::Failed {
            kind: "store rejected",
            status: Some(status),
        }));
        let start = later();

        sweep(&c, &runner, start).await;
        assert_eq!(names_in(&c.claimed_dir()).len(), 1, "kept for a retry");
        sweep(&c, &runner, start + Duration::from_secs(5)).await;

        assert_eq!(runner.calls.load(Ordering::SeqCst), 2, "status {status}");
        assert!(names_in(&c.claimed_dir()).is_empty());
        let failed = names_in(&c.failed_dir());
        assert_eq!(failed.len(), 1, "status {status}");
        assert!(c
            .failed_dir()
            .join(&failed[0])
            .join(INSTANCES)
            .join("1.2.3.1.dcm")
            .is_file());
    }
}

/// A runner that hands a copy of the study folder to work that outlives the
/// run, as `dimse_to_jmix` does with its blocking packaging task.
struct PackagingRunner {
    started: tokio::sync::Notify,
    packaging: Mutex<Option<LocalStudyFolder>>,
}

#[async_trait]
impl StudyRunner for PackagingRunner {
    async fn run_study(&self, run: StudyRun) -> Result<(), RunFailure> {
        *self.packaging.lock().unwrap() = Some(run.local_study.clone());
        self.started.notify_one();
        std::future::pending().await
    }
}

#[tokio::test(flavor = "current_thread")]
async fn packaging_keeps_the_claim_locked_after_a_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let c = collector(dir.path());
    stage(&c, "1.2.3", "1.2.3.1", b"one").unwrap();
    let runner = PackagingRunner {
        started: tokio::sync::Notify::new(),
        packaging: Mutex::new(None),
    };
    let cancel = CancellationToken::new();

    tokio::join!(c.sweep(&runner, later(), &cancel), async {
        runner.started.notified().await;
        cancel.cancel();
    });

    let claim = c
        .claimed_dir()
        .join(names_in(&c.claimed_dir()).pop().expect("claim kept"));
    assert_eq!(read_claim_state(&claim).unwrap().attempts, 0);
    assert!(
        lock_claim(&claim).unwrap().is_none(),
        "packaging still holds the claim"
    );

    // Packaging finishes.
    runner.packaging.lock().unwrap().take();
    // A process that another test spawns in parallel can hold a copy of the
    // lock's file descriptor until it calls exec, so the release is polled
    // briefly rather than checked once.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let released = loop {
        if lock_claim(&claim).unwrap().is_some() {
            break true;
        }
        if std::time::Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(released, "now released");
}

/// Run one study through the collector with `outcome` and one attempt, and
/// say whether the study ended in `failed/` with its instance.
pub(crate) async fn study_is_kept_after(outcome: Result<(), RunFailure>) -> bool {
    let dir = tempfile::tempdir().unwrap();
    let c = collector_with(
        dir.path(),
        StudyCollectionSettings {
            max_attempts: 1,
            ..settings()
        },
    );
    stage(&c, "1.2.3", "1.2.3.1", b"one").unwrap();
    sweep(&c, &FakeRunner::answering(outcome), later()).await;
    names_in(&c.failed_dir()).iter().any(|claim| {
        c.failed_dir()
            .join(claim)
            .join(INSTANCES)
            .join("1.2.3.1.dcm")
            .is_file()
    })
}

/// A claim that another run holds for longer than ten idle times gets one
/// WARN, naming only the claim id.
#[tokio::test(flavor = "current_thread")]
async fn a_claim_locked_too_long_is_warned_about_once() {
    let dir = tempfile::tempdir().unwrap();
    let c = collector(dir.path());
    stage(&c, "1.2.826.0.1.424242", "1.2.3.1", b"one").unwrap();
    let claimed_at = later();
    let claim_id = c.claim_idle(claimed_at).unwrap().claimed.pop().unwrap();
    let _held = lock_claim(&c.claimed_dir().join(&claim_id))
        .unwrap()
        .expect("lock");
    let runner = FakeRunner::ok();
    let (log, _guard) = crate::logging::test_capture::capture_debug();

    // Idle is 100 ms, so ten idle times is one second.
    sweep(&c, &runner, claimed_at + Duration::from_millis(500)).await;
    assert!(!log.contents().contains("locked by another run"));
    for _ in 0..3 {
        sweep(&c, &runner, claimed_at + Duration::from_secs(5)).await;
    }

    let text = log.contents();
    assert_eq!(
        text.matches("has been locked by another run").count(),
        1,
        "log: {text}"
    );
    assert!(text.contains(&claim_id), "log: {text}");
    assert!(!text.contains("424242"), "log: {text}");
    assert_eq!(runner.calls.load(Ordering::SeqCst), 0);
}
