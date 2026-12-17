use crate::cache::{
    file_fingerprint, inspect_task_cache_progress, is_cache_dir_name, source_file_stamp,
};
use crate::config::{canonical_normalized_path, to_extended_win_path, AppConfig};
use crate::encoder::{
    find_matching_sidecar_subtitles, probe_video, sidecar_needs_copy, sync_sidecar_subtitles,
};
use crate::models::{Job, JobFailureKind, JobStatus, OverwriteApproval};
use crate::qbittorrent::{is_file_completed, normalize_path, normalize_path_str, QbSnapshot};
use chrono::Utc;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use uuid::Uuid;
use walkdir::WalkDir;

#[derive(Debug, Clone)]
pub struct FileObservation {
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub first_seen_stable: Instant,
}

#[derive(Debug, Default)]
pub struct ScanReport {
    pub discovered_videos: usize,
    pub new_jobs: usize,
    pub promoted_jobs: usize,
    pub already_compressed: usize,
    pub synced_sidecar_subs: usize,
    pub messages: Vec<String>,
}

pub fn compute_mirrored_output_path(
    source_root: &Path,
    output_root: &Path,
    source_file: &Path,
    target_container: &str,
) -> Option<(String, PathBuf)> {
    let rel = source_file.strip_prefix(source_root).ok()?;
    let rel_str = rel.to_string_lossy().to_string();
    let mut dst = output_root.join(rel);
    dst.set_extension(target_container);
    Some((rel_str, dst))
}

pub fn is_temp_or_incomplete_name(path: &Path) -> bool {
    let name_lower = path
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if name_lower.ends_with(".!qb")
        || name_lower.ends_with(".part")
        || name_lower.ends_with(".crdownload")
        || name_lower.ends_with(".tmp")
        || name_lower.contains(".av1.tmp.")
    {
        return true;
    }
    const SIBLING_MARKERS: &[&str] = &[".!qB", ".!qb", ".part", ".crdownload", ".tmp"];
    for suffix in SIBLING_MARKERS {
        let mut sibling = path.as_os_str().to_os_string();
        sibling.push(suffix);
        if to_extended_win_path(Path::new(&sibling)).exists() {
            return true;
        }
    }
    false
}

fn is_video_file(path: &Path, video_extensions: &[String]) -> bool {
    if !to_extended_win_path(path).is_file() || is_temp_or_incomplete_name(path) {
        return false;
    }
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    video_extensions.iter().any(|allowed| allowed == &ext)
}

pub fn file_is_readable_unlocked(path: &Path) -> bool {
    let ext = to_extended_win_path(path);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&ext)
            .is_ok()
    }
    #[cfg(not(windows))]
    {
        fs::File::open(&ext).is_ok()
    }
}

pub fn update_stability(
    path: &Path,
    size: u64,
    modified: Option<SystemTime>,
    stability_secs: u64,
    observations: &mut HashMap<String, FileObservation>,
) -> bool {
    let key = normalize_path(path);
    let now = Instant::now();
    match observations.get_mut(&key) {
        Some(obs) if obs.size == size && obs.modified == modified => {
            now.duration_since(obs.first_seen_stable) >= Duration::from_secs(stability_secs)
        }
        _ => {
            observations.insert(
                key,
                FileObservation {
                    size,
                    modified,
                    first_seen_stable: now,
                },
            );
            false
        }
    }
}

pub fn evaluate_readiness(
    path: &Path,
    size: u64,
    stable: bool,
    cfg: &AppConfig,
    qb: Option<&QbSnapshot>,
) -> (bool, String) {
    if size == 0 {
        return (false, "File is 0 bytes".to_string());
    }
    if is_temp_or_incomplete_name(path) {
        return (false, "Incomplete download marker present".to_string());
    }
    if !file_is_readable_unlocked(path) {
        return (false, "File is locked by another process".to_string());
    }

    let key = normalize_path(path);
    match cfg.qb_check_mode.as_str() {
        "filesystem_only" => {
            if stable {
                (true, "Ready (filesystem stable)".to_string())
            } else {
                (
                    false,
                    format!("Waiting {}s for file size stability", cfg.stability_secs),
                )
            }
        }
        "qbittorrent_only" => match qb {
            Some(snap) if snap.reachable => match snap.files.get(&key) {
                Some(f) if is_file_completed(f) => {
                    if stable {
                        (
                            true,
                            format!("Ready (qBittorrent 100%, {})", f.torrent_state),
                        )
                    } else {
                        (false, "qBittorrent 100%; confirming stability".to_string())
                    }
                }
                Some(f) => (
                    false,
                    format!(
                        "Downloading in qBittorrent ({:.1}%, {})",
                        f.progress * 100.0,
                        f.torrent_state
                    ),
                ),
                None => (
                    false,
                    "Not tracked as a completed torrent in qBittorrent".to_string(),
                ),
            },
            _ => (
                false,
                "Waiting for qBittorrent WebUI connection (strict mode)".to_string(),
            ),
        },
        _ => {
            // "hybrid"
            match qb {
                Some(snap) if snap.reachable => match snap.files.get(&key) {
                    Some(f) if is_file_completed(f) => {
                        if stable {
                            (
                                true,
                                format!("Ready (qBittorrent 100%, {})", f.torrent_state),
                            )
                        } else {
                            (false, "qBittorrent 100%; confirming stability".to_string())
                        }
                    }
                    Some(f) => (
                        false,
                        format!(
                            "Downloading in qBittorrent ({:.1}%, {})",
                            f.progress * 100.0,
                            f.torrent_state
                        ),
                    ),
                    None => {
                        if snap.is_path_affected_by_incomplete(&key) {
                            (
                                false,
                                "qBittorrent file list incomplete; deferring untracked file"
                                    .to_string(),
                            )
                        } else if stable {
                            (
                                true,
                                "Ready (not in active qBittorrent list; file stable)".to_string(),
                            )
                        } else {
                            (
                                false,
                                format!("Waiting {}s for file size stability", cfg.stability_secs),
                            )
                        }
                    }
                },
                _ => {
                    if cfg.allow_encode_when_qb_offline {
                        if stable {
                            (
                                true,
                                "Ready (qBittorrent offline; filesystem stable)".to_string(),
                            )
                        } else {
                            (
                                false,
                                format!(
                                    "qBittorrent offline; waiting {}s for stability",
                                    cfg.stability_secs
                                ),
                            )
                        }
                    } else {
                        (false, "Waiting for qBittorrent WebUI connection".to_string())
                    }
                }
            }
        }
    }
}

pub async fn scan_library(
    cfg: &AppConfig,
    jobs: &mut Vec<Job>,
    observations: &mut HashMap<String, FileObservation>,
    qb: Option<&QbSnapshot>,
    allow_disk_writes: bool,
    config_revision: u64,
) -> ScanReport {
    let mut report = ScanReport::default();
    if let Err(err) = cfg.validate_directories() {
        report.messages.push(err);
        return report;
    }

    let src_root = PathBuf::from(&cfg.source_dir);
    let dst_root = PathBuf::from(&cfg.output_dir);

    if !to_extended_win_path(&src_root).exists() {
        report
            .messages
            .push(format!("Source directory not found: {}", cfg.source_dir));
        return report;
    }

    let sep = if cfg!(windows) { '\\' } else { '/' };
    let dst_canon_norm = canonical_normalized_path(&dst_root);
    let dst_canon_prefix = if dst_canon_norm.ends_with(sep) {
        dst_canon_norm.clone()
    } else {
        format!("{}{}", dst_canon_norm, sep)
    };

    let mut seen_sources = HashSet::new();
    let mut candidates = Vec::new();
    for entry in WalkDir::new(&src_root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            let p = e.path();
            if e.file_type().is_dir()
                && e.file_name()
                    .to_str()
                    .map(is_cache_dir_name)
                    .unwrap_or(false)
            {
                return false;
            }
            if !dst_canon_norm.is_empty() {
                let p_norm = canonical_normalized_path(p);
                if p_norm == dst_canon_norm || p_norm.starts_with(&dst_canon_prefix) {
                    return false;
                }
            }
            true
        })
        .flatten()
    {
        let path = entry.path();
        if is_video_file(path, &cfg.video_extensions) {
            candidates.push(path.to_path_buf());
        }
    }
    candidates.sort();
    report.discovered_videos = candidates.len();

    let mut planned: Vec<(PathBuf, String, PathBuf, String, String)> =
        Vec::with_capacity(candidates.len());
    let mut dst_counts: HashMap<String, usize> = HashMap::new();
    for src_path in candidates {
        let Some((rel_path, dst_path)) =
            compute_mirrored_output_path(&src_root, &dst_root, &src_path, &cfg.container)
        else {
            continue;
        };
        let norm_src = normalize_path(&src_path);
        let norm_dst = normalize_path(&dst_path);
        seen_sources.insert(norm_src.clone());
        *dst_counts.entry(norm_dst.clone()).or_insert(0) += 1;
        planned.push((src_path, rel_path, dst_path, norm_src, norm_dst));
    }

    let colliding_outputs: HashSet<String> = dst_counts
        .into_iter()
        .filter(|(_, count)| *count > 1)
        .map(|(k, _)| k)
        .collect();

    let mut idx_by_source: HashMap<String, usize> = jobs
        .iter()
        .enumerate()
        .map(|(i, j)| (normalize_path_str(&j.source_path), i))
        .collect();

    for (src_path, rel_path, dst_path, norm_src, norm_dst) in planned {
        let Some((size, src_mtime)) = source_file_stamp(&src_path) else {
            continue;
        };

        if colliding_outputs.contains(&norm_dst) {
            let err_msg = format!(
                "Output path conflict: multiple source files map to {}",
                dst_path.display()
            );
            if let Some(&idx) = idx_by_source.get(&norm_src) {
                let job = &mut jobs[idx];
                if !matches!(job.status, JobStatus::Encoding | JobStatus::Copying) {
                    job.output_path = dst_path.to_string_lossy().to_string();
                    job.relative_path = rel_path;
                    job.source_size = size;
                    job.source_mtime_secs = Some(src_mtime);
                    job.scanned_config_revision = config_revision;
                    job.status = JobStatus::Failed;
                    job.failure_kind = Some(JobFailureKind::OutputCollision);
                    job.status_detail = "Output path conflict".to_string();
                    job.error = Some(err_msg);
                    job.overwrite_approval = None;
                    job.pending_source_replacement = false;
                    job.subtitle_retry_pending = false;
                }
            } else {
                let new_idx = jobs.len();
                jobs.push(Job {
                    id: Uuid::new_v4().to_string(),
                    source_path: src_path.to_string_lossy().to_string(),
                    relative_path: rel_path,
                    output_path: dst_path.to_string_lossy().to_string(),
                    status: JobStatus::Failed,
                    failure_kind: Some(JobFailureKind::OutputCollision),
                    status_detail: "Output path conflict".to_string(),
                    source_size: size,
                    source_mtime_secs: Some(src_mtime),
                    scanned_config_revision: config_revision,
                    error: Some(err_msg),
                    created_at: Utc::now().to_rfc3339(),
                    ..Default::default()
                });
                idx_by_source.insert(norm_src, new_idx);
            }
            continue;
        }

        let ext_dst_path = to_extended_win_path(&dst_path);
        let dst_file_stamp = if fs::metadata(&ext_dst_path)
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            source_file_stamp(&dst_path)
        } else {
            None
        };

        if let Some((dst_len, dst_mtime)) = dst_file_stamp {
            let dst_fp = file_fingerprint(&dst_path);

            if let Some(&idx) = idx_by_source.get(&norm_src) {
                let job = &mut jobs[idx];
                if matches!(job.status, JobStatus::Encoding | JobStatus::Copying) {
                    continue;
                }
                job.output_path = dst_path.to_string_lossy().to_string();
                job.relative_path = rel_path.clone();
                job.scanned_config_revision = config_revision;

                let dst_matches_verified = job.verified_output_size == Some(dst_len)
                    && job.verified_output_mtime_secs == Some(dst_mtime)
                    && job
                        .verified_output_fingerprint
                        .as_ref()
                        .map(|exp| dst_fp.as_deref() == Some(exp.as_str()))
                        .unwrap_or(true);

                let src_matches_verified = job.verified_source_size == Some(size)
                    && job.verified_source_mtime_secs == Some(src_mtime)
                    && job
                        .verified_source_fingerprint
                        .as_ref()
                        .map(|exp| file_fingerprint(&src_path).as_deref() == Some(exp.as_str()))
                        .unwrap_or(true);

                if job.subtitle_retry_pending && dst_matches_verified && src_matches_verified {
                    job.status = JobStatus::Queued;
                    job.failure_kind = None;
                    job.error = None;
                    job.overwrite_approval = None;
                    job.status_detail = "Queued (retrying subtitle sync)".to_string();
                    continue;
                }

                if dst_matches_verified && src_matches_verified {
                    job.source_size = size;
                    job.source_mtime_secs = Some(src_mtime);
                    job.pending_source_replacement = false;
                    job.overwrite_approval = None;
                    if let Some(sub_err) = job.subtitle_error.clone() {
                        job.status = JobStatus::Failed;
                        job.failure_kind = Some(JobFailureKind::SubtitleError);
                        job.status_detail = "Video published; subtitle sync failed".to_string();
                        job.error = Some(sub_err);
                        continue;
                    }
                    if job.status == JobStatus::Completed {
                        report.already_compressed += 1;
                        if allow_disk_writes && cfg.sidecar_subtitle_mode != "never" {
                            let sidecars = find_matching_sidecar_subtitles(
                                &src_path,
                                &cfg.video_extensions,
                            );
                            let any_missing = dst_path.parent().map_or(false, |dst_dir| {
                                sidecars.iter().any(|s| {
                                    s.file_name()
                                        .map(|f| sidecar_needs_copy(s, &dst_dir.join(f)))
                                        .unwrap_or(false)
                                })
                            });
                            if any_missing {
                                let has_retained =
                                    match probe_video(&cfg.ffprobe_path, &dst_path).await {
                                        Ok(info) => !info.sub_codecs.is_empty(),
                                        Err(_) => true,
                                    };
                                match sync_sidecar_subtitles(
                                    &src_path,
                                    &dst_path,
                                    has_retained,
                                    cfg,
                                    &mut job.synced_sidecar_digests,
                                ) {
                                    Ok(copied) if copied > 0 => {
                                        report.synced_sidecar_subs += copied;
                                        job.copied_subtitles += copied;
                                        job.subtitles_synced = true;
                                        report.messages.push(format!(
                                            "Copied {} missing sidecar subtitle(s) for {}",
                                            copied, rel_path
                                        ));
                                    }
                                    Ok(_) => {}
                                    Err(err) => {
                                        job.status = JobStatus::Failed;
                                        job.failure_kind = Some(JobFailureKind::SubtitleError);
                                        job.status_detail = "Subtitle sync failed".to_string();
                                        job.subtitle_error = Some(err.clone());
                                        job.error = Some(err.clone());
                                        report.messages.push(format!(
                                            "Subtitle sync failed for {}: {}",
                                            rel_path, err
                                        ));
                                    }
                                }
                            }
                        }
                        continue;
                    }
                }

                if dst_matches_verified
                    && job.verified_source_size.is_some()
                    && !src_matches_verified
                {
                    let modified = fs::metadata(to_extended_win_path(&src_path))
                        .ok()
                        .and_then(|m| m.modified().ok());
                    let stable = update_stability(
                        &src_path,
                        size,
                        modified,
                        cfg.stability_secs,
                        observations,
                    );
                    let (ready, detail) = evaluate_readiness(&src_path, size, stable, cfg, qb);
                    let cache_prog = inspect_task_cache_progress(cfg, &src_path, &dst_path);
                    job.source_size = size;
                    job.source_mtime_secs = Some(src_mtime);
                    job.pending_source_replacement = true;
                    job.subtitle_retry_pending = false;
                    job.subtitle_error = None;
                    job.failure_kind = None;
                    job.error = None;
                    job.overwrite_approval = Some(OverwriteApproval {
                        target_path: norm_dst.clone(),
                        expected_size: dst_len,
                        expected_mtime_secs: dst_mtime,
                        expected_fingerprint: dst_fp.clone().unwrap_or_default(),
                    });
                    job.status = if ready {
                        report.promoted_jobs += 1;
                        JobStatus::Queued
                    } else {
                        JobStatus::WaitingDownload
                    };
                    job.status_detail = if let Some((done, total)) = cache_prog {
                        format!("{} (source changed; cached {}/{} chunks)", detail, done, total)
                    } else {
                        format!("{} (source changed)", detail)
                    };
                    job.progress_pct = 0.0;
                    job.started_at = None;
                    job.finished_at = None;
                    job.cache_chunks_done = cache_prog.map(|(d, _)| d);
                    job.cache_chunks_total = cache_prog.map(|(_, t)| t);
                    continue;
                }

                if let Some(ref app) = job.overwrite_approval.clone() {
                    let app_valid = app.target_path == norm_dst
                        && app.expected_size == dst_len
                        && app.expected_mtime_secs == dst_mtime
                        && dst_fp.as_deref() == Some(app.expected_fingerprint.as_str());
                    if app_valid && !matches!(job.status, JobStatus::Failed | JobStatus::Cancelled)
                    {
                        let modified = fs::metadata(to_extended_win_path(&src_path))
                            .ok()
                            .and_then(|m| m.modified().ok());
                        let stable = update_stability(
                            &src_path,
                            size,
                            modified,
                            cfg.stability_secs,
                            observations,
                        );
                        let (ready, detail) =
                            evaluate_readiness(&src_path, size, stable, cfg, qb);
                        let cache_prog = inspect_task_cache_progress(cfg, &src_path, &dst_path);
                        job.source_size = size;
                        job.source_mtime_secs = Some(src_mtime);
                        job.cache_chunks_done = cache_prog.map(|(d, _)| d);
                        job.cache_chunks_total = cache_prog.map(|(_, t)| t);
                        if ready {
                            if job.status != JobStatus::Queued {
                                report.promoted_jobs += 1;
                            }
                            job.status = JobStatus::Queued;
                            job.status_detail = format!("{} (approved overwrite)", detail);
                        } else {
                            job.status = JobStatus::WaitingDownload;
                            job.status_detail = detail;
                        }
                        continue;
                    } else {
                        job.overwrite_approval = None;
                        job.pending_source_replacement = false;
                    }
                }

                if job.status == JobStatus::Completed && job.verified_output_size.is_none() {
                    job.source_size = size;
                    job.source_mtime_secs = Some(src_mtime);
                    job.output_size = Some(dst_len);
                    job.status = JobStatus::Failed;
                    job.failure_kind = Some(JobFailureKind::LegacyNeedsAdoption);
                    job.status_detail =
                        "Legacy completed record needs verification (click Adopt or Replace)"
                            .to_string();
                    job.error = Some(format!(
                        "Completed record from older version lacks verification receipt for {:?}; click Adopt to verify or Replace to re-encode",
                        dst_path
                    ));
                    continue;
                }

                // An unknown/unverified file is at dst_path: NEVER auto-mark Completed and NEVER delete task cache
                let cache_prog = inspect_task_cache_progress(cfg, &src_path, &dst_path);
                job.source_size = size;
                job.source_mtime_secs = Some(src_mtime);
                job.output_size = Some(dst_len);
                job.cache_chunks_done = cache_prog.map(|(d, _)| d);
                job.cache_chunks_total = cache_prog.map(|(_, t)| t);
                job.status = JobStatus::Failed;
                job.failure_kind = Some(JobFailureKind::UnverifiedDestination);
                job.pending_source_replacement = false;
                job.subtitle_retry_pending = false;
                job.overwrite_approval = None;
                job.status_detail =
                    "Unverified file at destination (click Adopt or Replace)".to_string();
                job.error = Some(format!(
                    "Unverified existing file at {:?} ({} bytes); click Adopt to verify against source or Replace to re-encode (cache preserved)",
                    dst_path, dst_len
                ));
                continue;
            }

            // Fresh discovery where a destination file already exists on disk: NEVER auto-mark Completed without user Adopt or Replace
            let new_idx = jobs.len();
            jobs.push(Job {
                id: Uuid::new_v4().to_string(),
                source_path: src_path.to_string_lossy().to_string(),
                relative_path: rel_path,
                output_path: dst_path.to_string_lossy().to_string(),
                status: JobStatus::Failed,
                failure_kind: Some(JobFailureKind::UnverifiedDestination),
                status_detail:
                    "Existing file at destination (click Adopt to verify or Replace to re-encode)"
                        .to_string(),
                source_size: size,
                source_mtime_secs: Some(src_mtime),
                output_size: Some(dst_len),
                scanned_config_revision: config_revision,
                created_at: Utc::now().to_rfc3339(),
                error: Some(format!(
                    "Existing unverified file at {:?} ({} bytes); click Adopt to verify against source or Replace to re-encode",
                    dst_path, dst_len
                )),
                ..Default::default()
            });
            idx_by_source.insert(norm_src, new_idx);
            continue;
        }

        // Destination file does not exist on disk
        let modified = fs::metadata(to_extended_win_path(&src_path))
            .ok()
            .and_then(|m| m.modified().ok());
        let stable = update_stability(&src_path, size, modified, cfg.stability_secs, observations);
        let (ready, detail) = evaluate_readiness(&src_path, size, stable, cfg, qb);
        let cache_prog = inspect_task_cache_progress(cfg, &src_path, &dst_path);

        if let Some(&idx) = idx_by_source.get(&norm_src) {
            let job = &mut jobs[idx];
            job.output_path = dst_path.to_string_lossy().to_string();
            job.relative_path = rel_path;
            job.source_size = size;
            job.source_mtime_secs = Some(src_mtime);
            job.scanned_config_revision = config_revision;
            job.overwrite_approval = None;
            job.pending_source_replacement = false;
            job.subtitle_retry_pending = false;

            match job.status {
                JobStatus::WaitingDownload => {
                    job.status_detail = detail;
                    job.cache_chunks_done = cache_prog.map(|(d, _)| d);
                    job.cache_chunks_total = cache_prog.map(|(_, t)| t);
                    if ready {
                        job.status = JobStatus::Queued;
                        report.promoted_jobs += 1;
                    }
                }
                JobStatus::Queued => {
                    job.cache_chunks_done = cache_prog.map(|(d, _)| d);
                    job.cache_chunks_total = cache_prog.map(|(_, t)| t);
                    if let Some((done, total)) = cache_prog {
                        if total > 0 && done > 0 {
                            job.progress_pct =
                                ((done as f64 / total as f64) * 98.0).clamp(0.0, 98.0);
                        }
                    }
                    if !ready {
                        job.status = JobStatus::WaitingDownload;
                        job.status_detail = detail;
                    } else if let Some((done, total)) = cache_prog {
                        job.status_detail =
                            format!("{} (cached {}/{} chunks)", detail, done, total);
                    } else {
                        job.status_detail = detail;
                    }
                }
                JobStatus::Skipped => {
                    let keep_skipped = job.skipped_policy.as_deref() == Some("skip")
                        && cfg.already_av1_action == "skip"
                        && job.skipped_source_size == Some(size)
                        && job.skipped_source_mtime_secs == Some(src_mtime);
                    if !keep_skipped {
                        job.status = if ready {
                            JobStatus::Queued
                        } else {
                            JobStatus::WaitingDownload
                        };
                        job.status_detail = detail;
                        job.output_size = None;
                        job.progress_pct = 0.0;
                        job.error = None;
                        job.failure_kind = None;
                        job.started_at = None;
                        job.finished_at = None;
                        job.verified_source_size = None;
                        job.verified_source_mtime_secs = None;
                        job.verified_source_fingerprint = None;
                        job.verified_output_size = None;
                        job.verified_output_mtime_secs = None;
                        job.verified_output_fingerprint = None;
                        job.verified_encoding_signature = None;
                        job.skipped_policy = None;
                        job.skipped_source_size = None;
                        job.skipped_source_mtime_secs = None;
                        job.cache_chunks_done = cache_prog.map(|(d, _)| d);
                        job.cache_chunks_total = cache_prog.map(|(_, t)| t);
                    }
                }
                JobStatus::Completed => {
                    // Output was manually deleted, so re-queue
                    job.status = if ready {
                        JobStatus::Queued
                    } else {
                        JobStatus::WaitingDownload
                    };
                    job.status_detail = detail;
                    job.output_size = None;
                    job.progress_pct = 0.0;
                    job.error = None;
                    job.failure_kind = None;
                    job.subtitle_error = None;
                    job.started_at = None;
                    job.finished_at = None;
                    job.verified_source_size = None;
                    job.verified_source_mtime_secs = None;
                    job.verified_source_fingerprint = None;
                    job.verified_output_size = None;
                    job.verified_output_mtime_secs = None;
                    job.verified_output_fingerprint = None;
                    job.verified_encoding_signature = None;
                    job.cache_chunks_done = cache_prog.map(|(d, _)| d);
                    job.cache_chunks_total = cache_prog.map(|(_, t)| t);
                }
                JobStatus::Encoding
                | JobStatus::Copying
                | JobStatus::Failed
                | JobStatus::Cancelled => {}
            }
        } else {
            let status = if ready {
                JobStatus::Queued
            } else {
                JobStatus::WaitingDownload
            };
            let new_idx = jobs.len();
            let pct = cache_prog
                .filter(|(_, t)| *t > 0)
                .map(|(d, t)| ((d as f64 / t as f64) * 98.0).clamp(0.0, 98.0))
                .unwrap_or(0.0);
            jobs.push(Job {
                id: Uuid::new_v4().to_string(),
                source_path: src_path.to_string_lossy().to_string(),
                relative_path: rel_path,
                output_path: dst_path.to_string_lossy().to_string(),
                status,
                status_detail: if let Some((done, total)) = cache_prog {
                    format!("{} (cached {}/{} chunks)", detail, done, total)
                } else {
                    detail
                },
                source_size: size,
                source_mtime_secs: Some(src_mtime),
                scanned_config_revision: config_revision,
                progress_pct: pct,
                cache_chunks_done: cache_prog.map(|(d, _)| d),
                cache_chunks_total: cache_prog.map(|(_, t)| t),
                created_at: Utc::now().to_rfc3339(),
                ..Default::default()
            });
            idx_by_source.insert(norm_src, new_idx);
            report.new_jobs += 1;
        }
    }

    // Prune stale active-queue entries whose source files disappeared from Original
    jobs.retain(|j| {
        if matches!(
            j.status,
            JobStatus::Queued | JobStatus::WaitingDownload | JobStatus::Cancelled
        ) {
            seen_sources.contains(&normalize_path_str(&j.source_path))
        } else {
            true
        }
    });

    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::qbittorrent::QbFileState;
    use std::time::UNIX_EPOCH;

    #[test]
    fn test_compute_mirrored_output_path_preserves_subfolders() {
        let base = std::env::temp_dir().join("av1_mirror_unit");
        let src_root = base.join("Original");
        let dst_root = base.join("Compressed");
        let file = src_root.join("Sample Show!").join("S1").join("ep01.mp4");
        let (rel, dst) = compute_mirrored_output_path(&src_root, &dst_root, &file, "mkv").unwrap();
        assert_eq!(
            PathBuf::from(&rel),
            PathBuf::from("Sample Show!").join("S1").join("ep01.mp4")
        );
        assert_eq!(dst, dst_root.join("Sample Show!").join("S1").join("ep01.mkv"));
    }

    #[test]
    fn test_hybrid_qb_readiness_logic() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("av1_scan_test_{}", nanos));
        fs::create_dir_all(&tmp).unwrap();
        let video = tmp.join("ep01.mkv");
        fs::write(&video, b"dummy video content").unwrap();

        let cfg = AppConfig::default();
        let mut snap = QbSnapshot {
            reachable: true,
            version: Some("v5.0.0".into()),
            active_torrents: 1,
            files: HashMap::new(),
            failed_torrents: 0,
            incomplete_roots: Vec::new(),
            message: String::new(),
        };
        let key = normalize_path(&video);

        // Downloading in qBittorrent -> NOT ready even when stable
        snap.files.insert(
            key.clone(),
            QbFileState {
                progress: 0.42,
                torrent_state: "downloading".into(),
                torrent_name: "Test".into(),
            },
        );
        let (ready, detail) = evaluate_readiness(&video, 19, true, &cfg, Some(&snap));
        assert!(!ready);
        assert!(detail.contains("42.0%"));

        // Partial snapshot (HTTP 503 on /torrents/files) must defer untracked files
        let mut partial_snap = snap.clone();
        partial_snap.files.clear();
        partial_snap.failed_torrents = 1;
        let (ready_partial, _) = evaluate_readiness(&video, 19, true, &cfg, Some(&partial_snap));
        assert!(!ready_partial);

        // Completed in qBittorrent + stable -> READY
        snap.files.insert(
            key,
            QbFileState {
                progress: 1.0,
                torrent_state: "uploading".into(),
                torrent_name: "Test".into(),
            },
        );
        let (ready, _) = evaluate_readiness(&video, 19, true, &cfg, Some(&snap));
        assert!(ready);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(windows)]
    #[test]
    fn test_open_writer_blocks_readiness_check() {
        use std::os::windows::fs::OpenOptionsExt;

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("av1_lock_test_{}", nanos));
        fs::create_dir_all(&tmp).unwrap();
        let fpath = tmp.join("downloading.mkv");

        {
            let _writer = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .share_mode(7)
                .open(&fpath)
                .unwrap();
            assert!(!file_is_readable_unlocked(&fpath));
        }
        assert!(file_is_readable_unlocked(&fpath));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn test_scanner_collision_unverified_output_subtitle_error_disabled_scan_and_skip() {
        use crate::cache::{ensure_task_cache_dir, task_cache_dir_for_source};
        use crate::encoder::ProbeInfo;

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("av1_scan_hardening_{}", nanos));
        let src_dir = root.join("Original");
        let dst_dir = root.join("Compressed");
        fs::create_dir_all(src_dir.join("Collision")).unwrap();
        fs::create_dir_all(src_dir.join("Show")).unwrap();
        fs::create_dir_all(dst_dir.join("Show")).unwrap();

        let col_mkv = src_dir.join("Collision").join("short.mkv");
        let col_mp4 = src_dir.join("Collision").join("short.mp4");
        fs::write(&col_mkv, b"video-mkv").unwrap();
        fs::write(&col_mp4, b"video-mp4").unwrap();

        let ep1 = src_dir.join("Show").join("ep01.mkv");
        let ep1_out = dst_dir.join("Show").join("ep01.mkv");
        fs::write(&ep1, b"ep1-src").unwrap();

        let mut cfg = AppConfig::default();
        cfg.source_dir = src_dir.to_string_lossy().to_string();
        cfg.output_dir = dst_dir.to_string_lossy().to_string();
        cfg.qb_check_mode = "filesystem_only".to_string();
        cfg.stability_secs = 3;

        let mut jobs = Vec::new();
        let mut obs = HashMap::new();

        // Discover col + ep01 first with no destination output
        let _ = scan_library(&cfg, &mut jobs, &mut obs, None, false, 1).await;
        let col_jobs: Vec<&Job> = jobs
            .iter()
            .filter(|j| j.relative_path.starts_with("Collision"))
            .collect();
        assert_eq!(col_jobs.len(), 2);
        assert!(col_jobs.iter().all(|j| j.status == JobStatus::Failed));
        assert!(col_jobs
            .iter()
            .all(|j| j.failure_kind == Some(JobFailureKind::OutputCollision)));

        // Place a 1-byte file at ep01 destination and seed a cache dir
        let ep1_cache = task_cache_dir_for_source(&ep1, &ep1_out);
        ensure_task_cache_dir(&ep1_cache).unwrap();
        fs::write(&ep1_out, b"x").unwrap();

        let _ = scan_library(&cfg, &mut jobs, &mut obs, None, false, 1).await;
        let ep1_job = jobs.iter().find(|j| j.source_path.contains("ep01")).unwrap();
        assert_eq!(ep1_job.status, JobStatus::Failed);
        assert_eq!(
            ep1_job.failure_kind,
            Some(JobFailureKind::UnverifiedDestination)
        );
        assert!(
            ep1_cache.exists(),
            "cache must NOT be wiped on unverified destination file"
        );
        let _ = fs::remove_file(&ep1_out);

        // Verified job with subtitle_error must remain Failed across rescans,
        // and once subtitle_retry_pending is set it must stay Queued across rescans (#3)
        let (ep1_sz, ep1_mt) = source_file_stamp(&ep1).unwrap();
        fs::write(&ep1_out, b"valid-bytes").unwrap();
        let (out_sz, out_mt) = source_file_stamp(&ep1_out).unwrap();
        let ep1_mut = jobs.iter_mut().find(|j| j.source_path.contains("ep01")).unwrap();
        ep1_mut.status = JobStatus::Failed;
        ep1_mut.failure_kind = Some(JobFailureKind::SubtitleError);
        ep1_mut.source_size = ep1_sz;
        ep1_mut.source_mtime_secs = Some(ep1_mt);
        ep1_mut.verified_source_size = Some(ep1_sz);
        ep1_mut.verified_source_mtime_secs = Some(ep1_mt);
        ep1_mut.verified_output_size = Some(out_sz);
        ep1_mut.verified_output_mtime_secs = Some(out_mt);
        ep1_mut.subtitle_error = Some("Blocked by dir".into());
        ep1_mut.error = Some("Blocked by dir".into());

        let _ = scan_library(&cfg, &mut jobs, &mut obs, None, true, 1).await;
        let ep1_after = jobs.iter().find(|j| j.source_path.contains("ep01")).unwrap();
        assert_eq!(ep1_after.status, JobStatus::Failed);
        assert_eq!(ep1_after.error.as_deref(), Some("Blocked by dir"));

        let ep1_mut = jobs.iter_mut().find(|j| j.source_path.contains("ep01")).unwrap();
        ep1_mut.status = JobStatus::Queued;
        ep1_mut.subtitle_retry_pending = true;
        ep1_mut.error = None;
        ep1_mut.failure_kind = None;
        let _ = scan_library(&cfg, &mut jobs, &mut obs, None, true, 1).await;
        let ep1_sub_retry = jobs.iter().find(|j| j.source_path.contains("ep01")).unwrap();
        assert_eq!(ep1_sub_retry.status, JobStatus::Queued);
        assert!(ep1_sub_retry.subtitle_retry_pending);
        assert!(ep1_sub_retry.overwrite_approval.is_none());

        // Disabled scan (allow_disk_writes = false) must NOT overwrite user-edited destination .ass
        let ep2 = src_dir.join("Show").join("ep02.mkv");
        let ep2_src_sub = src_dir.join("Show").join("ep02.ass");
        let ep2_out = dst_dir.join("Show").join("ep02.mkv");
        let ep2_dst_sub = dst_dir.join("Show").join("ep02.ass");
        fs::write(&ep2, b"ep2-src").unwrap();
        fs::write(&ep2_src_sub, b"source-ass-content").unwrap();
        fs::write(&ep2_out, b"ep2-out-verified").unwrap();
        fs::write(&ep2_dst_sub, b"user-edited").unwrap();
        let (ep2_sz, ep2_mt) = source_file_stamp(&ep2).unwrap();
        let (ep2_osz, ep2_omt) = source_file_stamp(&ep2_out).unwrap();
        jobs.push(Job {
            id: "ep2-job".into(),
            source_path: ep2.to_string_lossy().to_string(),
            relative_path: r"Show\ep02.mkv".into(),
            output_path: ep2_out.to_string_lossy().to_string(),
            status: JobStatus::Completed,
            source_size: ep2_sz,
            source_mtime_secs: Some(ep2_mt),
            verified_source_size: Some(ep2_sz),
            verified_source_mtime_secs: Some(ep2_mt),
            verified_output_size: Some(ep2_osz),
            verified_output_mtime_secs: Some(ep2_omt),
            ..Default::default()
        });
        let _ = scan_library(&cfg, &mut jobs, &mut obs, None, false, 1).await;
        assert_eq!(fs::read_to_string(&ep2_dst_sub).unwrap(), "user-edited");
        assert_eq!(
            jobs.iter().find(|j| j.id == "ep2-job").unwrap().status,
            JobStatus::Completed
        );

        // Replacing ep02 source keeps verified baseline separated & stays WaitingDownload until stable (#5)
        fs::write(&ep2, b"ep2-src-replaced-longer").unwrap();
        let _ = scan_library(&cfg, &mut jobs, &mut obs, None, true, 1).await;
        let ep2_rep1 = jobs.iter().find(|j| j.id == "ep2-job").unwrap();
        assert_eq!(ep2_rep1.status, JobStatus::WaitingDownload);
        assert!(ep2_rep1.pending_source_replacement);
        assert!(ep2_rep1.overwrite_approval.is_some());
        let _ = scan_library(&cfg, &mut jobs, &mut obs, None, true, 1).await;
        let ep2_rep2 = jobs.iter().find(|j| j.id == "ep2-job").unwrap();
        assert_eq!(ep2_rep2.status, JobStatus::WaitingDownload);
        assert!(ep2_rep2.pending_source_replacement);
        assert!(ep2_rep2.overwrite_approval.is_some());

        // Legacy Completed record without receipt fields becomes LegacyNeedsAdoption (not silent Unverified) (#5)
        let ep3 = src_dir.join("Show").join("ep03_legacy.mkv");
        let ep3_out = dst_dir.join("Show").join("ep03_legacy.mkv");
        fs::write(&ep3, b"ep3-src").unwrap();
        fs::write(&ep3_out, b"ep3-out").unwrap();
        let (ep3_sz, ep3_mt) = source_file_stamp(&ep3).unwrap();
        jobs.push(Job {
            id: "ep3-legacy".into(),
            source_path: ep3.to_string_lossy().to_string(),
            relative_path: r"Show\ep03_legacy.mkv".into(),
            output_path: ep3_out.to_string_lossy().to_string(),
            status: JobStatus::Completed,
            source_size: ep3_sz,
            source_mtime_secs: Some(ep3_mt),
            ..Default::default()
        });
        let _ = scan_library(&cfg, &mut jobs, &mut obs, None, true, 1).await;
        let ep3_after = jobs.iter().find(|j| j.id == "ep3-legacy").unwrap();
        assert_eq!(ep3_after.status, JobStatus::Failed);
        assert_eq!(
            ep3_after.failure_kind,
            Some(JobFailureKind::LegacyNeedsAdoption)
        );

        // Fresh discovery of existing untracked destination file must NOT auto-mark Completed (#1)
        let ep4 = src_dir.join("Show").join("ep04_untracked.mkv");
        let ep4_out = dst_dir.join("Show").join("ep04_untracked.mkv");
        fs::write(&ep4, b"ep4-src").unwrap();
        fs::write(&ep4_out, b"ep4-out").unwrap();
        let _ = scan_library(&cfg, &mut jobs, &mut obs, None, true, 1).await;
        let ep4_after = jobs
            .iter()
            .find(|j| j.source_path.contains("ep04_untracked"))
            .unwrap();
        assert_eq!(ep4_after.status, JobStatus::Failed);
        assert_eq!(
            ep4_after.failure_kind,
            Some(JobFailureKind::UnverifiedDestination)
        );

        // Skipped AV1 job must stay Skipped when policy & source stamp match
        let av1_src = src_dir.join("Show").join("already_av1.mkv");
        fs::write(&av1_src, b"av1-stream").unwrap();
        let (av1_sz, av1_mt) = source_file_stamp(&av1_src).unwrap();
        cfg.already_av1_action = "skip".to_string();
        jobs.push(Job {
            id: "av1-skip-job".into(),
            source_path: av1_src.to_string_lossy().to_string(),
            relative_path: r"Show\already_av1.mkv".into(),
            output_path: dst_dir
                .join("Show")
                .join("already_av1.mkv")
                .to_string_lossy()
                .to_string(),
            status: JobStatus::Skipped,
            source_size: av1_sz,
            source_mtime_secs: Some(av1_mt),
            skipped_source_size: Some(av1_sz),
            skipped_source_mtime_secs: Some(av1_mt),
            skipped_policy: Some("skip".into()),
            ..Default::default()
        });
        let _ = scan_library(&cfg, &mut jobs, &mut obs, None, true, 1).await;
        assert_eq!(
            jobs.iter().find(|j| j.id == "av1-skip-job").unwrap().status,
            JobStatus::Skipped
        );

        // Sibling download markers (.part, .crdownload, .tmp, .!qB) must all block readiness (#9)
        for suffix in &[".part", ".crdownload", ".tmp", ".!qB"] {
            let vid = src_dir.join("Show").join(format!("dl_{}.mkv", suffix.len()));
            let sib = PathBuf::from(format!("{}{}", vid.to_string_lossy(), suffix));
            fs::write(&vid, b"dl").unwrap();
            fs::write(&sib, b"marker").unwrap();
            assert!(is_temp_or_incomplete_name(&vid), "failed for {}", suffix);
        }

        let _dummy = ProbeInfo {
            format_name: None,
            duration_secs: None,
            video_duration_secs: None,
            video_codec: None,
            width: None,
            height: None,
            audio_count: 0,
            sub_codecs: Vec::new(),
        };

        let _ = fs::remove_dir_all(&root);
    }
}
