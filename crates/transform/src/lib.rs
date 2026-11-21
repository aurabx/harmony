use harmony_jolt::{transform, TransformSpec};
use serde::Deserialize;
use serde_json::Value;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Time limit for one transform when the config does not set `timeout_ms`.
/// The slowest known jolt-rs input (key copy) takes about 4 s per 1 MB, so
/// this leaves room for real payloads while still freeing a stuck request.
pub const DEFAULT_TIMEOUT_MS: u64 = 10_000;

/// Largest accepted `timeout_ms` (5 minutes). A larger value would in
/// effect turn the time limit off.
pub const MAX_TIMEOUT_MS: u64 = 300_000;

#[derive(Debug, Error)]
pub enum TransformError {
    #[error("Failed to read JOLT spec file: {0}")]
    FileRead(#[from] std::io::Error),
    #[error("Failed to parse JOLT spec JSON: {0}")]
    SpecParse(#[from] serde_json::Error),
    #[error("JOLT transformation failed: {0}")]
    TransformFailed(String),
    /// The transform did not finish, or did not get a slot to run, within
    /// the time limit. The work may still be running on a blocking thread.
    #[error("JOLT transformation timed out after {0:?}")]
    Timeout(Duration),
    /// Every transform slot is busy and the queue for one is full, so the
    /// request was turned away without waiting.
    #[error("JOLT transformation refused: all transform slots are busy")]
    Overloaded,
}

impl TransformError {
    /// True when the proxy turned the transform away or gave up on it for
    /// lack of capacity, as opposed to the spec or input being bad.
    pub fn is_capacity(&self) -> bool {
        matches!(self, Self::Timeout(_) | Self::Overloaded)
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct TransformConfig {
    pub spec_path: String,
    /// Apply transform on which direction: "left", "right", or "both" (default)
    #[serde(default = "default_apply")]
    pub apply: String,
    /// Whether to fail the request on transform errors
    #[serde(default = "default_fail_on_error")]
    pub fail_on_error: bool,
    /// Time limit in milliseconds for one transform, including the wait for
    /// a free transform slot. Must be from 1 to [`MAX_TIMEOUT_MS`].
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_apply() -> String {
    "both".to_string()
}

fn default_fail_on_error() -> bool {
    true
}

fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

/// How many requests may wait for a slot, per slot. Past this, a request
/// fails at once instead of holding its envelope in memory until the
/// timeout.
const WAITERS_PER_SLOT: usize = 4;

/// The transform slots: a cap on transforms running at once, and a cap on
/// requests waiting for one.
///
/// A timed-out transform cannot be cancelled: jolt-rs keeps running on its
/// blocking thread until it finishes. Without the running cap, repeated slow
/// requests would pile up CPU-bound threads in tokio's blocking pool.
/// Without the waiting cap, a flood of requests would each hold a full
/// envelope in memory while they queue.
#[derive(Debug)]
pub struct TransformSlots {
    running: Arc<Semaphore>,
    waiting: AtomicUsize,
    max_waiting: usize,
}

impl TransformSlots {
    /// Slots for `running` transforms at once, with room for
    /// `WAITERS_PER_SLOT` waiting requests per slot.
    pub fn new(running: usize) -> Arc<Self> {
        Arc::new(Self {
            running: Arc::new(Semaphore::new(running)),
            waiting: AtomicUsize::new(0),
            max_waiting: running.saturating_mul(WAITERS_PER_SLOT),
        })
    }

    /// The slots shared by every engine in the process. The running cap is
    /// one less than the number of CPUs (see [`running_slots_for`]).
    fn shared() -> Arc<Self> {
        static SLOTS: OnceLock<Arc<TransformSlots>> = OnceLock::new();
        SLOTS
            .get_or_init(|| {
                let count = match std::thread::available_parallelism() {
                    Ok(n) => n.get(),
                    Err(e) => {
                        tracing::warn!(
                            "Cannot read CPU count ({}); limiting JOLT transforms to 1 at a time",
                            e
                        );
                        1
                    }
                };
                TransformSlots::new(running_slots_for(count))
            })
            .clone()
    }

    /// Take a running slot, waiting for one if the queue has room.
    async fn acquire(&self) -> Result<OwnedSemaphorePermit, TransformError> {
        if let Ok(permit) = Arc::clone(&self.running).try_acquire_owned() {
            return Ok(permit);
        }
        let _waiter = WaiterGuard::enter(&self.waiting, self.max_waiting)?;
        Arc::clone(&self.running)
            .acquire_owned()
            .await
            .map_err(|e| {
                TransformError::TransformFailed(format!("transform slots are closed: {e}"))
            })
    }

    /// Take one running slot without waiting, if one is free.
    ///
    /// For tests only, to make later transforms wait. Production code must
    /// not call this: a slot held outside a transform shrinks the cap.
    #[doc(hidden)]
    pub fn hold_one(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.running).try_acquire_owned().ok()
    }

    /// Requests waiting for a running slot now.
    pub fn waiting(&self) -> usize {
        self.waiting.load(Ordering::Acquire)
    }

    /// Running slots free now.
    pub fn available(&self) -> usize {
        self.running.available_permits()
    }
}

/// The running cap for a machine with `cpus` CPUs: one less than the CPU
/// count, and at least one. The spare core keeps unrelated routes and the
/// management API responsive while every transform slot is busy.
fn running_slots_for(cpus: usize) -> usize {
    cpus.saturating_sub(1).max(1)
}

/// Counts one waiting request, and stops counting it when dropped. The drop
/// also runs when a timeout cancels the wait.
struct WaiterGuard<'a>(&'a AtomicUsize);

impl<'a> WaiterGuard<'a> {
    fn enter(waiting: &'a AtomicUsize, max: usize) -> Result<Self, TransformError> {
        let before = waiting.fetch_add(1, Ordering::AcqRel);
        // Built before the check, so its drop undoes the add on refusal too.
        let guard = WaiterGuard(waiting);
        if before >= max {
            return Err(TransformError::Overloaded);
        }
        Ok(guard)
    }
}

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Runs `work` on tokio's blocking pool once a slot is free.
///
/// The timeout covers both the wait for a slot and the work itself. The
/// permit moves into the blocking closure, so a transform that outlives its
/// timeout keeps its slot until it really finishes.
async fn run_bounded<F>(
    slots: Arc<TransformSlots>,
    limit: Duration,
    work: F,
) -> Result<Value, TransformError>
where
    F: FnOnce() -> Result<Value, TransformError> + Send + 'static,
{
    let bounded = async move {
        let permit = slots.acquire().await?;
        let span = tracing::Span::current();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            span.in_scope(work)
        })
        .await
        .map_err(|e| TransformError::TransformFailed(format!("transform task failed: {e}")))?
    };

    tokio::time::timeout(limit, bounded)
        .await
        .map_err(|_| TransformError::Timeout(limit))?
}

pub struct JoltTransformEngine {
    spec: Arc<TransformSpec>,
    config: TransformConfig,
    timeout: Duration,
    slots: Arc<TransformSlots>,
}

impl JoltTransformEngine {
    /// Create a new transform engine from a config.
    ///
    /// Fails when the spec cannot be read or parsed, or when `timeout_ms`
    /// is not from 1 to [`MAX_TIMEOUT_MS`].
    pub fn new(config: TransformConfig) -> Result<Self, TransformError> {
        if !(1..=MAX_TIMEOUT_MS).contains(&config.timeout_ms) {
            return Err(TransformError::TransformFailed(format!(
                "timeout_ms must be from 1 to {} for spec {}, got {}",
                MAX_TIMEOUT_MS, config.spec_path, config.timeout_ms
            )));
        }
        let spec_content = std::fs::read_to_string(&config.spec_path)?;
        let spec: TransformSpec = serde_json::from_str(&spec_content)?;

        tracing::info!("Loaded JOLT transform spec from: {}", config.spec_path);

        Ok(Self {
            spec: Arc::new(spec),
            timeout: Duration::from_millis(config.timeout_ms),
            config,
            slots: TransformSlots::shared(),
        })
    }

    /// Replace the process-wide transform slots with `slots`.
    ///
    /// For tests only. Production code must not call this: an engine with
    /// its own slots escapes the process-wide cap.
    #[doc(hidden)]
    pub fn with_slots(mut self, slots: Arc<TransformSlots>) -> Self {
        self.slots = slots;
        self
    }

    /// Create a new transform engine from a spec path (for backwards compatibility)
    pub fn from_spec_path<P: AsRef<Path>>(spec_path: P) -> Result<Self, TransformError> {
        let config = TransformConfig {
            spec_path: spec_path.as_ref().to_string_lossy().to_string(),
            apply: default_apply(),
            fail_on_error: default_fail_on_error(),
            timeout_ms: default_timeout_ms(),
        };
        Self::new(config)
    }

    /// Apply the JOLT transform to input JSON on the calling thread.
    ///
    /// This blocks for the whole transform. Async code must call
    /// [`Self::transform_bounded`] instead, so a slow spec cannot hold a
    /// tokio worker thread.
    pub fn transform(&self, input: Value) -> Result<Value, TransformError> {
        transform(input, &self.spec).map_err(|e| TransformError::TransformFailed(e.to_string()))
    }

    /// Apply the JOLT transform on tokio's blocking pool, within the
    /// configured time limit and the shared concurrency cap.
    ///
    /// Returns [`TransformError::Timeout`] when no slot frees up, or the
    /// transform does not finish, in time. Returns
    /// [`TransformError::Overloaded`] at once when the queue for a slot is
    /// full.
    pub async fn transform_bounded(&self, input: Value) -> Result<Value, TransformError> {
        let spec = Arc::clone(&self.spec);
        run_bounded(Arc::clone(&self.slots), self.timeout, move || {
            transform(input, &spec).map_err(|e| TransformError::TransformFailed(e.to_string()))
        })
        .await
    }

    /// The time limit for one call to [`Self::transform_bounded`].
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Check if transform should be applied on the left side (request to backend)
    pub fn should_apply_left(&self) -> bool {
        matches!(self.config.apply.as_str(), "left" | "both")
    }

    /// Check if transform should be applied on the right side (response from backend)
    pub fn should_apply_right(&self) -> bool {
        matches!(self.config.apply.as_str(), "right" | "both")
    }

    /// Whether to fail on transform errors
    pub fn should_fail_on_error(&self) -> bool {
        self.config.fail_on_error
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use tempfile::NamedTempFile;

    #[test]
    fn test_simple_shift_transform() {
        // Create a temporary JOLT spec file
        let spec = json!([{
            "operation": "shift",
            "spec": {
                "name": "data.name",
                "account": "data.account"
            }
        }]);

        let temp_file = NamedTempFile::new().unwrap();
        fs::write(&temp_file, serde_json::to_string_pretty(&spec).unwrap()).unwrap();

        let engine = JoltTransformEngine::from_spec_path(temp_file.path()).unwrap();

        let input = json!({
            "id": 1,
            "name": "John Smith",
            "account": {
                "id": 1000,
                "type": "Checking"
            }
        });

        let output = engine.transform(input).unwrap();

        let expected = json!({
            "data": {
                "name": "John Smith",
                "account": {
                    "id": 1000,
                    "type": "Checking"
                }
            }
        });

        assert_eq!(output, expected);
    }

    #[test]
    fn test_wildcard_transform() {
        // &0 references the matched key, so "*": "data.&0" means
        // "copy each field to data.{original_key}"
        let spec = json!([{
            "operation": "shift",
            "spec": {
                "*": "data.&0"
            }
        }]);

        let temp_file = NamedTempFile::new().unwrap();
        fs::write(&temp_file, serde_json::to_string_pretty(&spec).unwrap()).unwrap();

        let engine = JoltTransformEngine::from_spec_path(temp_file.path()).unwrap();

        let input = json!({
            "id": 1,
            "name": "John Smith"
        });

        let output = engine.transform(input).unwrap();

        // &0 resolves to the matched key ("id", "name"), so output is data.id, data.name
        let expected = json!({
            "data": {
                "id": 1,
                "name": "John Smith"
            }
        });

        assert_eq!(output, expected);
    }

    #[test]
    fn test_array_index_reference() {
        // Test [&N] syntax for array index references
        // This extracts array entries into structured objects
        let spec = json!([{
            "operation": "shift",
            "spec": {
                "items": {
                    "*": {
                        "name": "results[&1].name",
                        "value": "results[&1].value"
                    }
                }
            }
        }]);

        let temp_file = NamedTempFile::new().unwrap();
        fs::write(&temp_file, serde_json::to_string_pretty(&spec).unwrap()).unwrap();

        let engine = JoltTransformEngine::from_spec_path(temp_file.path()).unwrap();

        let input = json!({
            "items": [
                { "name": "first", "value": 1 },
                { "name": "second", "value": 2 }
            ]
        });

        let output = engine.transform(input).unwrap();

        // [&1] references the array index, so each item goes to results[0], results[1]
        let expected = json!({
            "results": [
                { "name": "first", "value": 1 },
                { "name": "second", "value": 2 }
            ]
        });

        assert_eq!(output, expected);
    }

    #[test]
    fn test_should_apply_left() {
        let spec = json!([{"operation": "shift", "spec": {"a": "b"}}]);
        let temp_file = NamedTempFile::new().unwrap();
        fs::write(&temp_file, serde_json::to_string_pretty(&spec).unwrap()).unwrap();

        // Test "left" - should apply left only
        let config_left = TransformConfig {
            spec_path: temp_file.path().to_string_lossy().to_string(),
            apply: "left".to_string(),
            fail_on_error: true,
            timeout_ms: DEFAULT_TIMEOUT_MS,
        };
        let engine_left = JoltTransformEngine::new(config_left).unwrap();
        assert!(engine_left.should_apply_left());
        assert!(!engine_left.should_apply_right());

        // Test "right" - should apply right only
        let config_right = TransformConfig {
            spec_path: temp_file.path().to_string_lossy().to_string(),
            apply: "right".to_string(),
            fail_on_error: true,
            timeout_ms: DEFAULT_TIMEOUT_MS,
        };
        let engine_right = JoltTransformEngine::new(config_right).unwrap();
        assert!(!engine_right.should_apply_left());
        assert!(engine_right.should_apply_right());

        // Test "both" - should apply both
        let config_both = TransformConfig {
            spec_path: temp_file.path().to_string_lossy().to_string(),
            apply: "both".to_string(),
            fail_on_error: true,
            timeout_ms: DEFAULT_TIMEOUT_MS,
        };
        let engine_both = JoltTransformEngine::new(config_both).unwrap();
        assert!(engine_both.should_apply_left());
        assert!(engine_both.should_apply_right());
    }

    #[test]
    fn test_should_fail_on_error() {
        let spec = json!([{"operation": "shift", "spec": {"a": "b"}}]);
        let temp_file = NamedTempFile::new().unwrap();
        fs::write(&temp_file, serde_json::to_string_pretty(&spec).unwrap()).unwrap();

        let config_fail = TransformConfig {
            spec_path: temp_file.path().to_string_lossy().to_string(),
            apply: "both".to_string(),
            fail_on_error: true,
            timeout_ms: DEFAULT_TIMEOUT_MS,
        };
        let engine_fail = JoltTransformEngine::new(config_fail).unwrap();
        assert!(engine_fail.should_fail_on_error());

        let config_no_fail = TransformConfig {
            spec_path: temp_file.path().to_string_lossy().to_string(),
            apply: "both".to_string(),
            fail_on_error: false,
            timeout_ms: DEFAULT_TIMEOUT_MS,
        };
        let engine_no_fail = JoltTransformEngine::new(config_no_fail).unwrap();
        assert!(!engine_no_fail.should_fail_on_error());
    }

    #[test]
    fn test_default_operation() {
        let spec = json!([{
            "operation": "default",
            "spec": {
                "status": "pending",
                "count": 0
            }
        }]);

        let temp_file = NamedTempFile::new().unwrap();
        fs::write(&temp_file, serde_json::to_string_pretty(&spec).unwrap()).unwrap();

        let engine = JoltTransformEngine::from_spec_path(temp_file.path()).unwrap();

        // Input with missing fields
        let input = json!({
            "name": "test"
        });

        let output = engine.transform(input).unwrap();

        // Default values should be added
        assert_eq!(output.get("name").and_then(|v| v.as_str()), Some("test"));
        assert_eq!(
            output.get("status").and_then(|v| v.as_str()),
            Some("pending")
        );
        assert_eq!(output.get("count").and_then(|v| v.as_i64()), Some(0));
    }

    fn slow_work(sleep: Duration) -> impl FnOnce() -> Result<Value, TransformError> + Send {
        move || {
            std::thread::sleep(sleep);
            Ok(json!({"done": true}))
        }
    }

    #[tokio::test]
    async fn test_transform_bounded_returns_the_transform_output() {
        let spec = json!([{"operation": "shift", "spec": {"a": "b"}}]);
        let temp_file = NamedTempFile::new().unwrap();
        fs::write(&temp_file, serde_json::to_string_pretty(&spec).unwrap()).unwrap();
        let engine = JoltTransformEngine::from_spec_path(temp_file.path()).unwrap();

        let output = engine.transform_bounded(json!({"a": 1})).await.unwrap();

        assert_eq!(output, json!({"b": 1}));
        assert_eq!(engine.timeout(), Duration::from_millis(DEFAULT_TIMEOUT_MS));
    }

    #[test]
    fn test_out_of_range_timeout_is_rejected() {
        let spec = json!([{"operation": "shift", "spec": {"a": "b"}}]);
        let temp_file = NamedTempFile::new().unwrap();
        fs::write(&temp_file, serde_json::to_string_pretty(&spec).unwrap()).unwrap();
        let config = TransformConfig {
            spec_path: temp_file.path().to_string_lossy().to_string(),
            apply: "both".to_string(),
            fail_on_error: true,
            timeout_ms: 0,
        };

        let err = JoltTransformEngine::new(config.clone())
            .err()
            .expect("zero timeout");
        assert!(err.to_string().contains("timeout_ms"), "{err}");

        let too_long = TransformConfig {
            timeout_ms: MAX_TIMEOUT_MS + 1,
            ..config
        };
        let err = JoltTransformEngine::new(too_long)
            .err()
            .expect("timeout over the maximum");
        assert!(err.to_string().contains("timeout_ms"), "{err}");
    }

    #[tokio::test]
    async fn test_slow_work_times_out() {
        let limit = Duration::from_millis(50);
        let started = std::time::Instant::now();

        let result = run_bounded(
            TransformSlots::new(1),
            limit,
            slow_work(Duration::from_millis(500)),
        )
        .await;

        assert!(matches!(result, Err(TransformError::Timeout(d)) if d == limit));
        assert!(started.elapsed() < Duration::from_millis(400));
    }

    // `#[tokio::test]` uses a single-threaded runtime. If the work ran on
    // the async task, the timer below could not fire until it finished.
    #[tokio::test]
    async fn test_slow_work_does_not_block_the_async_runtime() {
        let work = tokio::spawn(run_bounded(
            TransformSlots::new(1),
            Duration::from_secs(5),
            slow_work(Duration::from_millis(300)),
        ));

        let ticked_at = std::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(ticked_at.elapsed() < Duration::from_millis(200));

        assert_eq!(work.await.unwrap().unwrap(), json!({"done": true}));
    }

    #[tokio::test]
    async fn test_timed_out_work_keeps_its_slot_until_it_finishes() {
        let slots = TransformSlots::new(1);

        let result = run_bounded(
            Arc::clone(&slots),
            Duration::from_millis(50),
            slow_work(Duration::from_millis(300)),
        )
        .await;
        assert!(matches!(result, Err(TransformError::Timeout(_))));
        assert_eq!(slots.available(), 0);

        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(slots.available(), 1);
    }

    #[tokio::test]
    async fn test_waiting_for_a_slot_counts_toward_the_timeout() {
        let slots = TransformSlots::new(1);
        let _held = Arc::clone(&slots.running).try_acquire_owned().unwrap();

        let result = run_bounded(
            Arc::clone(&slots),
            Duration::from_millis(50),
            slow_work(Duration::ZERO),
        )
        .await;

        assert!(matches!(result, Err(TransformError::Timeout(_))));
    }

    #[tokio::test]
    async fn test_full_queue_is_refused_at_once_and_waiters_are_released() {
        // One slot allows four waiters. Hold the slot, fill the queue, and
        // the next request must be refused without waiting.
        let slots = TransformSlots::new(1);
        let _held = Arc::clone(&slots.running).try_acquire_owned().unwrap();
        let waiters: Vec<_> = (0..WAITERS_PER_SLOT)
            .map(|_| {
                tokio::spawn(run_bounded(
                    Arc::clone(&slots),
                    Duration::from_millis(200),
                    slow_work(Duration::ZERO),
                ))
            })
            .collect();
        while slots.waiting() < WAITERS_PER_SLOT {
            tokio::task::yield_now().await;
        }

        let started = std::time::Instant::now();
        let refused = run_bounded(
            Arc::clone(&slots),
            Duration::from_millis(200),
            slow_work(Duration::ZERO),
        )
        .await;
        assert!(matches!(refused, Err(TransformError::Overloaded)));
        assert!(started.elapsed() < Duration::from_millis(100));

        for waiter in waiters {
            let result = waiter.await.unwrap();
            assert!(matches!(result, Err(TransformError::Timeout(_))));
        }
        assert_eq!(slots.waiting(), 0);
    }

    #[test]
    fn test_running_slots_leave_one_cpu_spare() {
        assert_eq!(running_slots_for(0), 1);
        assert_eq!(running_slots_for(1), 1);
        assert_eq!(running_slots_for(2), 1);
        assert_eq!(running_slots_for(8), 7);
    }

    #[test]
    fn test_capacity_errors() {
        assert!(TransformError::Timeout(Duration::from_secs(1)).is_capacity());
        assert!(TransformError::Overloaded.is_capacity());
        assert!(!TransformError::TransformFailed("bad spec".into()).is_capacity());
    }

    #[tokio::test]
    async fn test_panicking_work_fails_without_leaking_the_slot() {
        let slots = TransformSlots::new(1);

        let result = run_bounded(Arc::clone(&slots), Duration::from_secs(5), || {
            panic!("jolt panicked")
        })
        .await;

        assert!(matches!(result, Err(TransformError::TransformFailed(_))));
        assert_eq!(slots.available(), 1);
    }

    #[test]
    fn test_invalid_spec_file() {
        let result = JoltTransformEngine::from_spec_path("/nonexistent/path/spec.json");
        assert!(result.is_err());
    }

    /// Runs the real fhir_dicom example spec with the `{data, context}` input
    /// the transform middleware builds. The spec copies query metadata from
    /// `context.target_details` into a DIMSE identifier under `data`.
    #[test]
    fn test_parse_real_fhir_to_dicom_params_spec() {
        let spec_path = format!(
            "{}/../../../harmony-examples/pipelines/fhir_dicom/transforms/fhir_to_dicom_params.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let engine = JoltTransformEngine::from_spec_path(&spec_path)
            .expect("should parse real fhir_to_dicom_params.json");

        let input = json!({
            "data": {},
            "context": {
                "target_details": {
                    "metadata": {
                        "PatientID": "PID156695",
                        "StudyInstanceUID": "1.2.3"
                    }
                }
            }
        });
        let out = engine.transform(input).expect("transform ok");

        let expected = json!({
            "data": {
                "dimse_identifier": {
                    "00100020": { "vr": "LO", "Value": ["PID156695"] },
                    "0020000D": { "vr": "UI", "Value": ["1.2.3"] },
                    "00080060": { "vr": "CS", "Value": [] },
                    "00080020": { "vr": "DA", "Value": [] },
                    "00080050": { "vr": "SH", "Value": [] }
                }
            }
        });
        assert_eq!(out, expected);
    }

    /// Runs the real fhir_dicom example spec that turns C-FIND matches into a
    /// FHIR Bundle. `dicom_flatten` runs before it in the pipeline, so each
    /// match maps a tag to a plain value. The spec writes the Bundle at the top
    /// level, and the middleware uses the whole output when `data` is absent.
    /// Two matches check that each entry keeps its own values.
    #[test]
    fn test_parse_real_dicom_to_fhir_bundle_spec() {
        let spec_path = format!(
            "{}/../../../harmony-examples/pipelines/fhir_dicom/transforms/dicom_to_fhir_bundle.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let engine = JoltTransformEngine::from_spec_path(&spec_path)
            .expect("should parse real dicom_to_fhir_bundle.json");

        let input = json!({
            "data": {
                "matches": [
                    {
                        "0020000D": "1.2.3",
                        "00080050": "ACC1",
                        "00100020": "PID156695",
                        "00080020": "20241015"
                    },
                    {
                        "0020000D": "4.5.6",
                        "00080050": "ACC2",
                        "00100020": "PID2",
                        "00080020": "20250102"
                    }
                ]
            },
            "context": {}
        });
        let out = engine.transform(input).expect("transform ok");

        let expected = json!({
            "resourceType": "Bundle",
            "type": "collection",
            "entry": [
                {
                    "resource": {
                        "resourceType": "ImagingStudy",
                        "status": "available",
                        "id": "1.2.3",
                        "identifier": [
                            {
                                "system": "urn:dicom:uid",
                                "use": "official",
                                "value": "urn:oid:1.2.3"
                            },
                            {
                                "system": "http://hospital.example.org/accession",
                                "use": "usual",
                                "value": "ACC1"
                            }
                        ],
                        "subject": {
                            "identifier": {
                                "system": "http://hospital.example.org/patients",
                                "value": "PID156695"
                            }
                        },
                        "started": "2024-10-15"
                    }
                },
                {
                    "resource": {
                        "resourceType": "ImagingStudy",
                        "status": "available",
                        "id": "4.5.6",
                        "identifier": [
                            {
                                "system": "urn:dicom:uid",
                                "use": "official",
                                "value": "urn:oid:4.5.6"
                            },
                            {
                                "system": "http://hospital.example.org/accession",
                                "use": "usual",
                                "value": "ACC2"
                            }
                        ],
                        "subject": {
                            "identifier": {
                                "system": "http://hospital.example.org/patients",
                                "value": "PID2"
                            }
                        },
                        "started": "2025-01-02"
                    }
                }
            ]
        });
        assert_eq!(out, expected);
    }

    /// A PACS often returns StudyDate, AccessionNumber or PatientID with no value, which
    /// `dicom_flatten` turns into `""` or `null`. The spec must not fail on them, and must leave
    /// them out of the resource, because FHIR does not allow empty strings or nulls. A date
    /// that cannot be reformatted is left out too. A multi-valued tag, which `dicom_flatten`
    /// keeps as an array, is copied as is rather than turned into array indices.
    #[test]
    fn test_real_fhir_bundle_spec_leaves_out_empty_dicom_values() {
        let spec_path = format!(
            "{}/../../../harmony-examples/pipelines/fhir_dicom/transforms/dicom_to_fhir_bundle.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let engine = JoltTransformEngine::from_spec_path(&spec_path)
            .expect("should parse real dicom_to_fhir_bundle.json");

        let input = json!({
            "data": {
                "matches": [
                    {
                        "0020000D": "4.5.6",
                        "00080050": "",
                        "00100020": null,
                        "00080020": ""
                    },
                    { "0020000D": "7.8.9" },
                    {
                        "0020000D": "9.9",
                        "00100020": ["P2", "P3"],
                        "00080020": "202401"
                    }
                ]
            },
            "context": {}
        });
        let out = engine.transform(input).expect("transform ok");

        let expected = json!({
            "resourceType": "Bundle",
            "type": "collection",
            "entry": [
                {
                    "resource": {
                        "resourceType": "ImagingStudy",
                        "status": "available",
                        "id": "4.5.6",
                        "identifier": [
                            {
                                "system": "urn:dicom:uid",
                                "use": "official",
                                "value": "urn:oid:4.5.6"
                            }
                        ]
                    }
                },
                {
                    "resource": {
                        "resourceType": "ImagingStudy",
                        "status": "available",
                        "id": "7.8.9",
                        "identifier": [
                            {
                                "system": "urn:dicom:uid",
                                "use": "official",
                                "value": "urn:oid:7.8.9"
                            }
                        ]
                    }
                },
                {
                    "resource": {
                        "resourceType": "ImagingStudy",
                        "status": "available",
                        "id": "9.9",
                        "identifier": [
                            {
                                "system": "urn:dicom:uid",
                                "use": "official",
                                "value": "urn:oid:9.9"
                            }
                        ],
                        "subject": {
                            "identifier": {
                                "system": "http://hospital.example.org/patients",
                                "value": ["P2", "P3"]
                            }
                        }
                    }
                }
            ]
        });
        assert_eq!(out, expected);
    }
}
