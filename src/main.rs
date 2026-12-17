#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod cache;
mod config;
mod encoder;
mod models;
mod qbittorrent;
mod scanner;
mod secret;
mod worker;

use crate::cache::{
    clear_all_caches as wipe_all_caches, encoding_signature, file_fingerprint,
    inspect_task_cache_progress, remove_task_cache_for_source, source_file_stamp,
};
use crate::config::{
    backup_corrupt_config_if_exists, qb_credential_scope, save_config as persist_config, AppConfig,
};
use crate::encoder::{kill_pid_sync, probe_video, sync_sidecar_subtitles, validate_encoded_output};
use crate::models::{
    AppSnapshot, Job, JobFailureKind, JobStatus, OverwriteApproval, QbConnectionStatus,
};
use crate::qbittorrent::normalize_path;
use crate::worker::{spawn_background_worker, SharedState};
use chrono::Utc;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;
use tauri::{AppHandle, RunEvent, State};

pub fn apply_credential_policy(
    config: &mut AppConfig,
    clear_qb_password: bool,
    existing_pw: &str,
    existing_scope: &str,
    existing_url: &str,
    existing_username: &str,
) -> Result<bool, String> {
    let eff_existing_scope = if existing_scope.is_empty() {
        qb_credential_scope(existing_url, existing_username)
    } else {
        existing_scope.to_string()
    };
    let new_scope = qb_credential_scope(&config.qb_url, &config.qb_username);

    if clear_qb_password {
        config.qb_password.clear();
        config.qb_password_scope.clear();
        return Ok(false);
    }

    if config.qb_password.is_empty() {
        if !existing_pw.is_empty() && !new_scope.is_empty() && new_scope == eff_existing_scope {
            config.qb_password = existing_pw.to_string();
            config.qb_password_scope = eff_existing_scope;
            return Ok(false);
        }
        let dropped = !existing_pw.is_empty();
        config.qb_password.clear();
        config.qb_password_scope.clear();
        return Ok(dropped);
    }

    config.qb_password = crate::secret::protect_secret(&config.qb_password)?;
    config.qb_password_scope = new_scope;
    Ok(false)
}

pub fn apply_retry_job_action(job: &mut Job, cfg: &AppConfig) -> Result<(), String> {
    if matches!(job.status, JobStatus::Encoding | JobStatus::Copying) {
        return Err("Cannot retry a currently running job".to_string());
    }
    match job.failure_kind {
        Some(JobFailureKind::OutputCollision) => {
            return Err(
                "Cannot retry an output path conflict; resolve duplicate source filenames first"
                    .to_string(),
            );
        }
        Some(JobFailureKind::UnverifiedDestination)
        | Some(JobFailureKind::LegacyNeedsAdoption) => {
            return Err(
                "Destination already contains an unverified file; use Adopt to verify it or Replace to overwrite"
                    .to_string(),
            );
        }
        Some(JobFailureKind::SubtitleError) => {
            job.subtitle_retry_pending = true;
            job.status = JobStatus::Queued;
            job.failure_kind = None;
            job.error = None;
            job.overwrite_approval = None;
            job.status_detail = "Re-queued (retrying subtitle sync)".to_string();
            job.fps = None;
            job.speed = None;
            job.eta_secs = None;
            job.started_at = None;
            job.finished_at = None;
            return Ok(());
        }
        _ => {}
    }

    if job.subtitle_error.is_some() {
        job.subtitle_retry_pending = true;
        job.status = JobStatus::Queued;
        job.failure_kind = None;
        job.error = None;
        job.overwrite_approval = None;
        job.status_detail = "Re-queued (retrying subtitle sync)".to_string();
        job.fps = None;
        job.speed = None;
        job.eta_secs = None;
        job.started_at = None;
        job.finished_at = None;
        return Ok(());
    }

    let cache_prog = inspect_task_cache_progress(
        cfg,
        Path::new(&job.source_path),
        Path::new(&job.output_path),
    );
    if !job.pending_source_replacement {
        job.overwrite_approval = None;
    }
    job.subtitle_retry_pending = false;
    job.failure_kind = None;
    job.status = JobStatus::Queued;
    if let Some((done, total)) = cache_prog {
        job.cache_chunks_done = Some(done);
        job.cache_chunks_total = Some(total);
        job.progress_pct = if total > 0 {
            ((done as f64 / total as f64) * 98.0).clamp(0.0, 98.0)
        } else {
            0.0
        };
        job.status_detail = format!("Re-queued (resumes {}/{} chunks)", done, total);
    } else {
        job.cache_chunks_done = None;
        job.cache_chunks_total = None;
        job.progress_pct = 0.0;
        job.status_detail = "Re-queued by user".to_string();
    }
    job.fps = None;
    job.speed = None;
    job.eta_secs = None;
    job.error = None;
    job.started_at = None;
    job.finished_at = None;
    Ok(())
}

pub fn apply_replace_destination_action(job: &mut Job) -> Result<(), String> {
    if matches!(job.status, JobStatus::Encoding | JobStatus::Copying) {
        return Err("Cannot replace a currently running job".to_string());
    }
    if job.failure_kind == Some(JobFailureKind::OutputCollision) {
        return Err(
            "Cannot replace an output path conflict; resolve duplicate source filenames first"
                .to_string(),
        );
    }
    let dst = Path::new(&job.output_path);
    job.overwrite_approval = if let Some((dst_len, dst_mtime)) = source_file_stamp(dst) {
        let dst_fp = file_fingerprint(dst).unwrap_or_default();
        Some(OverwriteApproval {
            target_path: normalize_path(dst),
            expected_size: dst_len,
            expected_mtime_secs: dst_mtime,
            expected_fingerprint: dst_fp,
        })
    } else {
        None
    };
    job.status = JobStatus::Queued;
    job.failure_kind = None;
    job.error = None;
    job.subtitle_error = None;
    job.subtitle_retry_pending = false;
    job.pending_source_replacement = false;
    job.progress_pct = 0.0;
    job.fps = None;
    job.speed = None;
    job.eta_secs = None;
    job.started_at = None;
    job.finished_at = None;
    job.status_detail = "Queued (approved to replace existing destination)".to_string();
    Ok(())
}

#[tauri::command]
fn get_snapshot(state: State<'_, SharedState>) -> AppSnapshot {
    state.snapshot()
}

#[tauri::command]
fn set_enabled(
    enabled: bool,
    state: State<'_, SharedState>,
    app: AppHandle,
) -> Result<AppSnapshot, String> {
    let updated_cfg = {
        let mut guard = state.inner.lock().unwrap();
        if enabled {
            if guard.config_writes_suspended {
                return Err(
                    "Configuration load failed; repair config.json or click Reset Defaults before enabling."
                        .to_string(),
                );
            }
            guard.config.validate_directories()?;
        }
        if guard.config_writes_suspended {
            guard.config.enabled = false;
            return Err("Config writes are suspended while config.json is malformed".to_string());
        }
        guard.config.enabled = enabled;
        guard.config.clone()
    };
    persist_config(&updated_cfg)?;
    state.push_log(
        "INFO",
        if enabled {
            "Automatic compression ENABLED".to_string()
        } else {
            "Automatic compression DISABLED (active job, if any, will finish unless cancelled)"
                .to_string()
        },
    );
    if enabled {
        state.scan_notify.notify_one();
    }
    state.emit_state(&app);
    Ok(state.snapshot())
}

#[tauri::command]
fn save_config(
    mut config: AppConfig,
    clear_qb_password: Option<bool>,
    state: State<'_, SharedState>,
    app: AppHandle,
) -> Result<AppSnapshot, String> {
    config.normalize();
    config.validate_directories()?;
    let (existing_pw, existing_scope, existing_url, existing_user) = {
        let guard = state.inner.lock().unwrap();
        if guard.config_writes_suspended {
            return Err(
                "Configuration writes are suspended due to malformed config.json; click Reset Defaults (which backs up the original) or fix the file manually."
                    .to_string(),
            );
        }
        (
            guard.config.qb_password.clone(),
            guard.config.qb_password_scope.clone(),
            guard.config.qb_url.clone(),
            guard.config.qb_username.clone(),
        )
    };
    let cleared_for_scope = apply_credential_policy(
        &mut config,
        clear_qb_password.unwrap_or(false),
        &existing_pw,
        &existing_scope,
        &existing_url,
        &existing_user,
    )?;

    persist_config(&config)?;
    if !existing_pw.is_empty() && config.qb_password != existing_pw {
        crate::secret::delete_secret(&existing_pw);
    }
    {
        let mut guard = state.inner.lock().unwrap();
        guard.config = config;
        guard.config_load_error = None;
        guard.config_revision += 1;
        guard.queue_revision += 1;
        guard.needs_rescan = true;
    }
    if cleared_for_scope {
        state.push_log(
            "WARN",
            "qBittorrent URL or username changed: cleared previous saved password",
        );
    }
    state.push_log("INFO", "Configuration saved");
    state.scan_notify.notify_one();
    state.emit_state(&app);
    Ok(state.snapshot())
}

#[tauri::command]
fn reset_config(state: State<'_, SharedState>, app: AppHandle) -> Result<AppSnapshot, String> {
    let (was_suspended, existing_pw) = {
        let guard = state.inner.lock().unwrap();
        (guard.config_writes_suspended, guard.config.qb_password.clone())
    };
    if was_suspended {
        if let Some(bak) = backup_corrupt_config_if_exists()? {
            state.push_log(
                "WARN",
                format!("Backed up previous config file to {:?}", bak),
            );
        }
    }
    let mut cfg = AppConfig::default();
    cfg.normalize();
    persist_config(&cfg)?;
    if !existing_pw.is_empty() {
        crate::secret::delete_secret(&existing_pw);
    }
    {
        let mut guard = state.inner.lock().unwrap();
        guard.config = cfg;
        guard.config_writes_suspended = false;
        guard.config_load_error = None;
        guard.config_revision += 1;
        guard.queue_revision += 1;
        guard.needs_rescan = true;
    }
    state.push_log("INFO", "Configuration reset to defaults");
    state.scan_notify.notify_one();
    state.emit_state(&app);
    Ok(state.snapshot())
}

#[tauri::command]
fn trigger_scan(state: State<'_, SharedState>) -> Result<(), String> {
    state.push_log("INFO", "Manual scan requested");
    state.scan_notify.notify_one();
    Ok(())
}

#[tauri::command]
async fn test_qbittorrent(
    mut config: AppConfig,
    clear_qb_password: Option<bool>,
    state: State<'_, SharedState>,
) -> Result<QbConnectionStatus, String> {
    config.normalize();
    if clear_qb_password.unwrap_or(false) {
        config.qb_password.clear();
        config.qb_password_scope.clear();
    } else if config.qb_password.is_empty() {
        let (existing_pw, existing_scope, existing_url, existing_user) = {
            let guard = state.inner.lock().unwrap();
            (
                guard.config.qb_password.clone(),
                guard.config.qb_password_scope.clone(),
                guard.config.qb_url.clone(),
                guard.config.qb_username.clone(),
            )
        };
        let eff_existing_scope = if existing_scope.is_empty() {
            qb_credential_scope(&existing_url, &existing_user)
        } else {
            existing_scope
        };
        let new_scope = qb_credential_scope(&config.qb_url, &config.qb_username);
        if !existing_pw.is_empty() && !new_scope.is_empty() && new_scope == eff_existing_scope {
            config.qb_password = existing_pw;
        }
    }
    Ok(state.qb_client.test_connection(&config).await)
}

#[tauri::command]
fn cancel_active_job(state: State<'_, SharedState>) -> Result<(), String> {
    let flag_opt = {
        let guard = state.inner.lock().unwrap();
        guard.cancel_flag.clone()
    };
    if let Some(flag) = flag_opt {
        flag.store(true, Ordering::Relaxed);
        if let Ok(mut pid_guard) = state.active_pid.lock() {
            if let Some(pid) = pid_guard.take() {
                kill_pid_sync(pid);
            }
        }
        Ok(())
    } else {
        Err("No active job to cancel".to_string())
    }
}

#[tauri::command]
fn retry_job(
    job_id: String,
    state: State<'_, SharedState>,
    app: AppHandle,
) -> Result<(), String> {
    {
        let mut guard = state.inner.lock().unwrap();
        let cfg = guard.config.clone();
        let Some(job) = guard.jobs.iter_mut().find(|j| j.id == job_id) else {
            return Err("Job not found".to_string());
        };
        apply_retry_job_action(job, &cfg)?;
        guard.queue_revision += 1;
    }
    state.persist_jobs();
    state.scan_notify.notify_one();
    state.emit_state(&app);
    Ok(())
}

#[tauri::command]
async fn adopt_existing_output(
    job_id: String,
    state: State<'_, SharedState>,
    app: AppHandle,
) -> Result<(), String> {
    let (src_path, dst_path, cfg, mut digests) = {
        let guard = state.inner.lock().unwrap();
        let Some(job) = guard.jobs.iter().find(|j| j.id == job_id) else {
            return Err("Job not found".to_string());
        };
        if matches!(job.status, JobStatus::Encoding | JobStatus::Copying) {
            return Err("Cannot adopt an actively running job".to_string());
        }
        if job.failure_kind == Some(JobFailureKind::OutputCollision) {
            return Err("Cannot adopt a conflicting output path".to_string());
        }
        (
            PathBuf::from(&job.source_path),
            PathBuf::from(&job.output_path),
            guard.config.clone(),
            job.synced_sidecar_digests.clone(),
        )
    };

    let (src_size, src_mtime) =
        source_file_stamp(&src_path).ok_or_else(|| "Source file missing".to_string())?;
    let src_fp = file_fingerprint(&src_path);
    let (dst_size, dst_mtime) =
        source_file_stamp(&dst_path).ok_or_else(|| "Destination file missing".to_string())?;
    let dst_fp = file_fingerprint(&dst_path);

    let src_probe = probe_video(&cfg.ffprobe_path, &src_path).await?;
    let out_probe =
        validate_encoded_output(&cfg.ffprobe_path, &src_path, &src_probe, &dst_path, true).await?;

    let has_retained_subs = !out_probe.sub_codecs.is_empty();
    let (copied_subs, sub_err) = match sync_sidecar_subtitles(
        &src_path,
        &dst_path,
        has_retained_subs,
        &cfg,
        &mut digests,
    ) {
        Ok(n) => (n, None),
        Err(e) => (0, Some(e)),
    };

    let sig = encoding_signature(&cfg);
    let measured_dur = out_probe.video_duration_secs.or(out_probe.duration_secs);
    {
        let mut guard = state.inner.lock().unwrap();
        let Some(job) = guard.jobs.iter_mut().find(|j| j.id == job_id) else {
            return Err("Job disappeared".to_string());
        };
        if source_file_stamp(&dst_path) != Some((dst_size, dst_mtime)) {
            return Err("Destination file changed during adoption".to_string());
        }
        job.source_size = src_size;
        job.source_mtime_secs = Some(src_mtime);
        job.verified_source_size = Some(src_size);
        job.verified_source_mtime_secs = Some(src_mtime);
        job.verified_source_fingerprint = src_fp;
        job.verified_encoding_signature = Some(sig);
        job.verified_output_size = Some(dst_size);
        job.verified_output_mtime_secs = Some(dst_mtime);
        job.verified_output_fingerprint = dst_fp;
        job.verified_output_duration_secs = measured_dur;
        job.verified_output_codec = out_probe.video_codec.clone();
        job.output_size = Some(dst_size);
        job.duration_secs = measured_dur;
        job.source_codec = src_probe.video_codec.clone();
        job.synced_sidecar_digests = digests;
        job.overwrite_approval = None;
        job.pending_source_replacement = false;
        job.subtitle_retry_pending = false;
        job.copied_subtitles += copied_subs;
        if let Some(err) = sub_err {
            job.status = JobStatus::Failed;
            job.failure_kind = Some(JobFailureKind::SubtitleError);
            job.subtitle_error = Some(err.clone());
            job.error = Some(err);
            job.status_detail = "Output adopted; subtitle sync failed".to_string();
        } else {
            job.status = JobStatus::Completed;
            job.failure_kind = None;
            job.subtitle_error = None;
            job.error = None;
            job.progress_pct = 100.0;
            job.eta_secs = Some(0);
            job.subtitles_synced = job.copied_subtitles > 0;
            job.finished_at = Some(Utc::now().to_rfc3339());
            job.status_detail = "Output verified & adopted".to_string();
        }
        remove_task_cache_for_source(&src_path, &dst_path);
        guard.queue_revision += 1;
    }
    state.push_log(
        "INFO",
        format!("Adopted verified output at {}", dst_path.display()),
    );
    state.persist_jobs();
    state.emit_state(&app);
    Ok(())
}

#[tauri::command]
fn replace_destination_job(
    job_id: String,
    state: State<'_, SharedState>,
    app: AppHandle,
) -> Result<(), String> {
    {
        let mut guard = state.inner.lock().unwrap();
        let Some(job) = guard.jobs.iter_mut().find(|j| j.id == job_id) else {
            return Err("Job not found".to_string());
        };
        apply_replace_destination_action(job)?;
        guard.queue_revision += 1;
    }
    state.persist_jobs();
    state.scan_notify.notify_one();
    state.emit_state(&app);
    Ok(())
}

#[tauri::command]
fn clear_job_cache(
    job_id: String,
    state: State<'_, SharedState>,
    app: AppHandle,
) -> Result<(), String> {
    let rel_path: String;
    {
        let mut guard = state.inner.lock().unwrap();
        if guard.active_job_id.as_deref() == Some(job_id.as_str()) {
            return Err("Cannot clear cache of the currently active job".to_string());
        }
        let Some(job) = guard.jobs.iter_mut().find(|j| j.id == job_id) else {
            return Err("Job not found".to_string());
        };
        remove_task_cache_for_source(Path::new(&job.source_path), Path::new(&job.output_path));
        job.cache_chunks_done = None;
        job.cache_chunks_total = None;
        job.progress_pct = 0.0;
        job.status_detail = "Cache cleared".to_string();
        rel_path = job.relative_path.clone();
        guard.queue_revision += 1;
    }
    state.push_log("INFO", format!("Cleared chunk cache for {}", rel_path));
    state.persist_jobs();
    state.emit_state(&app);
    Ok(())
}

#[tauri::command]
fn clear_all_caches(state: State<'_, SharedState>, app: AppHandle) -> Result<(), String> {
    let (output_dir, has_active, is_scanning) = {
        let guard = state.inner.lock().unwrap();
        guard.config.validate_directories()?;
        (
            guard.config.output_dir.clone(),
            guard.active_job_id.is_some(),
            guard.is_scanning,
        )
    };
    if has_active || is_scanning {
        return Err(
            "Wait for active scanning or encoding to finish before clearing all caches".to_string(),
        );
    }
    let removed = wipe_all_caches(&output_dir, None);
    {
        let mut guard = state.inner.lock().unwrap();
        for job in &mut guard.jobs {
            job.cache_chunks_done = None;
            job.cache_chunks_total = None;
            if !matches!(job.status, JobStatus::Completed | JobStatus::Skipped) {
                job.progress_pct = 0.0;
            }
        }
        guard.queue_revision += 1;
    }
    state.push_log("INFO", format!("Removed {} task cache folder(s)", removed));
    state.persist_jobs();
    state.emit_state(&app);
    Ok(())
}

#[tauri::command]
fn remove_job(
    job_id: String,
    state: State<'_, SharedState>,
    app: AppHandle,
) -> Result<(), String> {
    {
        let mut guard = state.inner.lock().unwrap();
        if guard.active_job_id.as_deref() == Some(job_id.as_str()) {
            return Err("Cannot remove the currently active job".to_string());
        }
        guard.jobs.retain(|j| j.id != job_id);
        guard.queue_revision += 1;
    }
    state.persist_jobs();
    state.emit_state(&app);
    Ok(())
}

#[tauri::command]
fn clear_finished_jobs(state: State<'_, SharedState>, app: AppHandle) -> Result<(), String> {
    {
        let mut guard = state.inner.lock().unwrap();
        guard.jobs.retain(|j| {
            !matches!(
                j.status,
                JobStatus::Completed | JobStatus::Skipped | JobStatus::Failed | JobStatus::Cancelled
            )
        });
        guard.queue_revision += 1;
    }
    state.persist_jobs();
    state.emit_state(&app);
    Ok(())
}

#[tauri::command]
fn clear_logs(state: State<'_, SharedState>, app: AppHandle) -> Result<(), String> {
    {
        let mut guard = state.inner.lock().unwrap();
        guard.logs.clear();
    }
    state.emit_state(&app);
    Ok(())
}

#[tauri::command]
fn open_path_in_explorer(path: String) -> Result<(), String> {
    let p = PathBuf::from(&path);
    let target = if p.is_file() {
        p.parent().map(|d| d.to_path_buf()).unwrap_or(p)
    } else if p.exists() {
        p
    } else {
        p.parent()
            .filter(|d| d.exists())
            .map(|d| d.to_path_buf())
            .ok_or_else(|| format!("Path does not exist: {}", path))?
    };

    #[cfg(windows)]
    {
        Command::new("explorer.exe")
            .arg(target)
            .spawn()
            .map_err(|e| format!("Failed opening Explorer: {}", e))?;
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(target)
            .spawn()
            .map_err(|e| format!("Failed opening Finder: {}", e))?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("xdg-open")
            .arg(target)
            .spawn()
            .map_err(|e| format!("Failed opening file manager: {}", e))?;
    }
    Ok(())
}

fn main() {
    let shared_state = SharedState::new();
    let worker_state = shared_state.clone();
    let exit_state = shared_state.clone();

    let app = tauri::Builder::default()
        .manage(shared_state)
        .setup(move |app| {
            spawn_background_worker(worker_state, app.handle().clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_snapshot,
            set_enabled,
            save_config,
            reset_config,
            trigger_scan,
            test_qbittorrent,
            cancel_active_job,
            retry_job,
            adopt_existing_output,
            replace_destination_job,
            clear_job_cache,
            clear_all_caches,
            remove_job,
            clear_finished_jobs,
            clear_logs,
            open_path_in_explorer,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Tauri application");

    app.run(move |_app_handle, event| {
        if let RunEvent::Exit = event {
            exit_state.shutdown_flag.store(true, Ordering::Relaxed);
            if let Ok(guard) = exit_state.inner.lock() {
                if let Some(flag) = &guard.cancel_flag {
                    flag.store(true, Ordering::Relaxed);
                }
            }
            if let Ok(mut pid_guard) = exit_state.active_pid.lock() {
                if let Some(pid) = pid_guard.take() {
                    kill_pid_sync(pid);
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn test_credential_scoping_and_retry_replace_rules() {
        let protected = crate::secret::protect_secret("my-secret").unwrap();
        let orig_url = "http://127.0.0.1:8080";
        let orig_user = "admin";
        let orig_scope = qb_credential_scope(orig_url, orig_user);

        // 1. Same URL + username keeps password when input is blank
        let mut same_cfg = AppConfig::default();
        same_cfg.qb_url = "http://127.0.0.1:8080/".into();
        same_cfg.qb_username = "admin".into();
        same_cfg.qb_password.clear();
        same_cfg.normalize();
        let dropped = apply_credential_policy(
            &mut same_cfg,
            false,
            &protected,
            &orig_scope,
            orig_url,
            orig_user,
        )
        .unwrap();
        assert!(!dropped);
        assert_eq!(same_cfg.qb_password, protected);

        // 2. Changed server URL drops saved password
        let mut host_changed = AppConfig::default();
        host_changed.qb_url = "http://192.168.1.99:8080".into();
        host_changed.qb_username = "admin".into();
        host_changed.qb_password.clear();
        host_changed.normalize();
        let dropped2 = apply_credential_policy(
            &mut host_changed,
            false,
            &protected,
            &orig_scope,
            orig_url,
            orig_user,
        )
        .unwrap();
        assert!(dropped2);
        assert!(host_changed.qb_password.is_empty());

        // 3. clear_qb_password clears even when host matches (for Test Connection too)
        let mut cleared_cfg = same_cfg.clone();
        cleared_cfg.qb_password.clear();
        apply_credential_policy(
            &mut cleared_cfg,
            true,
            &protected,
            &orig_scope,
            orig_url,
            orig_user,
        )
        .unwrap();
        assert!(cleared_cfg.qb_password.is_empty());

        // 4. Retry refuses OutputCollision and UnverifiedDestination
        let cfg = AppConfig::default();
        let mut col_job = Job {
            status: JobStatus::Failed,
            failure_kind: Some(JobFailureKind::OutputCollision),
            ..Default::default()
        };
        assert!(apply_retry_job_action(&mut col_job, &cfg).is_err());

        let mut unv_job = Job {
            status: JobStatus::Failed,
            failure_kind: Some(JobFailureKind::UnverifiedDestination),
            ..Default::default()
        };
        assert!(apply_retry_job_action(&mut unv_job, &cfg).is_err());

        // 5. Replace binds exact destination fingerprint
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("av1_main_test_{}", nanos));
        fs::create_dir_all(&tmp).unwrap();
        let dst = tmp.join("existing.mkv");
        fs::write(&dst, b"old-content").unwrap();
        unv_job.output_path = dst.to_string_lossy().to_string();
        apply_replace_destination_action(&mut unv_job).unwrap();
        assert_eq!(unv_job.status, JobStatus::Queued);
        let app = unv_job.overwrite_approval.unwrap();
        assert_eq!(app.expected_size, 11);

        crate::secret::delete_secret(&protected);
        let _ = fs::remove_dir_all(&tmp);
    }
}
