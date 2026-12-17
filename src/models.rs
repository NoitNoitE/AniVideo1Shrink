use crate::config::AppConfig;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    WaitingDownload,
    Encoding,
    Copying,
    Completed,
    Skipped,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobFailureKind {
    EncodingError,
    SubtitleError,
    OutputCollision,
    UnverifiedDestination,
    LegacyNeedsAdoption,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OverwriteApproval {
    pub target_path: String,
    pub expected_size: u64,
    pub expected_mtime_secs: u64,
    pub expected_fingerprint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Job {
    pub id: String,
    pub source_path: String,
    pub relative_path: String,
    pub output_path: String,
    pub status: JobStatus,
    pub status_detail: String,
    pub source_size: u64,
    pub output_size: Option<u64>,
    pub source_codec: Option<String>,
    pub duration_secs: Option<f64>,
    pub progress_pct: f64,
    pub fps: Option<f64>,
    pub speed: Option<f64>,
    pub eta_secs: Option<u64>,
    pub copied_subtitles: usize,
    pub cache_chunks_done: Option<usize>,
    pub cache_chunks_total: Option<usize>,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub error: Option<String>,
    pub source_mtime_secs: Option<u64>,
    pub verified_source_size: Option<u64>,
    pub verified_source_mtime_secs: Option<u64>,
    pub verified_source_fingerprint: Option<String>,
    pub verified_encoding_signature: Option<String>,
    pub verified_output_size: Option<u64>,
    pub verified_output_mtime_secs: Option<u64>,
    pub verified_output_fingerprint: Option<String>,
    pub verified_output_duration_secs: Option<f64>,
    pub verified_output_codec: Option<String>,
    pub subtitles_synced: bool,
    pub subtitle_error: Option<String>,
    pub synced_sidecar_digests: HashMap<String, String>,
    pub failure_kind: Option<JobFailureKind>,
    pub pending_source_replacement: bool,
    pub subtitle_retry_pending: bool,
    pub scanned_config_revision: u64,
    pub overwrite_approval: Option<OverwriteApproval>,
    pub skipped_source_size: Option<u64>,
    pub skipped_source_mtime_secs: Option<u64>,
    pub skipped_policy: Option<String>,
}

impl Default for Job {
    fn default() -> Self {
        Self {
            id: String::new(),
            source_path: String::new(),
            relative_path: String::new(),
            output_path: String::new(),
            status: JobStatus::Queued,
            status_detail: String::new(),
            source_size: 0,
            output_size: None,
            source_codec: None,
            duration_secs: None,
            progress_pct: 0.0,
            fps: None,
            speed: None,
            eta_secs: None,
            copied_subtitles: 0,
            cache_chunks_done: None,
            cache_chunks_total: None,
            created_at: String::new(),
            started_at: None,
            finished_at: None,
            error: None,
            source_mtime_secs: None,
            verified_source_size: None,
            verified_source_mtime_secs: None,
            verified_source_fingerprint: None,
            verified_encoding_signature: None,
            verified_output_size: None,
            verified_output_mtime_secs: None,
            verified_output_fingerprint: None,
            verified_output_duration_secs: None,
            verified_output_codec: None,
            subtitles_synced: false,
            subtitle_error: None,
            synced_sidecar_digests: HashMap::new(),
            failure_kind: None,
            pending_source_replacement: false,
            subtitle_retry_pending: false,
            scanned_config_revision: 0,
            overwrite_approval: None,
            skipped_source_size: None,
            skipped_source_mtime_secs: None,
            skipped_policy: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct QbConnectionStatus {
    pub connected: bool,
    pub version: Option<String>,
    pub active_torrents: usize,
    pub message: String,
    pub checked_at: Option<String>,
}

impl Default for QbConnectionStatus {
    fn default() -> Self {
        Self {
            connected: false,
            version: None,
            active_torrents: 0,
            message: "Not checked yet".to_string(),
            checked_at: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub timestamp: String,
    pub level: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AppStats {
    pub total_jobs: usize,
    pub queued: usize,
    pub waiting: usize,
    pub encoding: usize,
    pub completed: usize,
    pub skipped: usize,
    pub failed: usize,
    pub cancelled: usize,
    pub total_source_bytes: u64,
    pub total_output_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSnapshot {
    pub config: AppConfig,
    pub qb_password_configured: bool,
    #[serde(default)]
    pub config_error: Option<String>,
    pub jobs: Vec<Job>,
    pub qb_status: QbConnectionStatus,
    pub is_scanning: bool,
    pub active_job_id: Option<String>,
    pub stats: AppStats,
    pub logs: Vec<LogEntry>,
}
