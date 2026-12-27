//! In-process observable jobs for long-running preparation and installation.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use chrono::Utc;
use serde::Serialize;
use serde_json::Value;
use tauri::State;

use crate::cancel::CancelFlag;

/// Transfer rates use a rolling window long enough to smooth per-chunk
/// callbacks, while still responding to a pause, stall or resume within a few
/// seconds. A short warm-up avoids showing an ETA from one tiny sample.
const TRANSFER_RATE_WINDOW: Duration = Duration::from_secs(4);
const TRANSFER_RATE_MIN_ELAPSED: Duration = Duration::from_millis(250);
const MAX_TERMINAL_JOBS: usize = 32;

fn log_job_started(view: &JobView) {
    crate::launcher_log::record_process(
        "INFO",
        "job.started",
        &[
            ("job_id", view.id.as_str()),
            ("kind", view.kind.as_str()),
            ("version", view.version.as_str()),
            ("catalog_id", view.catalog_id.as_deref().unwrap_or("")),
        ],
    );
}

fn log_job_finished(view: &JobView) {
    let error_code = view
        .error
        .as_ref()
        .map(|error| error.code.as_str())
        .unwrap_or("");
    let error_message = view
        .error
        .as_ref()
        .map(|error| error.message.as_str())
        .unwrap_or("");
    let error_detail = view
        .error
        .as_ref()
        .and_then(|error| error.detail.as_deref())
        .unwrap_or("");
    crate::launcher_log::record_process(
        if view.status == "failed" {
            "ERROR"
        } else {
            "INFO"
        },
        "job.finished",
        &[
            ("job_id", view.id.as_str()),
            ("kind", view.kind.as_str()),
            ("catalog_id", view.catalog_id.as_deref().unwrap_or("")),
            ("status", view.status.as_str()),
            ("phase", view.phase.as_str()),
            ("error.code", error_code),
            ("error.message", error_message),
            ("error.detail", error_detail),
        ],
    );
}

fn log_job_rolled_back(view: &JobView) {
    crate::launcher_log::record_process(
        "ERROR",
        "job.finished",
        &[
            ("job_id", view.id.as_str()),
            ("kind", view.kind.as_str()),
            ("catalog_id", view.catalog_id.as_deref().unwrap_or("")),
            ("status", "failed"),
            ("phase", "starting"),
            ("error.code", "job_rolled_back"),
            (
                "error.message",
                "The operation stopped before its worker could start.",
            ),
            ("error.detail", ""),
        ],
    );
}

/// Phases that perform work but do not have an honest byte-transfer rate.
/// Keep their bars indeterminate, clear speed/ETA and let the UI show elapsed
/// phase time instead of a frozen 100% or 0 B/s.
fn is_processing_only_phase(kind: &str, phase: &str) -> bool {
    match kind {
        "prepare" => matches!(
            phase,
            "verifying_base" | "inspecting_archive" | "inspecting_steam_base" | "writing_plan"
        ),
        "install" => matches!(
            phase,
            "validating"
                | "inspecting"
                | "extracting"
                | "applying_fixes"
                | "sideloadifying"
                | "installing_bootstrapper"
                | "verifying"
                | "recording_integrity"
                | "hashing_output"
                | "committing"
                | "cleaning"
        ),
        "strippedAssets" | "service" => matches!(phase, "extracting" | "installing"),
        _ => false,
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobError {
    pub code: String,
    pub message: String,
    pub detail: Option<String>,
    pub retryable: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobView {
    pub id: String,
    pub kind: String,
    /// Human-readable target label (normally the numeric game version).
    pub version: String,
    /// Stable catalog row identity for prepare/install jobs.
    pub catalog_id: Option<String>,
    /// running, paused, succeeded, failed, or cancelled.
    pub status: String,
    pub phase: String,
    pub message: String,
    pub bytes_done: Option<u64>,
    pub bytes_total: Option<u64>,
    /// Smoothed transfer rate over the recent rolling window while running.
    pub bytes_per_second: Option<u64>,
    /// Remaining whole seconds when a total and a positive transfer rate exist.
    pub eta_seconds: Option<u64>,
    pub percent: Option<f64>,
    pub can_cancel: bool,
    pub can_pause: bool,
    pub attempt: u32,
    /// When the current phase began; the UI ticks elapsed time for long
    /// processing phases that have no honest byte or percentage progress.
    pub phase_started_at: String,
    pub updated_at: String,
    pub error: Option<JobError>,
    /// Final receipt for a succeeded job; shape depends on job kind.
    pub result: Option<Value>,
}

#[derive(Debug, Default)]
struct TransferTracker {
    phase: String,
    samples: VecDeque<(Instant, u64)>,
}

impl TransferTracker {
    fn reset(&mut self) {
        self.samples.clear();
    }

    fn observe(
        &mut self,
        phase: &str,
        bytes_done: Option<u64>,
        bytes_total: Option<u64>,
        now: Instant,
    ) -> (Option<u64>, Option<u64>) {
        if self.phase != phase {
            self.phase = phase.to_owned();
            self.samples.clear();
        }
        let Some(done) = bytes_done else {
            self.samples.clear();
            return (None, None);
        };
        if self.samples.back().is_some_and(|(_, last)| done < *last) {
            self.samples.clear();
        }
        self.samples.push_back((now, done));
        while self.samples.len() >= 2
            && now.saturating_duration_since(self.samples[1].0) >= TRANSFER_RATE_WINDOW
        {
            self.samples.pop_front();
        }
        let Some(&(first_at, first_done)) = self.samples.front() else {
            return (None, None);
        };
        let elapsed = now.saturating_duration_since(first_at).as_secs_f64();
        if elapsed < TRANSFER_RATE_MIN_ELAPSED.as_secs_f64() {
            return (None, None);
        }
        let rate = ((done.saturating_sub(first_done) as f64) / elapsed)
            .round()
            .clamp(0.0, u64::MAX as f64) as u64;
        let eta = if rate > 0 {
            bytes_total.map(|total| total.saturating_sub(done).div_ceil(rate))
        } else {
            None
        };
        (Some(rate), eta)
    }
}

#[derive(Debug)]
pub struct JobHandle {
    view: Arc<Mutex<JobView>>,
    cancel: CancelFlag,
    pause_requested: AtomicBool,
    cancel_message: Mutex<Option<String>>,
    cancelled_message: Mutex<Option<String>>,
    transfer: Mutex<TransferTracker>,
    maintenance: Mutex<Option<tokio::sync::MutexGuard<'static, ()>>>,
    jobs: Option<Weak<Mutex<JobMap>>>,
    terminal_sequence: Arc<AtomicU64>,
    terminal_order: Arc<AtomicU64>,
}

type JobMap = HashMap<String, Arc<JobHandle>>;

impl JobHandle {
    fn mark_terminal_order(&self) {
        let order = self.terminal_sequence.fetch_add(1, Ordering::SeqCst) + 1;
        self.terminal_order.store(order, Ordering::Release);
    }

    fn prune_owning_manager(&self) {
        if let Some(jobs) = self.jobs.as_ref().and_then(Weak::upgrade) {
            let mut jobs = jobs.lock().unwrap_or_else(|e| e.into_inner());
            prune_terminal_jobs(&mut jobs);
        }
    }

    fn release_maintenance(&self) {
        self.maintenance
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }

    /// Configure the cancellation wording used by user-install imports.
    pub fn configure_user_import_messages(&self) {
        *self
            .cancel_message
            .lock()
            .unwrap_or_else(|e| e.into_inner()) =
            Some("Cancelling import; the original download folder stays untouched.".to_owned());
        *self
            .cancelled_message
            .lock()
            .unwrap_or_else(|e| e.into_inner()) =
            Some("Import cancelled. The original download folder was not changed.".to_owned());
    }

    /// Existing game-folder imports use the same cancellable job kind without
    /// calling the user's original folder a download.
    pub fn configure_existing_game_import_messages(&self) {
        *self
            .cancel_message
            .lock()
            .unwrap_or_else(|e| e.into_inner()) =
            Some("Cancelling import; the original game folder stays untouched.".to_owned());
        *self
            .cancelled_message
            .lock()
            .unwrap_or_else(|e| e.into_inner()) =
            Some("Import cancelled. The original game folder was not changed.".to_owned());
    }

    pub fn cancel_flag(&self) -> CancelFlag {
        self.cancel.clone()
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_requested()
    }

    pub fn request_cancel(&self) {
        let mut view = self.view.lock().unwrap_or_else(|e| e.into_inner());
        if view.status != "running" || !view.can_cancel {
            return;
        }
        self.pause_requested.store(false, Ordering::SeqCst);
        self.cancel.request();
        view.can_cancel = false;
        view.can_pause = false;
        view.phase = "cancelling".to_owned();
        view.phase_started_at = Utc::now().to_rfc3339();
        view.message = self
            .cancel_message
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(|| "Stopping safely; verified partial files are retained.".to_owned());
        view.bytes_per_second = None;
        view.eta_seconds = None;
        view.updated_at = Utc::now().to_rfc3339();
        self.transfer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset();
    }

    /// Cooperatively stop at the next safe read or tool boundary. Work keeps
    /// the same partial files and Mango chunk cache as cancellation; the
    /// terminal state is `paused` so the UI can offer one-click Resume.
    pub fn request_pause(&self) {
        let mut view = self.view.lock().unwrap_or_else(|e| e.into_inner());
        if view.status != "running" || !view.can_pause {
            return;
        }
        self.pause_requested.store(true, Ordering::SeqCst);
        self.cancel.request();
        view.can_cancel = false;
        view.can_pause = false;
        view.phase = "pausing".to_owned();
        view.phase_started_at = Utc::now().to_rfc3339();
        view.message =
            "Pausing safely; partial downloads and cached chunks are kept for resume.".to_owned();
        view.bytes_per_second = None;
        view.eta_seconds = None;
        view.updated_at = Utc::now().to_rfc3339();
        self.transfer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset();
    }

    pub fn update(
        &self,
        phase: &str,
        message: impl Into<String>,
        bytes_done: Option<u64>,
        bytes_total: Option<u64>,
    ) {
        let mut view = self.view.lock().unwrap_or_else(|e| e.into_inner());
        if view.status != "running" || self.cancel.is_requested() {
            return;
        }
        let now = Utc::now();
        let processing_only = is_processing_only_phase(&view.kind, phase);
        let (bytes_per_second, eta_seconds) = if processing_only {
            self.transfer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reset();
            (None, None)
        } else {
            self.transfer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .observe(phase, bytes_done, bytes_total, Instant::now())
        };
        if view.phase != phase {
            view.phase_started_at = now.to_rfc3339();
        }
        view.phase = phase.to_owned();
        view.message = message.into();
        view.bytes_done = bytes_done;
        view.bytes_total = bytes_total;
        view.bytes_per_second = bytes_per_second;
        view.eta_seconds = eta_seconds;
        view.percent = if processing_only {
            None
        } else {
            match (bytes_done, bytes_total) {
                (Some(done), Some(total)) if total > 0 => {
                    Some(((done as f64 / total as f64) * 100.0).clamp(0.0, 100.0))
                }
                _ => None,
            }
        };
        view.updated_at = now.to_rfc3339();
    }

    pub fn set_attempt(&self, attempt: u32) {
        let mut view = self.view.lock().unwrap_or_else(|e| e.into_inner());
        if view.status == "running" {
            view.attempt = attempt;
            view.updated_at = Utc::now().to_rfc3339();
        }
    }

    pub fn succeed(&self, result: Value, message: impl Into<String>) {
        let mut view = self.view.lock().unwrap_or_else(|e| e.into_inner());
        if view.status != "running" {
            return;
        }
        view.status = "succeeded".to_owned();
        view.phase = "completed".to_owned();
        view.phase_started_at = Utc::now().to_rfc3339();
        view.message = message.into();
        view.can_cancel = false;
        view.can_pause = false;
        view.bytes_per_second = None;
        view.eta_seconds = None;
        view.result = Some(result);
        view.error = None;
        view.percent = Some(100.0);
        if let (Some(done), Some(total)) = (view.bytes_done, view.bytes_total)
            && total > 0
        {
            view.bytes_done = Some(total.max(done));
        }
        self.mark_terminal_order();
        view.updated_at = Utc::now().to_rfc3339();
        let snapshot = view.clone();
        drop(view);
        log_job_finished(&snapshot);
        self.release_maintenance();
        self.prune_owning_manager();
    }

    pub fn fail(&self, error: JobError) {
        let mut view = self.view.lock().unwrap_or_else(|e| e.into_inner());
        if view.status != "running" {
            return;
        }
        view.status = "failed".to_owned();
        view.phase = "failed".to_owned();
        view.phase_started_at = Utc::now().to_rfc3339();
        view.message = error.message.clone();
        view.can_cancel = false;
        view.can_pause = false;
        view.bytes_per_second = None;
        view.eta_seconds = None;
        view.error = Some(error);
        self.mark_terminal_order();
        view.updated_at = Utc::now().to_rfc3339();
        let snapshot = view.clone();
        drop(view);
        log_job_finished(&snapshot);
        self.release_maintenance();
        self.prune_owning_manager();
    }

    pub fn cancelled(&self) {
        let mut view = self.view.lock().unwrap_or_else(|e| e.into_inner());
        if view.status != "running" {
            return;
        }
        let paused = self.pause_requested.load(Ordering::SeqCst);
        if paused {
            view.status = "paused".to_owned();
            view.phase = "paused".to_owned();
            view.message =
                "Paused. Partial downloads and cached chunks were kept for resume.".to_owned();
        } else {
            view.status = "cancelled".to_owned();
            view.phase = "cancelled".to_owned();
            view.message = self
                .cancelled_message
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .unwrap_or_else(|| {
                    "Cancelled. Retained files can be resumed or reused next time.".to_owned()
                });
        }
        view.phase_started_at = Utc::now().to_rfc3339();
        view.can_cancel = false;
        view.can_pause = false;
        view.bytes_per_second = None;
        view.eta_seconds = None;
        self.mark_terminal_order();
        view.updated_at = Utc::now().to_rfc3339();
        self.transfer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset();
        let snapshot = view.clone();
        drop(view);
        log_job_finished(&snapshot);
        self.release_maintenance();
        self.prune_owning_manager();
    }

    /// Translate a cooperatively interrupted worker into its final state.
    pub fn finish_interrupted(&self) {
        self.cancelled();
    }

    pub fn view(&self) -> JobView {
        self.view.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

#[derive(Debug, Default)]
pub struct JobManager {
    jobs: Arc<Mutex<JobMap>>,
    sequence: AtomicU64,
    terminal_sequence: Arc<AtomicU64>,
}

fn prune_terminal_jobs(jobs: &mut JobMap) {
    let mut terminal: Vec<(u64, String)> = jobs
        .iter()
        .filter(|(_, handle)| handle.view().status != "running")
        .map(|(id, handle)| (handle.terminal_order.load(Ordering::Acquire), id.clone()))
        .collect();
    if terminal.len() <= MAX_TERMINAL_JOBS {
        return;
    }
    terminal.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    let remove = terminal.len() - MAX_TERMINAL_JOBS;
    for (_, id) in terminal.into_iter().take(remove) {
        jobs.remove(&id);
    }
}

impl JobManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn has_active(&self) -> bool {
        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .any(|job| job.view().status == "running")
    }

    pub fn create(&self, kind: &str, version: &str) -> Arc<JobHandle> {
        self.create_internal(kind, version, None, true)
    }

    pub fn create_for_catalog(
        &self,
        kind: &str,
        version: &str,
        catalog_id: &str,
    ) -> Arc<JobHandle> {
        self.create_internal(kind, version, Some(catalog_id.to_owned()), true)
    }

    /// Atomically check that no job is running and no maintenance/update/repair
    /// mutation owns the lifecycle gate, then insert the new job. Returns
    /// `None` without changing state when the lifecycle is busy.
    pub fn try_create_exclusive(
        &self,
        kind: &str,
        version: &str,
        catalog_id: Option<&str>,
        can_pause: bool,
    ) -> Option<Arc<JobHandle>> {
        let maintenance = crate::update_service::MAINTENANCE_LOCK.try_lock().ok()?;
        let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if jobs.values().any(|job| job.view().status == "running") {
            return None;
        }
        let (id, handle) = self.build_handle(
            kind,
            version,
            catalog_id.map(str::to_owned),
            can_pause,
            Some(maintenance),
        );
        jobs.insert(id, handle.clone());
        prune_terminal_jobs(&mut jobs);
        Some(handle)
    }

    /// Remove a job created before its worker was spawned, used when async
    /// preflight fails. Only the same handle instance can be rolled back.
    pub fn rollback_create(&self, handle: &Arc<JobHandle>) -> bool {
        let id = handle.view().id;
        let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if jobs
            .get(&id)
            .is_some_and(|existing| Arc::ptr_eq(existing, handle))
        {
            jobs.remove(&id);
            log_job_rolled_back(&handle.view());
            handle.release_maintenance();
            true
        } else {
            false
        }
    }

    /// Remove and return one job entry by ID.
    pub fn remove(&self, id: &str) -> Option<Arc<JobHandle>> {
        let removed = self
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        if let Some(handle) = &removed {
            handle.release_maintenance();
        }
        removed
    }

    /// User-install imports are cancellable but not resumable: cancellation
    /// removes their private work copy and leaves the original download alone.
    pub fn create_user_import(&self, version: &str, catalog_id: &str) -> Arc<JobHandle> {
        let handle =
            self.create_internal("userImport", version, Some(catalog_id.to_owned()), false);
        handle.configure_user_import_messages();
        handle
    }

    fn create_internal(
        &self,
        kind: &str,
        version: &str,
        catalog_id: Option<String>,
        can_pause: bool,
    ) -> Arc<JobHandle> {
        let (id, handle) = self.build_handle(kind, version, catalog_id, can_pause, None);
        let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        jobs.insert(id, handle.clone());
        prune_terminal_jobs(&mut jobs);
        handle
    }

    fn build_handle(
        &self,
        kind: &str,
        version: &str,
        catalog_id: Option<String>,
        can_pause: bool,
        maintenance: Option<tokio::sync::MutexGuard<'static, ()>>,
    ) -> (String, Arc<JobHandle>) {
        let now = Utc::now();
        let sequence = self.sequence.fetch_add(1, Ordering::SeqCst);
        let id = format!("{kind}-{}-{sequence}", now.timestamp_millis());
        let handle = Arc::new(JobHandle {
            view: Arc::new(Mutex::new(JobView {
                id: id.clone(),
                kind: kind.to_owned(),
                version: version.to_owned(),
                catalog_id,
                status: "running".to_owned(),
                phase: "starting".to_owned(),
                message: "Starting…".to_owned(),
                bytes_done: None,
                bytes_total: None,
                bytes_per_second: None,
                eta_seconds: None,
                percent: None,
                can_cancel: true,
                can_pause,
                attempt: 0,
                phase_started_at: now.to_rfc3339(),
                updated_at: now.to_rfc3339(),
                error: None,
                result: None,
            })),
            cancel: CancelFlag::new(),
            pause_requested: AtomicBool::new(false),
            cancel_message: Mutex::new(None),
            cancelled_message: Mutex::new(None),
            transfer: Mutex::new(TransferTracker::default()),
            maintenance: Mutex::new(maintenance),
            jobs: Some(Arc::downgrade(&self.jobs)),
            terminal_sequence: Arc::clone(&self.terminal_sequence),
            terminal_order: Arc::new(AtomicU64::new(0)),
        });
        log_job_started(&handle.view());
        (id, handle)
    }

    pub fn get(&self, id: &str) -> Option<Arc<JobHandle>> {
        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
    }

    /// The job that currently blocks maintenance, if any. Terminal jobs stay
    /// available for their owning view but are not active lifecycle work.
    pub fn active(&self) -> Option<Arc<JobHandle>> {
        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .find(|job| job.view().status == "running")
            .cloned()
    }
}

#[tauri::command]
pub fn get_job(job_id: String, jobs: State<'_, Arc<JobManager>>) -> Result<JobView, JobError> {
    jobs.get(&job_id)
        .map(|job| job.view())
        .ok_or_else(|| JobError {
            code: "job_not_found".to_owned(),
            message: "That operation is not known to this launcher run.".to_owned(),
            detail: None,
            retryable: false,
        })
}

#[tauri::command]
pub fn get_active_job(jobs: State<'_, Arc<JobManager>>) -> Option<JobView> {
    jobs.active().map(|job| job.view())
}

#[tauri::command]
pub fn cancel_job(job_id: String, jobs: State<'_, Arc<JobManager>>) -> Result<JobView, JobError> {
    let job = jobs.get(&job_id).ok_or_else(|| JobError {
        code: "job_not_found".to_owned(),
        message: "That operation is not known to this launcher run.".to_owned(),
        detail: None,
        retryable: false,
    })?;
    job.request_cancel();
    Ok(job.view())
}

#[tauri::command]
pub fn pause_job(job_id: String, jobs: State<'_, Arc<JobManager>>) -> Result<JobView, JobError> {
    let job = jobs.get(&job_id).ok_or_else(|| JobError {
        code: "job_not_found".to_owned(),
        message: "That operation is not known to this launcher run.".to_owned(),
        detail: None,
        retryable: false,
    })?;
    job.request_pause();
    Ok(job.view())
}

#[cfg(test)]
mod tests {
    use super::{JobManager, TRANSFER_RATE_WINDOW, TransferTracker, is_processing_only_phase};
    use std::sync::{Arc, Barrier};
    use std::time::{Duration, Instant};

    #[test]
    fn job_progress_is_bounded_and_cancellation_is_cooperative() {
        let manager = JobManager::new();
        let job = manager.create("install", "44.1.4.1");
        assert!(manager.has_active());
        job.update("copying_base", "Copying", Some(25), Some(100));
        assert_eq!(job.view().percent, Some(25.0));
        job.update("copying_base", "Copying", Some(120), Some(100));
        assert_eq!(job.view().percent, Some(100.0));

        job.request_cancel();
        let cancelling = job.view();
        assert!(job.is_cancelled());
        assert_eq!(cancelling.status, "running");
        assert_eq!(cancelling.phase, "cancelling");
        assert!(!cancelling.can_cancel);

        job.update(
            "committing",
            "Should not overwrite cancelling state",
            None,
            None,
        );
        assert_eq!(job.view().phase, "cancelling");
        job.cancelled();
        let cancelled = job.view();
        assert_eq!(cancelled.status, "cancelled");
        assert!(cancelled.result.is_none());
        assert!(!manager.has_active());
    }

    #[test]
    fn terminal_jobs_ignore_late_updates_and_cannot_be_cancelled() {
        let manager = JobManager::new();
        let job = manager.create("prepare", "44.1.4.1");
        job.succeed(serde_json::json!({ "version": "44.1.4.1" }), "Ready");
        job.request_cancel();
        job.fail(super::JobError {
            code: "late".to_owned(),
            message: "late".to_owned(),
            detail: None,
            retryable: false,
        });
        let view = job.view();
        assert_eq!(view.status, "succeeded");
        assert_eq!(view.percent, Some(100.0));
        assert!(view.error.is_none());
        assert!(view.result.is_some());
        assert!(!job.is_cancelled());
    }

    #[test]
    fn pause_is_cooperative_and_reports_a_resumable_paused_state() {
        let manager = JobManager::new();
        let job = manager.create("prepare", "44.1.4.1");
        job.update("acquiring_patch", "Downloading", Some(40), Some(100));
        job.request_pause();
        let pausing = job.view();
        assert_eq!(pausing.status, "running");
        assert_eq!(pausing.phase, "pausing");
        assert!(!pausing.can_pause);
        assert!(!pausing.can_cancel);
        assert_eq!(pausing.bytes_done, Some(40));
        assert!(manager.has_active());

        job.finish_interrupted();
        let paused = job.view();
        assert_eq!(paused.status, "paused");
        assert_eq!(paused.phase, "paused");
        assert_eq!(paused.bytes_done, Some(40));
        assert!(paused.error.is_none());
        assert!(!manager.has_active());
        job.request_pause();
        assert_eq!(job.view().status, "paused");
    }

    #[test]
    fn transfer_rate_is_a_windowed_average_with_eta_and_spike_decay() {
        let mut tracker = TransferTracker::default();
        let start = Instant::now();
        let (rate, eta) = tracker.observe("acquiring_patch", Some(1_000), Some(10_001_000), start);
        assert_eq!(rate, None);
        assert_eq!(eta, None);

        let (rate, eta) = tracker.observe(
            "acquiring_patch",
            Some(1_001_000),
            Some(10_001_000),
            start + Duration::from_secs(1),
        );
        assert_eq!(rate, Some(1_000_000));
        assert_eq!(eta, Some(9));

        let (rate, eta) = tracker.observe(
            "acquiring_patch",
            Some(3_001_000),
            Some(10_001_000),
            start + Duration::from_secs(3),
        );
        assert_eq!(rate, Some(1_000_000));
        assert_eq!(eta, Some(7));

        // A burst at one instant affects the short window, then ages out
        // instead of permanently lowering the ETA after the transfer settles.
        let (rate, _) = tracker.observe(
            "acquiring_patch",
            Some(53_001_000),
            Some(100_001_000),
            start + Duration::from_secs(4),
        );
        assert!(rate.is_some_and(|value| value > 10_000_000));
        let (rate, eta) = tracker.observe(
            "acquiring_patch",
            Some(53_001_000),
            Some(100_001_000),
            start + Duration::from_secs(4) + TRANSFER_RATE_WINDOW,
        );
        assert_eq!(rate, Some(0));
        assert_eq!(eta, None);
    }

    #[test]
    fn transfer_rate_resets_on_phase_change_rewind_and_pause() {
        let mut tracker = TransferTracker::default();
        let start = Instant::now();
        assert!(
            tracker
                .observe("acquiring_base", Some(0), Some(100), start)
                .0
                .is_none()
        );
        assert!(
            tracker
                .observe(
                    "acquiring_base",
                    Some(10),
                    Some(100),
                    start + Duration::from_secs(1)
                )
                .0
                .is_some()
        );

        let (rate, eta) = tracker.observe(
            "acquiring_patch",
            Some(10),
            Some(100),
            start + Duration::from_secs(2),
        );
        assert_eq!((rate, eta), (None, None));
        assert!(
            tracker
                .observe(
                    "acquiring_patch",
                    Some(20),
                    Some(100),
                    start + Duration::from_secs(3)
                )
                .0
                .is_some()
        );

        let (rate, eta) = tracker.observe(
            "acquiring_patch",
            Some(5),
            Some(100),
            start + Duration::from_secs(4),
        );
        assert_eq!((rate, eta), (None, None));
        assert!(
            tracker
                .observe(
                    "acquiring_patch",
                    Some(15),
                    Some(100),
                    start + Duration::from_secs(5)
                )
                .0
                .is_some()
        );
        tracker.reset();
        let (rate, eta) = tracker.observe(
            "acquiring_patch",
            Some(15),
            Some(100),
            start + Duration::from_secs(6),
        );
        assert_eq!((rate, eta), (None, None));
    }

    #[test]
    fn job_view_exposes_rate_and_eta_fields_and_clears_them_when_paused() {
        let manager = JobManager::new();
        let job = manager.create("prepare", "41.0.7");
        let value = serde_json::to_value(job.view()).unwrap();
        assert!(
            value
                .get("bytesPerSecond")
                .is_some_and(|value| value.is_null())
        );
        assert!(value.get("etaSeconds").is_some_and(|value| value.is_null()));

        job.update("acquiring_patch", "Downloading", Some(100), Some(1_000));
        job.request_pause();
        let pausing = job.view();
        assert_eq!(pausing.bytes_per_second, None);
        assert_eq!(pausing.eta_seconds, None);
        job.finish_interrupted();
        assert_eq!(job.view().bytes_per_second, None);
        assert_eq!(job.view().eta_seconds, None);
    }

    #[test]
    fn processing_phases_clear_transfer_telemetry_and_percentage() {
        for (kind, phase) in [
            ("prepare", "verifying_base"),
            ("prepare", "inspecting_archive"),
            ("install", "hashing_output"),
            ("install", "verifying"),
            ("install", "cleaning"),
        ] {
            assert!(is_processing_only_phase(kind, phase), "{kind}/{phase}");
        }
        for (kind, phase) in [
            ("prepare", "acquiring_base"),
            ("prepare", "acquiring_patch"),
            ("prepare", "unpacking_base"),
            ("install", "installing"),
            ("runtime", "verifying"),
        ] {
            assert!(!is_processing_only_phase(kind, phase), "{kind}/{phase}");
        }

        let manager = JobManager::new();
        let job = manager.create("prepare", "44.1.4.1");
        job.update("acquiring_patch", "Downloading", Some(100), Some(1_000));
        {
            let mut view = job.view.lock().unwrap();
            view.bytes_per_second = Some(123_456);
            view.eta_seconds = Some(9);
        }
        job.update(
            "verifying_base",
            "Verifying cached base chunks with Mango",
            Some(1_000),
            Some(1_000),
        );
        let view = job.view();
        assert_eq!(view.phase, "verifying_base");
        assert_eq!(view.bytes_per_second, None);
        assert_eq!(view.eta_seconds, None);
        assert_eq!(view.percent, None);
        assert!(!view.phase_started_at.is_empty());

        job.update("unpacking_base", "Fallback unpack", None, None);
        let view = job.view();
        assert_eq!(view.phase, "unpacking_base");
        assert_eq!(view.bytes_per_second, None);
        assert_eq!(view.eta_seconds, None);
        assert_eq!(
            view.percent, None,
            "fallback without telemetry stays indeterminate"
        );
        let serialized = serde_json::to_value(&view).unwrap();
        assert!(
            serialized
                .get("phaseStartedAt")
                .and_then(|value| value.as_str())
                .is_some_and(|value| value.ends_with('Z') || value.contains('+'))
        );
    }

    #[test]
    fn native_unpack_bytes_keep_percentage_and_derive_rate_and_eta() {
        let manager = JobManager::new();
        let job = manager.create("prepare", "24.2.0");
        job.update(
            "unpacking_base",
            "Unpacking verified base",
            Some(100_000_000),
            Some(1_000_000_000),
        );
        let first = job.view();
        assert_eq!(first.phase, "unpacking_base");
        assert_eq!(first.percent, Some(10.0));
        std::thread::sleep(std::time::Duration::from_millis(270));
        job.update(
            "unpacking_base",
            "Unpacking verified base",
            Some(200_000_000),
            Some(1_000_000_000),
        );
        let view = job.view();
        assert_eq!(view.percent, Some(20.0));
        assert!(view.bytes_per_second.is_some());
        assert!(view.eta_seconds.is_some());
        assert_eq!(view.bytes_done, Some(200_000_000));
        assert_eq!(view.bytes_total, Some(1_000_000_000));
    }

    #[test]
    fn try_create_exclusive_prevents_double_start_and_rollback_releases_the_slot() {
        let manager = JobManager::new();
        let first = loop {
            if let Some(job) = manager.try_create_exclusive("prepare", "44.1.4.1", None, true) {
                break job;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        assert!(manager.has_active());
        assert!(
            manager
                .try_create_exclusive("install", "44.1.4.1", None, true)
                .is_none(),
            "a second job must not start while one is running"
        );
        assert!(manager.rollback_create(&first));
        assert!(!manager.has_active());
        assert!(!manager.rollback_create(&first));

        let second = loop {
            if let Some(job) = manager.try_create_exclusive("install", "44.1.4.1", None, true) {
                break job;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        second.succeed(serde_json::json!({}), "done");
        assert!(!manager.has_active());
        assert!(
            manager.remove(&second.view().id).is_some(),
            "terminal jobs can be removed"
        );
    }

    #[test]
    fn terminal_jobs_are_capped_while_active_jobs_are_retained() {
        let manager = JobManager::new();
        let jobs: Vec<_> = (0..40)
            .map(|index| manager.create("install", &format!("44.1.4.{index}")))
            .collect();
        let ids: Vec<_> = jobs.iter().map(|job| job.view().id).collect();
        for job in &jobs[..8] {
            job.succeed(serde_json::json!({}), "done");
        }
        assert_eq!(jobs.len(), 40, "active jobs must not be pruned");
        assert_eq!(manager.jobs.lock().unwrap().len(), 40);
        for job in &jobs[8..] {
            job.succeed(serde_json::json!({}), "done");
        }
        let retained = manager.jobs.lock().unwrap();
        assert_eq!(retained.len(), 32);
        for id in &ids[..8] {
            assert!(
                !retained.contains_key(id),
                "oldest terminal job was evicted"
            );
        }
        for id in &ids[8..] {
            assert!(
                retained.contains_key(id),
                "recent terminal job was retained"
            );
        }
    }

    #[test]
    fn try_create_exclusive_is_atomic_under_concurrent_starters() {
        let mut last_started = 0;
        for _ in 0..100 {
            let manager = Arc::new(JobManager::new());
            let barrier = Arc::new(Barrier::new(8));
            let mut threads = Vec::new();
            for index in 0..8 {
                let manager = Arc::clone(&manager);
                let barrier = Arc::clone(&barrier);
                threads.push(std::thread::spawn(move || {
                    barrier.wait();
                    manager
                        .try_create_exclusive(
                            "install",
                            &format!("44.1.4.{index}"),
                            Some("patch:race"),
                            true,
                        )
                        .is_some()
                }));
            }
            let started = threads
                .into_iter()
                .filter_map(|thread| thread.join().ok())
                .filter(|started| *started)
                .count();
            last_started = started;
            if started == 0 {
                // A parallel test may briefly hold the shared maintenance gate.
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            assert_eq!(started, 1, "exactly one concurrent starter may win");
            return;
        }
        assert_eq!(
            last_started, 1,
            "at least one starter should acquire the lifecycle gate"
        );
    }
}
