use crate::cache::{cleanup_tmp_files_only, inspect_task_cache_progress, source_file_stamp};
use crate::config::{load_or_create_config, state_file_path, to_extended_win_path, write_atomic, AppConfig};
use crate::encoder::{run_job, JobOutcome};
use crate::models::{
    AppSnapshot, AppStats, Job, JobFailureKind, JobStatus, LogEntry, QbConnectionStatus,
};
use crate::qbittorrent::{normalize_path, normalize_path_str, QbClient, QbSnapshot};
use crate::scanner::{
    compute_mirrored_output_path, evaluate_readiness, scan_library, update_stability,
    FileObservation,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use tokio::sync::Notify;

#[derive(Debug, Serialize, Deserialize, Default)]
struct PersistedState {
    jobs: Vec<Job>,
}

pub struct AppStateInner {
    pub config: AppConfig,
    pub config_load_error: Option<String>,
    pub config_writes_suspended: bool,
    pub config_revision: u64,
    pub queue_revision: u64,
    pub needs_rescan: bool,
    pub jobs: Vec<Job>,
    pub qb_status: QbConnectionStatus,
    pub is_scanning: bool,
    pub active_job_id: Option<String>,
    pub logs: Vec<LogEntry>,
    pub observations: HashMap<String, FileObservation>,
    pub cancel_flag: Option<Arc<AtomicBool>>,
}

#[derive(Clone)]
pub struct SharedState {
    pub inner: Arc<Mutex<AppStateInner>>,
    pub qb_client: QbClient,
    pub scan_notify: Arc<Notify>,
    pub shutdown_flag: Arc<AtomicBool>,
    pub active_pid: Arc<Mutex<Option<u32>>>,
}

impl SharedState {
    pub fn new() -> Self {
        let load_res = load_or_create_config();
        let mut config = load_res.config;
        let mut config_load_error = load_res.load_error;
        let config_writes_suspended = load_res.writes_suspended;

        let dir_check = config.validate_directories();
        if let Err(ref dir_err) = dir_check {
            config.enabled = false;
            if config_load_error.is_none() {
                config_load_error = Some(dir_err.clone());
            }
        }
        if config_writes_suspended {
            config.enabled = false;
        }

        let mut jobs = load_persisted_jobs();

        // Only run startup temp cleanup when config loaded cleanly and directories do not overlap
        if !config_writes_suspended && dir_check.is_ok() {
            cleanup_tmp_files_only(&config.output_dir, None);
        }

        // Recover any interrupted encoding jobs from a prior unexpected exit
        for job in &mut jobs {
            let cache_prog = inspect_task_cache_progress(
                &config,
                Path::new(&job.source_path),
                Path::new(&job.output_path),
            );
            if matches!(job.status, JobStatus::Encoding | JobStatus::Copying) {
                job.status = JobStatus::Queued;
                job.fps = None;
                job.speed = None;
                job.eta_secs = None;
                if let Some((done, total)) = cache_prog {
                    job.cache_chunks_done = Some(done);
                    job.cache_chunks_total = Some(total);
                    job.progress_pct = if total > 0 {
                        ((done as f64 / total as f64) * 98.0).clamp(0.0, 98.0)
                    } else {
                        0.0
                    };
                    job.status_detail = format!(
                        "Recovered after exit (resumable: {}/{} chunks)",
                        done, total
                    );
                } else {
                    job.cache_chunks_done = None;
                    job.cache_chunks_total = None;
                    job.progress_pct = 0.0;
                    job.status_detail = "Recovered after restart".to_string();
                }
            } else if job.status == JobStatus::Queued {
                if let Some((done, total)) = cache_prog {
                    job.cache_chunks_done = Some(done);
                    job.cache_chunks_total = Some(total);
                    if total > 0 && done > 0 {
                        job.progress_pct = ((done as f64 / total as f64) * 98.0).clamp(0.0, 98.0);
                    }
                }
            }
        }

        let mut logs = Vec::new();
        logs.push(LogEntry {
            timestamp: Utc::now().to_rfc3339(),
            level: "INFO".to_string(),
            message: format!(
                "Initialized. Source: {} | Output: {} | Auto-compress: {}",
                config.source_dir,
                config.output_dir,
                if config.enabled { "ENABLED" } else { "DISABLED" }
            ),
        });
        if let Some(ref err) = config_load_error {
            logs.push(LogEntry {
                timestamp: Utc::now().to_rfc3339(),
                level: "ERROR".to_string(),
                message: err.clone(),
            });
        }

        Self {
            inner: Arc::new(Mutex::new(AppStateInner {
                config,
                config_load_error,
                config_writes_suspended,
                config_revision: 0,
                queue_revision: 0,
                needs_rescan: true,
                jobs,
                qb_status: QbConnectionStatus::default(),
                is_scanning: false,
                active_job_id: None,
                logs,
                observations: HashMap::new(),
                cancel_flag: None,
            })),
            qb_client: QbClient::new(),
            scan_notify: Arc::new(Notify::new()),
            shutdown_flag: Arc::new(AtomicBool::new(false)),
            active_pid: Arc::new(Mutex::new(None)),
        }
    }

    pub fn push_log(&self, level: &str, message: impl Into<String>) {
        let mut guard = self.inner.lock().unwrap();
        push_log_locked(&mut guard, level, message.into());
    }

    pub fn snapshot(&self) -> AppSnapshot {
        let guard = self.inner.lock().unwrap();
        build_snapshot_locked(&guard)
    }

    pub fn persist_jobs(&self) {
        let jobs = {
            let guard = self.inner.lock().unwrap();
            guard.jobs.clone()
        };
        let state = PersistedState { jobs };
        if let Ok(json) = serde_json::to_string_pretty(&state) {
            let _ = write_atomic(&state_file_path(), &json);
        }
    }

    pub fn emit_state(&self, app: &AppHandle) {
        let snap = self.snapshot();
        let _ = app.emit("state-changed", snap);
    }
}

fn push_log_locked(inner: &mut AppStateInner, level: &str, message: String) {
    inner.logs.push(LogEntry {
        timestamp: Utc::now().to_rfc3339(),
        level: level.to_string(),
        message,
    });
    if inner.logs.len() > 300 {
        let drain_count = inner.logs.len() - 300;
        inner.logs.drain(..drain_count);
    }
}

fn build_snapshot_locked(inner: &AppStateInner) -> AppSnapshot {
    let mut stats = AppStats::default();
    stats.total_jobs = inner.jobs.len();
    for j in &inner.jobs {
        match j.status {
            JobStatus::Queued => stats.queued += 1,
            JobStatus::WaitingDownload => stats.waiting += 1,
            JobStatus::Encoding | JobStatus::Copying => stats.encoding += 1,
            JobStatus::Completed => {
                stats.completed += 1;
                stats.total_source_bytes += j.source_size;
                stats.total_output_bytes += j.output_size.unwrap_or(0);
            }
            JobStatus::Skipped => stats.skipped += 1,
            JobStatus::Failed => stats.failed += 1,
            JobStatus::Cancelled => stats.cancelled += 1,
        }
    }

    let qb_password_configured = !inner.config.qb_password.is_empty();
    let mut safe_cfg = inner.config.clone();
    safe_cfg.qb_password = String::new();

    AppSnapshot {
        config: safe_cfg,
        qb_password_configured,
        config_error: inner.config_load_error.clone(),
        jobs: inner.jobs.clone(),
        qb_status: inner.qb_status.clone(),
        is_scanning: inner.is_scanning,
        active_job_id: inner.active_job_id.clone(),
        stats,
        logs: inner.logs.iter().rev().cloned().collect(),
    }
}

fn load_persisted_jobs() -> Vec<Job> {
    let path = state_file_path();
    if let Ok(raw) = fs::read_to_string(path) {
        if let Ok(parsed) = serde_json::from_str::<PersistedState>(&raw) {
            return parsed.jobs;
        }
    }
    Vec::new()
}

pub fn merge_scan_jobs(
    live_jobs: &mut Vec<Job>,
    pre_scan_ids: &HashSet<String>,
    mut scanned_jobs: Vec<Job>,
    active_job_id: Option<&str>,
    queue_mutated: bool,
) {
    if !queue_mutated {
        if let Some(active_id) = active_job_id {
            if let Some(live_job) = live_jobs.iter().find(|j| j.id == active_id).cloned() {
                if let Some(slot) = scanned_jobs.iter_mut().find(|j| j.id == active_id) {
                    *slot = live_job;
                }
            }
        }
        *live_jobs = scanned_jobs;
        return;
    }

    let mut scanned_by_id: HashMap<String, Job> = scanned_jobs
        .iter()
        .cloned()
        .map(|j| (j.id.clone(), j))
        .collect();
    let live_sources: HashSet<String> = live_jobs
        .iter()
        .map(|j| normalize_path_str(&j.source_path))
        .collect();

    for live in live_jobs.iter_mut() {
        if Some(live.id.as_str()) == active_job_id {
            scanned_by_id.remove(&live.id);
            continue;
        }
        if let Some(scanned) = scanned_by_id.remove(&live.id) {
            if live.status == JobStatus::WaitingDownload && scanned.status == JobStatus::Queued {
                *live = scanned;
            }
        }
    }

    for scanned in scanned_jobs {
        if !pre_scan_ids.contains(&scanned.id)
            && !live_sources.contains(&normalize_path_str(&scanned.source_path))
        {
            live_jobs.push(scanned);
        }
    }
}

async fn perform_scan(state: &SharedState, app: &AppHandle) {
    let (cfg, scan_cfg_rev) = {
        let mut guard = state.inner.lock().unwrap();
        if guard.is_scanning {
            return;
        }
        guard.is_scanning = true;
        guard.needs_rescan = false;
        (guard.config.clone(), guard.config_revision)
    };
    state.emit_state(app);

    let qb_snap: Option<QbSnapshot> = if cfg.qb_check_mode == "filesystem_only" {
        let mut guard = state.inner.lock().unwrap();
        guard.qb_status = QbConnectionStatus {
            connected: false,
            version: None,
            active_torrents: 0,
            message: "Filesystem-only mode (qBittorrent API disabled)".to_string(),
            checked_at: Some(Utc::now().to_rfc3339()),
        };
        None
    } else {
        match state.qb_client.fetch_snapshot(&cfg).await {
            Ok(snap) => {
                let mut guard = state.inner.lock().unwrap();
                guard.qb_status = QbConnectionStatus {
                    connected: true,
                    version: snap.version.clone(),
                    active_torrents: snap.active_torrents,
                    message: snap.message.clone(),
                    checked_at: Some(Utc::now().to_rfc3339()),
                };
                Some(snap)
            }
            Err(err) => {
                let mut guard = state.inner.lock().unwrap();
                guard.qb_status = QbConnectionStatus {
                    connected: false,
                    version: None,
                    active_torrents: 0,
                    message: err,
                    checked_at: Some(Utc::now().to_rfc3339()),
                };
                None
            }
        }
    };

    let (mut jobs_snapshot, mut observations_snapshot, start_revision, pre_scan_ids) = {
        let guard = state.inner.lock().unwrap();
        let ids: HashSet<String> = guard.jobs.iter().map(|j| j.id.clone()).collect();
        (
            guard.jobs.clone(),
            guard.observations.clone(),
            guard.queue_revision,
            ids,
        )
    };

    let report = scan_library(
        &cfg,
        &mut jobs_snapshot,
        &mut observations_snapshot,
        qb_snap.as_ref(),
        cfg.enabled,
        scan_cfg_rev,
    )
    .await;

    {
        let mut guard = state.inner.lock().unwrap();
        let active_id = guard.active_job_id.clone();
        let queue_mutated = guard.queue_revision != start_revision;
        merge_scan_jobs(
            &mut guard.jobs,
            &pre_scan_ids,
            jobs_snapshot,
            active_id.as_deref(),
            queue_mutated,
        );
        guard.observations = observations_snapshot;
        guard.is_scanning = false;
        if report.new_jobs > 0 || report.promoted_jobs > 0 || report.synced_sidecar_subs > 0 {
            push_log_locked(
                &mut guard,
                "INFO",
                format!(
                    "Scan finished: {} videos found ({} already compressed, {} new, {} promoted, {} sidecar subs synced)",
                    report.discovered_videos,
                    report.already_compressed,
                    report.new_jobs,
                    report.promoted_jobs,
                    report.synced_sidecar_subs
                ),
            );
        }
        for msg in report.messages {
            push_log_locked(&mut guard, "INFO", msg);
        }
    }

    state.persist_jobs();
    state.emit_state(app);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchDeferReason {
    NeedsRescan(String),
    NotReady(String),
}

pub fn prepare_job_dispatch_preflight(
    job: &Job,
    cfg: &AppConfig,
    current_config_revision: u64,
    observations: &mut HashMap<String, FileObservation>,
    qb: Option<&QbSnapshot>,
) -> Result<(), DispatchDeferReason> {
    if job.scanned_config_revision != current_config_revision {
        return Err(DispatchDeferReason::NeedsRescan(
            "Configuration changed after job was queued; waiting for rescan".to_string(),
        ));
    }

    let src = Path::new(&job.source_path);
    let dst = Path::new(&job.output_path);
    let Some((_, expected_dst)) = compute_mirrored_output_path(
        Path::new(&cfg.source_dir),
        Path::new(&cfg.output_dir),
        src,
        &cfg.container,
    ) else {
        return Err(DispatchDeferReason::NeedsRescan(
            "Source path outside configured source folder; waiting for rescan".to_string(),
        ));
    };
    if normalize_path(&expected_dst) != normalize_path(dst) {
        return Err(DispatchDeferReason::NeedsRescan(
            "Output destination changed in config; waiting for rescan".to_string(),
        ));
    }

    if job.subtitle_retry_pending {
        return Ok(());
    }

    let ext_src = to_extended_win_path(src);
    let Some(meta) = fs::metadata(&ext_src).ok() else {
        return Err(DispatchDeferReason::NotReady(
            "Source file missing or unreadable".to_string(),
        ));
    };
    let live_size = meta.len();
    let live_modified = meta.modified().ok();
    let (_, live_mtime) = source_file_stamp(src).unwrap_or((live_size, 0));

    let live_stable = update_stability(src, live_size, live_modified, cfg.stability_secs, observations);

    if live_size != job.source_size
        || (job.source_mtime_secs.is_some() && job.source_mtime_secs != Some(live_mtime))
    {
        return Err(DispatchDeferReason::NotReady(
            "Source file changed before dispatch; reconfirming stability".to_string(),
        ));
    }

    let (ready, detail) = evaluate_readiness(src, live_size, live_stable, cfg, qb);
    if !ready {
        return Err(DispatchDeferReason::NotReady(detail));
    }

    Ok(())
}

pub fn spawn_background_worker(state: SharedState, app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let mut last_scan = Instant::now() - Duration::from_secs(3600);

        loop {
            if state.shutdown_flag.load(Ordering::Relaxed) {
                break;
            }

            let (scan_interval, need_rescan_now) = {
                let guard = state.inner.lock().unwrap();
                (
                    Duration::from_secs(guard.config.scan_interval_secs),
                    guard.needs_rescan,
                )
            };

            if need_rescan_now || last_scan.elapsed() >= scan_interval {
                perform_scan(&state, &app).await;
                last_scan = Instant::now();
            }

            let next_job: Option<(Job, AppConfig, u64, Arc<AtomicBool>)> = {
                let mut guard = state.inner.lock().unwrap();
                if guard.config.enabled
                    && !guard.config_writes_suspended
                    && !guard.needs_rescan
                    && guard.config.validate_directories().is_ok()
                    && guard.active_job_id.is_none()
                {
                    if let Some(pos) = guard
                        .jobs
                        .iter()
                        .position(|j| j.status == JobStatus::Queued)
                    {
                        let cancel = Arc::new(AtomicBool::new(false));
                        guard.jobs[pos].status = JobStatus::Encoding;
                        guard.jobs[pos].status_detail = "Verifying readiness...".to_string();
                        guard.jobs[pos].started_at = Some(Utc::now().to_rfc3339());
                        guard.jobs[pos].finished_at = None;
                        guard.jobs[pos].error = None;
                        guard.jobs[pos].progress_pct = 0.0;
                        let job = guard.jobs[pos].clone();
                        let cfg = guard.config.clone();
                        let cfg_rev = guard.config_revision;
                        guard.active_job_id = Some(job.id.clone());
                        guard.cancel_flag = Some(cancel.clone());
                        Some((job, cfg, cfg_rev, cancel))
                    } else {
                        None
                    }
                } else {
                    None
                }
            };

            if let Some((job, cfg, cfg_rev, cancel)) = next_job {
                let fresh_qb = if cfg.qb_check_mode == "filesystem_only" || job.subtitle_retry_pending
                {
                    None
                } else {
                    state.qb_client.fetch_snapshot(&cfg).await.ok()
                };
                let preflight = {
                    let mut guard = state.inner.lock().unwrap();
                    let live_rev = guard.config_revision;
                    let live_cfg = guard.config.clone();
                    if live_rev != cfg_rev {
                        Err(DispatchDeferReason::NeedsRescan(
                            "Configuration changed during readiness check; rescanning".to_string(),
                        ))
                    } else {
                        prepare_job_dispatch_preflight(
                            &job,
                            &live_cfg,
                            live_rev,
                            &mut guard.observations,
                            fresh_qb.as_ref(),
                        )
                    }
                };

                if let Err(reason) = preflight {
                    {
                        let mut guard = state.inner.lock().unwrap();
                        guard.active_job_id = None;
                        guard.cancel_flag = None;
                        match &reason {
                            DispatchDeferReason::NeedsRescan(msg) => {
                                guard.needs_rescan = true;
                                if let Some(j) = guard.jobs.iter_mut().find(|j| j.id == job.id) {
                                    j.status = JobStatus::Queued;
                                    j.status_detail = msg.clone();
                                    j.started_at = None;
                                }
                                push_log_locked(
                                    &mut guard,
                                    "INFO",
                                    format!("Deferred {} for rescan: {}", job.relative_path, msg),
                                );
                            }
                            DispatchDeferReason::NotReady(msg) => {
                                if let Some(j) = guard.jobs.iter_mut().find(|j| j.id == job.id) {
                                    j.status = JobStatus::WaitingDownload;
                                    j.status_detail = msg.clone();
                                    j.started_at = None;
                                }
                                push_log_locked(
                                    &mut guard,
                                    "WARN",
                                    format!("Deferred {}: {}", job.relative_path, msg),
                                );
                            }
                        }
                    }
                    state.persist_jobs();
                    state.emit_state(&app);
                    if matches!(reason, DispatchDeferReason::NotReady(_)) {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                    continue;
                }

                state.push_log("INFO", format!("Starting job: {}", job.relative_path));
                state.persist_jobs();
                state.emit_state(&app);
                let state_for_cb = state.clone();
                let app_for_cb = app.clone();
                let job_id = job.id.clone();

                let outcome = run_job(
                    &job,
                    &cfg,
                    cancel,
                    state.active_pid.clone(),
                    move |upd| {
                        {
                            let mut guard = state_for_cb.inner.lock().unwrap();
                            if let Some(j) = guard.jobs.iter_mut().find(|j| j.id == job_id) {
                                j.status = upd.status.clone();
                                j.source_codec = upd.source_codec.clone();
                                j.duration_secs = upd.duration_secs;
                                j.progress_pct = upd.progress_pct;
                                j.fps = upd.fps;
                                j.speed = upd.speed;
                                j.eta_secs = upd.eta_secs;
                                if upd.output_size.is_some() {
                                    j.output_size = upd.output_size;
                                }
                                if upd.chunks_done.is_some() {
                                    j.cache_chunks_done = upd.chunks_done;
                                }
                                if upd.chunks_total.is_some() {
                                    j.cache_chunks_total = upd.chunks_total;
                                }
                                j.status_detail = if let Some(override_msg) = upd.detail_override {
                                    override_msg
                                } else {
                                    let chunk_part = match (upd.chunks_done, upd.chunks_total) {
                                        (Some(d), Some(t)) => format!("chunk {}/{}, ", d, t),
                                        _ => String::new(),
                                    };
                                    format!(
                                        "Encoding AV1 ({}{:.1}%{})",
                                        chunk_part,
                                        upd.progress_pct,
                                        upd.speed
                                            .map(|s| format!(", {:.2}x", s))
                                            .unwrap_or_default()
                                    )
                                };
                            }
                        }
                        if upd.chunk_committed {
                            state_for_cb.persist_jobs();
                        }
                        state_for_cb.emit_state(&app_for_cb);
                    },
                )
                .await;

                {
                    let mut guard = state.inner.lock().unwrap();
                    guard.active_job_id = None;
                    guard.cancel_flag = None;
                    let mut pending_logs: Vec<(&'static str, String)> = Vec::new();
                    if let Some(j) = guard.jobs.iter_mut().find(|j| j.id == job.id) {
                        j.finished_at = Some(Utc::now().to_rfc3339());
                        j.eta_secs = Some(0);
                        match outcome {
                            JobOutcome::Completed {
                                output_size,
                                output_mtime_secs,
                                output_fingerprint,
                                encoding_signature,
                                source_mtime_secs,
                                source_fingerprint,
                                source_codec,
                                duration_secs,
                                output_codec,
                                copied_subtitles,
                                was_copy,
                                has_embedded_subs,
                                updated_sidecar_digests,
                                dropped_sub_codecs,
                            } => {
                                j.status = JobStatus::Completed;
                                j.output_size = Some(output_size);
                                j.source_codec = source_codec;
                                j.duration_secs = duration_secs;
                                j.progress_pct = 100.0;
                                j.copied_subtitles += copied_subtitles;
                                j.cache_chunks_done = None;
                                j.cache_chunks_total = None;
                                j.error = None;
                                j.failure_kind = None;
                                j.subtitle_error = None;
                                j.subtitle_retry_pending = false;
                                j.pending_source_replacement = false;
                                j.overwrite_approval = None;
                                j.subtitles_synced = j.copied_subtitles > 0;
                                j.synced_sidecar_digests = updated_sidecar_digests;
                                j.source_mtime_secs = Some(source_mtime_secs);
                                j.verified_source_size = Some(j.source_size);
                                j.verified_source_mtime_secs = Some(source_mtime_secs);
                                j.verified_source_fingerprint = source_fingerprint;
                                j.verified_encoding_signature = Some(encoding_signature);
                                j.verified_output_size = Some(output_size);
                                j.verified_output_mtime_secs = output_mtime_secs;
                                j.verified_output_fingerprint = output_fingerprint;
                                j.verified_output_duration_secs = duration_secs;
                                j.verified_output_codec = output_codec;
                                j.skipped_policy = None;
                                j.skipped_source_size = None;
                                j.skipped_source_mtime_secs = None;
                                let sub_note = if copied_subtitles > 0 {
                                    format!(", +{} sidecar sub(s)", copied_subtitles)
                                } else if has_embedded_subs {
                                    ", embedded subs kept".to_string()
                                } else {
                                    String::new()
                                };
                                j.status_detail = if was_copy {
                                    format!("Copied AV1 source{}", sub_note)
                                } else {
                                    format!("Compressed to AV1{}", sub_note)
                                };
                                if !dropped_sub_codecs.is_empty() {
                                    pending_logs.push((
                                        "WARN",
                                        format!(
                                            "{}: dropped incompatible subtitle codec(s) {:?} for {} container",
                                            j.relative_path, dropped_sub_codecs, cfg.container
                                        ),
                                    ));
                                }
                                pending_logs.push((
                                    "INFO",
                                    format!("Completed: {} ({})", j.relative_path, j.status_detail),
                                ));
                            }
                            JobOutcome::SubtitleFailed {
                                error,
                                output_size,
                                output_mtime_secs,
                                output_fingerprint,
                                encoding_signature,
                                source_mtime_secs,
                                source_fingerprint,
                                source_codec,
                                duration_secs,
                                output_codec,
                                updated_sidecar_digests,
                                dropped_sub_codecs,
                            } => {
                                j.status = JobStatus::Failed;
                                j.failure_kind = Some(JobFailureKind::SubtitleError);
                                j.subtitle_retry_pending = false;
                                j.pending_source_replacement = false;
                                j.overwrite_approval = None;
                                j.output_size = Some(output_size);
                                j.source_codec = source_codec;
                                j.duration_secs = duration_secs;
                                j.progress_pct = 99.5;
                                j.cache_chunks_done = None;
                                j.cache_chunks_total = None;
                                j.subtitles_synced = false;
                                j.subtitle_error = Some(error.clone());
                                j.error = Some(error.clone());
                                j.synced_sidecar_digests = updated_sidecar_digests;
                                j.source_mtime_secs = Some(source_mtime_secs);
                                j.verified_source_size = Some(j.source_size);
                                j.verified_source_mtime_secs = Some(source_mtime_secs);
                                j.verified_source_fingerprint = source_fingerprint;
                                j.verified_encoding_signature = Some(encoding_signature);
                                j.verified_output_size = Some(output_size);
                                j.verified_output_mtime_secs = output_mtime_secs;
                                j.verified_output_fingerprint = output_fingerprint;
                                j.verified_output_duration_secs = duration_secs;
                                j.verified_output_codec = output_codec;
                                j.status_detail = "Video published; subtitle sync failed".to_string();
                                if !dropped_sub_codecs.is_empty() {
                                    pending_logs.push((
                                        "WARN",
                                        format!(
                                            "{}: dropped incompatible subtitle codec(s) {:?} for {} container",
                                            j.relative_path, dropped_sub_codecs, cfg.container
                                        ),
                                    ));
                                }
                                pending_logs.push((
                                    "ERROR",
                                    format!(
                                        "Subtitle sync failed {}: {}",
                                        j.relative_path, error
                                    ),
                                ));
                            }
                            JobOutcome::Skipped {
                                reason,
                                source_codec,
                                source_size,
                                source_mtime_secs,
                                duration_secs,
                                copied_subtitles,
                                updated_sidecar_digests,
                            } => {
                                j.status = JobStatus::Skipped;
                                j.failure_kind = None;
                                j.subtitle_retry_pending = false;
                                j.pending_source_replacement = false;
                                j.overwrite_approval = None;
                                j.source_codec = source_codec;
                                j.source_size = source_size;
                                j.source_mtime_secs = Some(source_mtime_secs);
                                j.duration_secs = duration_secs;
                                j.copied_subtitles = copied_subtitles;
                                j.synced_sidecar_digests = updated_sidecar_digests;
                                j.skipped_policy = Some(cfg.already_av1_action.clone());
                                j.skipped_source_size = Some(source_size);
                                j.skipped_source_mtime_secs = Some(source_mtime_secs);
                                j.progress_pct = 100.0;
                                j.cache_chunks_done = None;
                                j.cache_chunks_total = None;
                                j.status_detail = reason.clone();
                                pending_logs.push((
                                    "INFO",
                                    format!("Skipped: {} ({})", j.relative_path, reason),
                                ));
                            }
                            JobOutcome::Failed(err) => {
                                let cache_prog = inspect_task_cache_progress(
                                    &cfg,
                                    Path::new(&j.source_path),
                                    Path::new(&j.output_path),
                                );
                                j.cache_chunks_done = cache_prog.map(|(d, _)| d);
                                j.cache_chunks_total = cache_prog.map(|(_, t)| t);
                                j.status = JobStatus::Failed;
                                j.failure_kind = Some(JobFailureKind::EncodingError);
                                j.subtitle_retry_pending = false;
                                j.overwrite_approval = None;
                                j.error = Some(err.clone());
                                j.status_detail = if let Some((d, t)) = cache_prog {
                                    format!("Failed (cached {}/{} chunks; Retry resumes)", d, t)
                                } else {
                                    "Failed".to_string()
                                };
                                pending_logs.push((
                                    "ERROR",
                                    format!("Failed {}: {}", j.relative_path, err),
                                ));
                            }
                            JobOutcome::Cancelled => {
                                let cache_prog = inspect_task_cache_progress(
                                    &cfg,
                                    Path::new(&j.source_path),
                                    Path::new(&j.output_path),
                                );
                                j.cache_chunks_done = cache_prog.map(|(d, _)| d);
                                j.cache_chunks_total = cache_prog.map(|(_, t)| t);
                                j.status = JobStatus::Cancelled;
                                j.failure_kind = None;
                                j.subtitle_retry_pending = false;
                                j.status_detail = if let Some((d, t)) = cache_prog {
                                    format!(
                                        "Cancelled (cached {}/{} chunks; Retry resumes)",
                                        d, t
                                    )
                                } else {
                                    "Cancelled by user".to_string()
                                };
                                pending_logs.push((
                                    "WARN",
                                    format!("Cancelled: {} ({})", j.relative_path, j.status_detail),
                                ));
                            }
                        }
                    }
                    for (lvl, msg) in pending_logs {
                        push_log_locked(&mut guard, lvl, msg);
                    }
                }

                state.persist_jobs();
                state.emit_state(&app);
                continue;
            }

            tokio::select! {
                _ = state.scan_notify.notified() => {
                    if let Ok(mut guard) = state.inner.lock() {
                        guard.needs_rescan = true;
                    }
                    last_scan = Instant::now() - Duration::from_secs(3600);
                }
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_merge_scan_jobs_preserves_concurrent_remove_and_retry() {
        let j1 = Job {
            id: "j1".into(),
            source_path: r"C:\Orig\ep01.mkv".into(),
            status: JobStatus::Failed,
            status_detail: "Failed".into(),
            error: Some("old error".into()),
            ..Default::default()
        };
        let j2 = Job {
            id: "j2".into(),
            source_path: r"C:\Orig\ep02.mkv".into(),
            status: JobStatus::Completed,
            ..Default::default()
        };

        let pre_scan_ids: HashSet<String> = ["j1".into(), "j2".into()].into_iter().collect();
        let scanned = vec![
            j1.clone(),
            j2.clone(),
            Job {
                id: "j3".into(),
                source_path: r"C:\Orig\ep03.mkv".into(),
                status: JobStatus::Queued,
                ..Default::default()
            },
        ];

        // While scan ran, user retried j1 and removed j2
        let mut j1_retried = j1;
        j1_retried.status = JobStatus::Queued;
        j1_retried.error = None;
        j1_retried.status_detail = "Re-queued by user".into();
        let mut live_jobs = vec![j1_retried];

        merge_scan_jobs(&mut live_jobs, &pre_scan_ids, scanned, None, true);

        assert_eq!(live_jobs.len(), 2);
        let j1_after = live_jobs.iter().find(|j| j.id == "j1").unwrap();
        assert_eq!(j1_after.status, JobStatus::Queued);
        assert!(j1_after.error.is_none());
        assert!(live_jobs.iter().all(|j| j.id != "j2"));
        assert!(live_jobs.iter().any(|j| j.id == "j3"));
    }

    #[test]
    fn test_dispatch_preflight_defers_changed_source_and_stale_config() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("av1_dispatch_pre_{}", nanos));
        let orig = root.join("Orig");
        let out1 = root.join("Out1");
        let out2 = root.join("Out2");
        fs::create_dir_all(&orig).unwrap();

        let ep = orig.join("ep.mkv");
        fs::write(&ep, b"original-10").unwrap();
        let (sz1, mt1) = source_file_stamp(&ep).unwrap();

        let mut cfg = AppConfig::default();
        cfg.source_dir = orig.to_string_lossy().to_string();
        cfg.output_dir = out1.to_string_lossy().to_string();
        cfg.qb_check_mode = "filesystem_only".to_string();
        cfg.stability_secs = 15;

        let job = Job {
            id: "j1".into(),
            source_path: ep.to_string_lossy().to_string(),
            output_path: out1.join("ep.mkv").to_string_lossy().to_string(),
            source_size: sz1,
            source_mtime_secs: Some(mt1),
            scanned_config_revision: 3,
            ..Default::default()
        };

        let mut obs = HashMap::new();
        // 1. Stale config_revision -> NeedsRescan
        let err_rev = prepare_job_dispatch_preflight(&job, &cfg, 4, &mut obs, None).unwrap_err();
        assert!(matches!(err_rev, DispatchDeferReason::NeedsRescan(_)));

        // 2. Output directory changed in config -> NeedsRescan
        let mut cfg_out2 = cfg.clone();
        cfg_out2.output_dir = out2.to_string_lossy().to_string();
        let err_dir =
            prepare_job_dispatch_preflight(&job, &cfg_out2, 3, &mut obs, None).unwrap_err();
        assert!(matches!(err_dir, DispatchDeferReason::NeedsRescan(_)));

        // 3. Container changed -> NeedsRescan
        let mut cfg_mp4 = cfg.clone();
        cfg_mp4.container = "mp4".to_string();
        let err_cnt =
            prepare_job_dispatch_preflight(&job, &cfg_mp4, 3, &mut obs, None).unwrap_err();
        assert!(matches!(err_cnt, DispatchDeferReason::NeedsRescan(_)));

        // 4. First observation with unelapsed stability -> NotReady (never hard-coded true!)
        let err_stab =
            prepare_job_dispatch_preflight(&job, &cfg, 3, &mut obs, None).unwrap_err();
        assert!(matches!(err_stab, DispatchDeferReason::NotReady(_)));

        // Backdate stability so file would be considered stable, then swap file size on disk
        for v in obs.values_mut() {
            v.first_seen_stable = Instant::now() - Duration::from_secs(60);
        }
        fs::write(&ep, b"replaced-different-size").unwrap();
        let err_chg = prepare_job_dispatch_preflight(&job, &cfg, 3, &mut obs, None).unwrap_err();
        assert!(matches!(err_chg, DispatchDeferReason::NotReady(_)));

        let _ = fs::remove_dir_all(&root);
    }
}
