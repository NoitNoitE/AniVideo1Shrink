use crate::cache::{
    encoding_signature, ensure_task_cache_dir, file_fingerprint, fnv1a_128_hex,
    prepare_valid_manifest, remove_task_cache_for_source, save_manifest, source_file_stamp,
    task_cache_dir_for_source, ChunkEntry, TaskManifest, TaskStage, CACHE_APP_MARKER,
    MANIFEST_VERSION,
};
use crate::config::{
    atomic_publish_file, atomic_replace_file, strip_verbatim_prefix, to_extended_win_path,
    AppConfig,
};
use crate::models::{Job, JobStatus, OverwriteApproval};
use crate::qbittorrent::normalize_path;
use crate::scanner::{
    compute_mirrored_output_path, file_is_readable_unlocked, is_temp_or_incomplete_name,
};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;
use uuid::Uuid;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const SUBTITLE_EXTENSIONS: &[&str] = &["ass", "ssa", "srt", "vtt", "sup", "sub", "idx"];

#[derive(Debug, Clone)]
pub struct ProbeInfo {
    pub format_name: Option<String>,
    pub duration_secs: Option<f64>,
    pub video_duration_secs: Option<f64>,
    pub video_codec: Option<String>,
    #[allow(dead_code)]
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub audio_count: usize,
    pub sub_codecs: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct FfprobeOutput {
    #[serde(default)]
    streams: Vec<FfprobeStream>,
    format: Option<FfprobeFormat>,
}

#[derive(Debug, Deserialize)]
struct FfprobeStream {
    codec_type: Option<String>,
    codec_name: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    duration: Option<String>,
    #[serde(default)]
    tags: Option<HashMap<String, String>>,
}

#[derive(Debug, Deserialize)]
struct FfprobeFormat {
    format_name: Option<String>,
    duration: Option<String>,
}

pub fn apply_no_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
}

pub fn kill_pid_sync(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .status();
    }
}

pub async fn probe_video(ffprobe_path: &str, input_path: &Path) -> Result<ProbeInfo, String> {
    let mut cmd = Command::new(ffprobe_path);
    apply_no_window(&mut cmd);
    cmd.args([
        "-v",
        "error",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
    ])
    .arg(input_path)
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    let output = cmd
        .output()
        .await
        .map_err(|e| format!("Failed launching ffprobe ({}): {}", ffprobe_path, e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "ffprobe failed (exit {:?}): {}",
            output.status.code(),
            stderr.trim()
        ));
    }

    let parsed: FfprobeOutput = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("Invalid ffprobe JSON output: {}", e))?;

    let mut video_codec = None;
    let mut width = None;
    let mut height = None;
    let mut video_duration_secs = None;
    let mut audio_count = 0usize;
    let mut sub_codecs = Vec::new();

    for stream in parsed.streams {
        match stream.codec_type.as_deref() {
            Some("video") if video_codec.is_none() => {
                video_codec = stream.codec_name;
                width = stream.width;
                height = stream.height;
                video_duration_secs = stream
                    .duration
                    .as_deref()
                    .and_then(parse_ffmpeg_duration_str)
                    .or_else(|| {
                        stream.tags.as_ref().and_then(|tags| {
                            tags.iter()
                                .find(|(k, _)| k.eq_ignore_ascii_case("duration"))
                                .and_then(|(_, v)| parse_ffmpeg_duration_str(v))
                        })
                    });
            }
            Some("audio") => {
                audio_count += 1;
            }
            Some("subtitle") => {
                sub_codecs.push(stream.codec_name.unwrap_or_else(|| "unknown".to_string()));
            }
            _ => {}
        }
    }

    if video_codec.is_none() {
        return Err("No video stream found in file".to_string());
    }

    let format_name = parsed.format.as_ref().and_then(|f| f.format_name.clone());
    let duration_secs = parsed
        .format
        .and_then(|f| f.duration)
        .as_deref()
        .and_then(parse_ffmpeg_duration_str)
        .or(video_duration_secs);

    Ok(ProbeInfo {
        format_name,
        duration_secs,
        video_duration_secs,
        video_codec,
        width,
        height,
        audio_count,
        sub_codecs,
    })
}

fn parse_ffmpeg_duration_str(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("n/a") {
        return None;
    }
    if let Ok(secs) = trimmed.parse::<f64>() {
        return if secs.is_finite() && secs > 0.0 {
            Some(secs)
        } else {
            None
        };
    }
    let parts: Vec<&str> = trimmed.split(':').collect();
    if parts.len() == 3 {
        let h = parts[0].parse::<f64>().ok()?;
        let m = parts[1].parse::<f64>().ok()?;
        let s = parts[2].parse::<f64>().ok()?;
        let total = h * 3600.0 + m * 60.0 + s;
        if total.is_finite() && total > 0.0 {
            return Some(total);
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct VideoPacketMetrics {
    pub packet_count: usize,
    pub span_secs: f64,
    pub max_gap_secs: f64,
}

pub async fn probe_video_packet_metrics(
    ffprobe_path: &str,
    input_path: &Path,
) -> Result<Option<VideoPacketMetrics>, String> {
    let mut cmd = Command::new(ffprobe_path);
    apply_no_window(&mut cmd);
    cmd.args([
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "packet=pts_time,dts_time,duration_time",
        "-of",
        "compact=p=0",
    ])
    .arg(input_path)
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    let output = cmd
        .output()
        .await
        .map_err(|e| format!("Failed launching ffprobe ({}): {}", ffprobe_path, e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "ffprobe packet probe failed (exit {:?}): {}",
            output.status.code(),
            stderr.trim()
        ));
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let mut packets: Vec<(f64, f64)> = Vec::new();

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut pts: Option<f64> = None;
        let mut dts: Option<f64> = None;
        let mut dur: Option<f64> = None;
        for part in trimmed.split('|') {
            if let Some((k, v)) = part.split_once('=') {
                if let Ok(val) = v.trim().parse::<f64>() {
                    if val.is_finite() {
                        match k.trim() {
                            "pts_time" => pts = Some(val),
                            "dts_time" => dts = Some(val),
                            "duration_time" => dur = Some(val.max(0.0)),
                            _ => {}
                        }
                    }
                }
            }
        }
        if let Some(start) = pts.or(dts) {
            packets.push((start, dur.unwrap_or(0.0)));
        }
    }

    if packets.is_empty() {
        return Ok(None);
    }

    packets.sort_by(|a, b| a.0.total_cmp(&b.0));
    let min_start = packets[0].0;
    let mut max_end = min_start;
    let mut max_gap_secs = 0.0_f64;

    for i in 0..packets.len() {
        max_end = max_end.max(packets[i].0 + packets[i].1);
        if i + 1 < packets.len() {
            let gap = (packets[i + 1].0 - packets[i].0).max(0.0);
            if gap > max_gap_secs {
                max_gap_secs = gap;
            }
        }
    }

    let span = (max_end - min_start).max(max_end);
    if !span.is_finite() || span <= 0.0 {
        return Ok(None);
    }

    Ok(Some(VideoPacketMetrics {
        packet_count: packets.len(),
        span_secs: span,
        max_gap_secs,
    }))
}

pub async fn validate_encoded_output(
    ffprobe_path: &str,
    src_path: &Path,
    src_probe: &ProbeInfo,
    out_path: &Path,
    require_av1: bool,
) -> Result<ProbeInfo, String> {
    let ext_out = to_extended_win_path(out_path);
    let meta = fs::metadata(&ext_out)
        .map_err(|e| format!("Output file {:?} unreadable: {}", out_path, e))?;
    if !meta.is_file() || meta.len() == 0 {
        return Err(format!("Output file {:?} is empty", out_path));
    }

    let mut out_probe = probe_video(ffprobe_path, out_path).await?;
    if require_av1 {
        let is_av1 = out_probe
            .video_codec
            .as_deref()
            .map(|c| c.eq_ignore_ascii_case("av1"))
            .unwrap_or(false);
        if !is_av1 {
            return Err(format!(
                "Output video codec is {:?}, expected av1",
                out_probe.video_codec
            ));
        }
    }

    if src_probe.audio_count > 0 && out_probe.audio_count < src_probe.audio_count {
        return Err(format!(
            "Output audio stream mismatch: expected {} stream(s), found {}",
            src_probe.audio_count, out_probe.audio_count
        ));
    }

    let src_metrics = probe_video_packet_metrics(ffprobe_path, src_path)
        .await
        .ok()
        .flatten();
    let out_metrics = probe_video_packet_metrics(ffprobe_path, out_path).await?;

    let measured_video_dur = out_metrics
        .as_ref()
        .map(|m| m.span_secs)
        .or(out_probe.video_duration_secs)
        .or(out_probe.duration_secs);
    out_probe.video_duration_secs = measured_video_dur;
    if measured_video_dur.is_some() {
        out_probe.duration_secs = measured_video_dur;
    }

    if let Some(src_dur) = src_probe.video_duration_secs.or(src_probe.duration_secs) {
        let Some(out_dur) = measured_video_dur else {
            return Err(format!(
                "Could not determine output video duration (expected ~{:.2}s)",
                src_dur
            ));
        };
        let lower_tol = (src_dur * 0.02).clamp(1.0, 5.0);
        let upper_tol = (src_dur * 0.05).max(lower_tol);
        if out_dur + lower_tol < src_dur {
            return Err(format!(
                "Output video track truncated: expected ~{:.2}s, measured {:.2}s",
                src_dur, out_dur
            ));
        }
        if out_dur > src_dur + upper_tol {
            return Err(format!(
                "Output video duration mismatch: expected ~{:.2}s, measured {:.2}s",
                src_dur, out_dur
            ));
        }
    }

    if let (Some(sm), Some(om)) = (src_metrics, out_metrics) {
        let max_allowed_gap = (sm.max_gap_secs * 1.5 + 1.0).max(2.0);
        if om.max_gap_secs > max_allowed_gap {
            return Err(format!(
                "Output video stream has an internal timestamp gap ({:.2}s vs source max {:.2}s)",
                om.max_gap_secs, sm.max_gap_secs
            ));
        }
        let count_tol = ((sm.packet_count as f64) * 0.02).ceil().max(5.0) as usize;
        if om.packet_count + count_tol < sm.packet_count {
            return Err(format!(
                "Output video frame/packet count too low: expected ~{}, measured {}",
                sm.packet_count, om.packet_count
            ));
        }
    }

    Ok(out_probe)
}

fn is_text_subtitle_codec(codec: &str) -> bool {
    matches!(
        codec.to_ascii_lowercase().as_str(),
        "ass" | "ssa" | "subrip" | "srt" | "webvtt" | "mov_text" | "text"
    )
}

fn is_mkv_copyable_subtitle_codec(codec: &str) -> bool {
    matches!(
        codec.to_ascii_lowercase().as_str(),
        "ass"
            | "ssa"
            | "subrip"
            | "srt"
            | "webvtt"
            | "text"
            | "hdmv_pgs_subtitle"
            | "dvd_subtitle"
            | "dvb_subtitle"
    )
}

pub fn push_subtitle_args(
    args: &mut Vec<String>,
    container: &str,
    probe: &ProbeInfo,
    input_idx: usize,
) -> (usize, Vec<String>) {
    let mut retained = 0usize;
    let mut dropped = Vec::new();

    if container == "mkv" {
        for (in_sub_idx, codec) in probe.sub_codecs.iter().enumerate() {
            if is_mkv_copyable_subtitle_codec(codec) {
                args.push("-map".into());
                args.push(format!("{}:s:{}", input_idx, in_sub_idx));
                args.push(format!("-c:s:{}", retained));
                args.push("copy".into());
                retained += 1;
            } else if is_text_subtitle_codec(codec) {
                args.push("-map".into());
                args.push(format!("{}:s:{}", input_idx, in_sub_idx));
                args.push(format!("-c:s:{}", retained));
                args.push("srt".into());
                retained += 1;
            } else {
                dropped.push(codec.clone());
            }
        }
        args.push("-map".into());
        args.push(format!("{}:t?", input_idx));
        args.push("-c:t".into());
        args.push("copy".into());
    } else {
        for (in_sub_idx, codec) in probe.sub_codecs.iter().enumerate() {
            if is_text_subtitle_codec(codec) {
                args.push("-map".into());
                args.push(format!("{}:s:{}", input_idx, in_sub_idx));
                args.push(format!("-c:s:{}", retained));
                args.push("mov_text".into());
                retained += 1;
            } else {
                dropped.push(codec.clone());
            }
        }
    }

    (retained, dropped)
}

pub fn source_container_matches(format_name: Option<&str>, src: &Path, target_container: &str) -> bool {
    let fmt = format_name.unwrap_or("").to_ascii_lowercase();
    let ext = src
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match target_container {
        "mkv" => (fmt.contains("matroska") || fmt.contains("webm")) && ext == "mkv",
        "mp4" => (fmt.contains("mp4") || fmt.contains("mov")) && ext == "mp4",
        _ => false,
    }
}

fn push_video_encode_args(args: &mut Vec<String>, cfg: &AppConfig, probe: &ProbeInfo) {
    match cfg.video_encoder.as_str() {
        "libaom-av1" => {
            args.extend([
                "-c:v".into(),
                "libaom-av1".into(),
                "-pix_fmt".into(),
                cfg.pixel_format.clone(),
                "-crf".into(),
                cfg.crf.to_string(),
                "-b:v".into(),
                "0".into(),
                "-cpu-used".into(),
                cfg.preset.min(8).to_string(),
            ]);
        }
        "av1_nvenc" => {
            args.extend([
                "-c:v".into(),
                "av1_nvenc".into(),
                "-pix_fmt".into(),
                cfg.pixel_format.clone(),
                "-cq".into(),
                cfg.crf.to_string(),
                "-preset".into(),
                format!("p{}", cfg.preset.clamp(1, 7)),
            ]);
        }
        "av1_qsv" => {
            args.extend([
                "-c:v".into(),
                "av1_qsv".into(),
                "-pix_fmt".into(),
                cfg.pixel_format.clone(),
                "-global_quality".into(),
                cfg.crf.to_string(),
                "-preset".into(),
                cfg.preset.clamp(1, 7).to_string(),
            ]);
        }
        "av1_amf" => {
            args.extend([
                "-c:v".into(),
                "av1_amf".into(),
                "-pix_fmt".into(),
                cfg.pixel_format.clone(),
                "-rc".into(),
                "cqp".into(),
                "-qp_i".into(),
                cfg.crf.to_string(),
                "-qp_p".into(),
                cfg.crf.to_string(),
            ]);
        }
        _ => {
            args.extend([
                "-c:v".into(),
                cfg.video_encoder.clone(),
                "-pix_fmt".into(),
                cfg.pixel_format.clone(),
                "-crf".into(),
                cfg.crf.to_string(),
                "-preset".into(),
                cfg.preset.to_string(),
            ]);
            if cfg.video_encoder == "libsvtav1" && !cfg.svtav1_params.trim().is_empty() {
                args.push("-svtav1-params".into());
                args.push(cfg.svtav1_params.trim().to_string());
            }
        }
    }

    if cfg.max_height > 0 {
        if let Some(h) = probe.height {
            if h > cfg.max_height {
                args.push("-vf".into());
                args.push(format!("scale=-2:{}", cfg.max_height));
            }
        }
    }
}

pub fn build_ffmpeg_args(
    cfg: &AppConfig,
    probe: &ProbeInfo,
    input_path: &Path,
    temp_output_path: &Path,
) -> (Vec<String>, usize, Vec<String>) {
    let mut args = vec![
        "-hide_banner".to_string(),
        "-y".to_string(),
        "-nostdin".to_string(),
        "-i".to_string(),
        input_path.to_string_lossy().to_string(),
        "-map".to_string(),
        "0:v:0".to_string(),
        "-map".to_string(),
        "0:a?".to_string(),
    ];

    let (retained_subs, dropped_subs) = push_subtitle_args(&mut args, &cfg.container, probe, 0);

    args.extend(["-map_chapters".into(), "0".into()]);
    push_video_encode_args(&mut args, cfg, probe);

    if cfg.audio_codec == "copy" {
        args.extend(["-c:a".into(), "copy".into()]);
    } else {
        args.extend([
            "-c:a".into(),
            cfg.audio_codec.clone(),
            "-b:a".into(),
            cfg.audio_bitrate.clone(),
        ]);
        if cfg.downmix_stereo {
            args.extend(["-ac".into(), "2".into()]);
        }
    }

    if cfg.container == "mp4" {
        args.extend(["-movflags".into(), "+faststart".into()]);
    }

    args.extend([
        "-progress".into(),
        "pipe:1".into(),
        "-nostats".into(),
        temp_output_path.to_string_lossy().to_string(),
    ]);

    (args, retained_subs, dropped_subs)
}

pub fn make_staging_output_path(task_dir: &Path, container: &str) -> PathBuf {
    let tag = &Uuid::new_v4().simple().to_string()[..8];
    task_dir.join(format!("s_{}.{}", tag, container))
}

fn abs_ffmpeg_path(p: &Path) -> String {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(p)
    };
    strip_verbatim_prefix(&abs).to_string_lossy().to_string()
}

pub fn check_ffmpeg_path_len(p: &Path, role: &str) -> Result<String, String> {
    let s = abs_ffmpeg_path(p);
    #[cfg(windows)]
    {
        if s.len() >= 259 {
            return Err(format!(
                "{} path exceeds Windows 259-char FFmpeg limit ({} chars): {}",
                role,
                s.len(),
                s
            ));
        }
    }
    Ok(s)
}

pub fn is_subtitle_ext(ext: &str) -> bool {
    SUBTITLE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
}

pub fn find_matching_sidecar_subtitles(
    source_video_path: &Path,
    video_extensions: &[String],
) -> Vec<PathBuf> {
    let Some(parent) = source_video_path.parent() else {
        return Vec::new();
    };
    let Some(video_stem) = source_video_path.file_stem().and_then(|s| s.to_str()) else {
        return Vec::new();
    };
    let video_stem_lower = video_stem.to_ascii_lowercase();
    let video_exts: HashSet<String> = video_extensions
        .iter()
        .map(|e| e.to_ascii_lowercase())
        .collect();

    let entries = match fs::read_dir(parent) {
        Ok(rd) => rd,
        Err(_) => return Vec::new(),
    };

    let mut video_count = 0usize;
    let mut all_subs = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        if video_exts.contains(&ext) {
            video_count += 1;
        } else if is_subtitle_ext(&ext) {
            all_subs.push(path);
        }
    }

    let mut matched = Vec::new();
    for sub in all_subs {
        let sub_stem = sub
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();

        let prefix_match = if sub_stem == video_stem_lower {
            true
        } else if let Some(rest) = sub_stem.strip_prefix(&video_stem_lower) {
            rest.starts_with('.')
                || rest.starts_with('_')
                || rest.starts_with('-')
                || rest.starts_with('[')
                || rest.starts_with(' ')
        } else {
            false
        };

        if prefix_match || video_count == 1 {
            matched.push(sub);
        }
    }

    matched.sort();
    matched
}

pub fn sidecar_needs_copy(src_sub: &Path, dst_sub: &Path) -> bool {
    let ext_src = to_extended_win_path(src_sub);
    let ext_dst = to_extended_win_path(dst_sub);
    let Ok(src_meta) = fs::metadata(&ext_src) else {
        return false;
    };
    let Ok(dst_meta) = fs::metadata(&ext_dst) else {
        return true;
    };
    if dst_meta.len() != src_meta.len() {
        return true;
    }
    match (fs::read(&ext_src), fs::read(&ext_dst)) {
        (Ok(sb), Ok(db)) => sb != db,
        _ => match (src_meta.modified(), dst_meta.modified()) {
            (Ok(sm), Ok(dm)) => dm != sm,
            _ => false,
        },
    }
}

pub fn sync_sidecar_subtitles(
    source_video_path: &Path,
    output_video_path: &Path,
    has_retained_embedded_subs: bool,
    cfg: &AppConfig,
    synced_digests: &mut HashMap<String, String>,
) -> Result<usize, String> {
    let should_copy = match cfg.sidecar_subtitle_mode.as_str() {
        "always" => true,
        "never" => false,
        _ => !has_retained_embedded_subs,
    };
    if !should_copy {
        return Ok(0);
    }

    let Some(dst_dir) = output_video_path.parent() else {
        return Ok(0);
    };
    let sidecars = find_matching_sidecar_subtitles(source_video_path, &cfg.video_extensions);
    if sidecars.is_empty() {
        return Ok(0);
    }

    let ext_dst_dir = to_extended_win_path(dst_dir);
    fs::create_dir_all(&ext_dst_dir)
        .map_err(|e| format!("Failed creating subtitle output dir {:?}: {}", dst_dir, e))?;

    let mut copied = 0usize;
    let mut conflicts = Vec::new();
    for src_sub in sidecars {
        let Some(fname) = src_sub.file_name() else {
            continue;
        };
        let fname_key = fname.to_string_lossy().to_ascii_lowercase();
        let ext_src_sub = to_extended_win_path(&src_sub);
        let Ok(src_bytes) = fs::read(&ext_src_sub) else {
            continue;
        };
        let src_digest = fnv1a_128_hex(&src_bytes);
        let dst_sub = dst_dir.join(fname);
        let ext_dst_sub = to_extended_win_path(&dst_sub);

        if ext_dst_sub.is_file() {
            let dst_bytes = match fs::read(&ext_dst_sub) {
                Ok(b) => b,
                Err(e) => {
                    conflicts.push(format!(
                        "Could not read existing subtitle {:?}: {}",
                        dst_sub, e
                    ));
                    continue;
                }
            };
            let dst_digest = fnv1a_128_hex(&dst_bytes);
            if dst_digest == src_digest {
                synced_digests.insert(fname_key, dst_digest);
                continue;
            }
            let owned_unmodified = synced_digests
                .get(&fname_key)
                .map(|d| d == &dst_digest)
                .unwrap_or(false);
            if !owned_unmodified {
                conflicts.push(format!(
                    "Subtitle conflict at {:?}: destination differs from {:?} (preserved)",
                    dst_sub, src_sub
                ));
                continue;
            }
        }

        let tmp_sub = dst_dir.join(format!(
            ".sub_{}.tmp",
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        let ext_tmp_sub = to_extended_win_path(&tmp_sub);
        if let Err(e) = fs::write(&ext_tmp_sub, &src_bytes) {
            let _ = fs::remove_file(&ext_tmp_sub);
            return Err(format!(
                "Failed staging sidecar subtitle {:?} -> {:?}: {}",
                src_sub, tmp_sub, e
            ));
        }
        if let Err(e) = atomic_replace_file(&tmp_sub, &dst_sub) {
            let _ = fs::remove_file(&ext_tmp_sub);
            return Err(format!(
                "Failed finalizing sidecar subtitle {:?} -> {:?}: {}",
                src_sub, dst_sub, e
            ));
        }
        synced_digests.insert(fname_key, src_digest);
        copied += 1;
    }

    if !conflicts.is_empty() {
        return Err(conflicts.join("; "));
    }

    Ok(copied)
}

enum FfmpegExecOutcome {
    Success,
    Cancelled,
    Failed(String),
}

async fn run_ffmpeg_with_progress<F>(
    ffmpeg_path: &str,
    args: &[String],
    working_dir: Option<&Path>,
    cancel_flag: &Arc<AtomicBool>,
    active_pid: &Arc<Mutex<Option<u32>>>,
    mut on_tick: F,
) -> FfmpegExecOutcome
where
    F: FnMut(u64, Option<f64>, Option<f64>, Option<u64>, bool) + Send,
{
    let mut cmd = Command::new(ffmpeg_path);
    apply_no_window(&mut cmd);
    if let Some(cwd) = working_dir {
        let clean = strip_verbatim_prefix(cwd);
        if clean.to_string_lossy().len() < 258 {
            cmd.current_dir(clean);
        } else {
            cmd.current_dir(cwd);
        }
    }
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return FfmpegExecOutcome::Failed(format!(
                "Failed spawning ffmpeg ({}): {}",
                ffmpeg_path, e
            ))
        }
    };

    if let Ok(mut pid_guard) = active_pid.lock() {
        *pid_guard = child.id();
    }

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let stderr_handle = tokio::spawn(async move {
        let mut tail = String::new();
        if let Some(mut err_stream) = stderr {
            let mut buf = [0u8; 4096];
            while let Ok(n) = err_stream.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                let chunk = String::from_utf8_lossy(&buf[..n]);
                tail.push_str(&chunk);
                if tail.len() > 8192 {
                    let drop_idx = tail.len() - 4096;
                    let safe_idx = tail
                        .char_indices()
                        .find(|(i, _)| *i >= drop_idx)
                        .map(|(i, _)| i)
                        .unwrap_or(0);
                    tail.drain(..safe_idx);
                }
            }
        }
        tail
    });

    if let Some(out_stream) = stdout {
        let mut lines = BufReader::new(out_stream).lines();
        let mut cur_fps: Option<f64> = None;
        let mut cur_speed: Option<f64> = None;
        let mut cur_out_us: u64 = 0;
        let mut cur_size: Option<u64> = None;
        let mut last_emit = Instant::now();

        loop {
            if cancel_flag.load(Ordering::Relaxed) {
                let _ = child.kill().await;
                let _ = child.wait().await;
                if let Ok(mut pid_guard) = active_pid.lock() {
                    *pid_guard = None;
                }
                let _ = stderr_handle.await;
                return FfmpegExecOutcome::Cancelled;
            }

            let line_res =
                tokio::time::timeout(Duration::from_millis(300), lines.next_line()).await;
            match line_res {
                Ok(Ok(Some(line))) => {
                    if let Some((k, v)) = line.split_once('=') {
                        let v = v.trim();
                        match k.trim() {
                            "fps" => cur_fps = v.parse::<f64>().ok().filter(|x| *x >= 0.0),
                            "speed" => {
                                cur_speed = v
                                    .trim_end_matches('x')
                                    .parse::<f64>()
                                    .ok()
                                    .filter(|x| *x > 0.0)
                            }
                            "total_size" => cur_size = v.parse::<u64>().ok(),
                            "out_time_us" => {
                                if let Ok(us) = v.parse::<u64>() {
                                    cur_out_us = us;
                                }
                            }
                            "progress" => {
                                let is_end = v == "end";
                                if is_end || last_emit.elapsed() >= Duration::from_millis(500) {
                                    last_emit = Instant::now();
                                    on_tick(cur_out_us, cur_fps, cur_speed, cur_size, is_end);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Ok(Ok(None)) => break,
                Ok(Err(_)) => break,
                Err(_) => continue,
            }
        }
    }

    if cancel_flag.load(Ordering::Relaxed) {
        let _ = child.kill().await;
        let _ = child.wait().await;
        if let Ok(mut pid_guard) = active_pid.lock() {
            *pid_guard = None;
        }
        let _ = stderr_handle.await;
        return FfmpegExecOutcome::Cancelled;
    }

    let status = match child.wait().await {
        Ok(s) => s,
        Err(e) => {
            if let Ok(mut pid_guard) = active_pid.lock() {
                *pid_guard = None;
            }
            return FfmpegExecOutcome::Failed(format!("Failed waiting for ffmpeg: {}", e));
        }
    };

    if let Ok(mut pid_guard) = active_pid.lock() {
        *pid_guard = None;
    }

    let stderr_tail = stderr_handle.await.unwrap_or_default();
    if !status.success() {
        let summary = stderr_tail
            .lines()
            .rev()
            .take(8)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(" | ");
        return FfmpegExecOutcome::Failed(format!(
            "ffmpeg exited with {:?}: {}",
            status.code(),
            summary
        ));
    }

    FfmpegExecOutcome::Success
}

fn parse_segments_csv(csv_path: &Path) -> Result<Vec<(String, f64, f64)>, String> {
    let raw = fs::read_to_string(csv_path)
        .map_err(|e| format!("Failed reading segment list {:?}: {}", csv_path, e))?;
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parts: Vec<&str> = trimmed.split(',').collect();
        if parts.len() < 3 {
            continue;
        }
        let fname = Path::new(parts[0].trim())
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(parts[0].trim())
            .to_string();
        let start = parts[1].trim().parse::<f64>().unwrap_or(0.0);
        let end = parts[2].trim().parse::<f64>().unwrap_or(start);
        out.push((fname, start, end));
    }
    Ok(out)
}

pub fn publish_with_approval(
    tmp: &Path,
    dst: &Path,
    approval: Option<&OverwriteApproval>,
) -> Result<(), String> {
    let ext_dst = to_extended_win_path(dst);
    if !ext_dst.exists() {
        return atomic_publish_file(tmp, dst, false);
    }
    let Some(app) = approval else {
        return Err(format!(
            "Destination file {:?} already exists without overwrite approval; refusing to overwrite",
            dst
        ));
    };
    if normalize_path(dst) != app.target_path {
        return Err(format!(
            "Destination path {:?} does not match approved overwrite target {}",
            dst, app.target_path
        ));
    }
    let Some((cur_size, cur_mtime)) = source_file_stamp(dst) else {
        return Err(format!("Could not stat existing destination {:?}", dst));
    };
    let cur_fp = file_fingerprint(dst).unwrap_or_default();
    if cur_size != app.expected_size
        || cur_mtime != app.expected_mtime_secs
        || cur_fp != app.expected_fingerprint
    {
        return Err(format!(
            "Destination file {:?} changed after overwrite approval; refusing to overwrite",
            dst
        ));
    }
    atomic_publish_file(tmp, dst, true)
}

async fn verify_source_ready_for_publish(
    src: &Path,
    expected_stamp: (u64, u64),
    expected_fingerprint: Option<&str>,
) -> Result<(), String> {
    if is_temp_or_incomplete_name(src) {
        return Err(format!(
            "Source {:?} gained an incomplete download marker during processing",
            src
        ));
    }
    if !file_is_readable_unlocked(src) {
        return Err(format!(
            "Source {:?} is currently locked by an active writer",
            src
        ));
    }
    let current = source_file_stamp(src)
        .ok_or_else(|| format!("Source file {:?} disappeared before publish", src))?;
    if current != expected_stamp {
        return Err(format!(
            "Source file {:?} changed on disk during encoding (size/mtime mismatch)",
            src
        ));
    }
    if let Some(exp_fp) = expected_fingerprint {
        let cur_fp = file_fingerprint(src).unwrap_or_default();
        if cur_fp != exp_fp {
            return Err(format!(
                "Source file {:?} content changed during encoding",
                src
            ));
        }
    }
    Ok(())
}

async fn run_chunked_job<F>(
    src: &Path,
    dst: &Path,
    cfg: &AppConfig,
    probe: &ProbeInfo,
    initial_stamp: (u64, u64),
    initial_fingerprint: Option<&str>,
    overwrite_approval: Option<&OverwriteApproval>,
    synced_digests: &mut HashMap<String, String>,
    cancel_flag: Arc<AtomicBool>,
    active_pid: Arc<Mutex<Option<u32>>>,
    on_progress: &mut F,
) -> Option<JobOutcome>
where
    F: FnMut(JobProgressUpdate) + Send,
{
    let total_dur = probe.video_duration_secs.or(probe.duration_secs)?;
    let (src_size, src_mtime) = initial_stamp;

    let sig = encoding_signature(cfg);
    let task_key = crate::cache::compute_task_key(src, src_size, src_mtime, &sig);
    let task_dir = task_cache_dir_for_source(src, dst);
    let ext_task_dir = to_extended_win_path(&task_dir);

    let mut manifest_opt =
        prepare_valid_manifest(&task_dir, &task_key, src, &sig, src_size, src_mtime);

    let needs_split = match &manifest_opt {
        None => true,
        Some(m) => {
            m.chunks.is_empty()
                || m.chunks
                    .iter()
                    .any(|c| !c.completed && !ext_task_dir.join(&c.src_file).is_file())
        }
    };

    if needs_split {
        if cancel_flag.load(Ordering::Relaxed) {
            return Some(JobOutcome::Cancelled);
        }
        if let Err(e) = ensure_task_cache_dir(&task_dir) {
            return Some(JobOutcome::Failed(e));
        }

        let prev_chunks: HashMap<usize, (f64, f64, f64, u64)> = manifest_opt
            .as_ref()
            .map(|m| {
                m.chunks
                    .iter()
                    .filter_map(|c| {
                        let expected_len = c.output_size?;
                        if !c.completed || expected_len == 0 {
                            return None;
                        }
                        let meta = fs::metadata(ext_task_dir.join(&c.enc_file)).ok()?;
                        if meta.is_file() && meta.len() == expected_len {
                            Some((
                                c.index,
                                (c.start_secs, c.end_secs, c.duration_secs, expected_len),
                            ))
                        } else {
                            None
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();

        on_progress(JobProgressUpdate {
            status: JobStatus::Encoding,
            source_codec: probe.video_codec.clone(),
            duration_secs: probe.duration_secs,
            progress_pct: 0.0,
            fps: None,
            speed: None,
            eta_secs: None,
            output_size: None,
            chunks_done: None,
            chunks_total: None,
            chunk_committed: false,
            detail_override: Some("Splitting source into resumable chunks...".to_string()),
        });

        let csv_path = ext_task_dir.join("segments.csv");
        let split_args = vec![
            "-hide_banner".to_string(),
            "-y".to_string(),
            "-nostdin".to_string(),
            "-i".to_string(),
            abs_ffmpeg_path(src),
            "-map".to_string(),
            "0:v:0".to_string(),
            "-c:v".to_string(),
            "copy".to_string(),
            "-f".to_string(),
            "segment".to_string(),
            "-segment_time".to_string(),
            cfg.chunk_duration_secs.to_string(),
            "-reset_timestamps".to_string(),
            "1".to_string(),
            "-segment_list".to_string(),
            "segments.csv".to_string(),
            "-segment_list_type".to_string(),
            "csv".to_string(),
            "-progress".to_string(),
            "pipe:1".to_string(),
            "-nostats".to_string(),
            "src_%05d.mkv".to_string(),
        ];

        match run_ffmpeg_with_progress(
            &cfg.ffmpeg_path,
            &split_args,
            Some(&ext_task_dir),
            &cancel_flag,
            &active_pid,
            |_, _, _, _, _| {},
        )
        .await
        {
            FfmpegExecOutcome::Cancelled => return Some(JobOutcome::Cancelled),
            FfmpegExecOutcome::Failed(e) => {
                remove_task_cache_for_source(src, dst);
                return Some(JobOutcome::Failed(format!("Segment split failed: {}", e)));
            }
            FfmpegExecOutcome::Success => {}
        }

        let segments = match parse_segments_csv(&csv_path) {
            Ok(s) => s,
            Err(e) => {
                remove_task_cache_for_source(src, dst);
                return Some(JobOutcome::Failed(e));
            }
        };

        if segments.len() <= 1 {
            // Single keyframe segment or short clip: remove segment artifacts and use single-pass path cleanly
            if let Ok(rd) = fs::read_dir(&ext_task_dir) {
                for entry in rd.flatten() {
                    let p = entry.path();
                    if let Some(n) = p.file_name().and_then(|s| s.to_str()) {
                        if n.starts_with("src_") || n == "segments.csv" || n == "manifest.json" {
                            let _ = fs::remove_file(p);
                        }
                    }
                }
            }
            return None;
        }

        let mut chunks = Vec::with_capacity(segments.len());
        let mut reused_enc_names = HashSet::new();
        for (idx, (src_file, start, end)) in segments.into_iter().enumerate() {
            let dur = (end - start).max(0.05);
            let enc_file = format!("enc_{:05}.mkv", idx);
            let enc_path = ext_task_dir.join(&enc_file);
            let mut reused_len = None;
            if let Some(&(p_start, p_end, p_dur, p_len)) = prev_chunks.get(&idx) {
                let bounds_match = (p_start - start).abs() <= 0.05
                    && (p_end - end).abs() <= 0.05
                    && (p_dur - dur).abs() <= 0.05;
                if bounds_match {
                    if let Ok(meta) = fs::metadata(&enc_path) {
                        if meta.is_file() && meta.len() == p_len {
                            reused_len = Some(p_len);
                        }
                    }
                }
            }
            let reused = reused_len.is_some();
            if reused {
                reused_enc_names.insert(enc_file.clone());
                let _ = fs::remove_file(ext_task_dir.join(&src_file));
            } else {
                let _ = fs::remove_file(&enc_path);
            }
            chunks.push(ChunkEntry {
                index: idx,
                src_file,
                enc_file,
                start_secs: start,
                end_secs: end,
                duration_secs: dur,
                completed: reused,
                output_size: reused_len,
            });
        }

        // Remove any orphaned encoded chunks from an incompatible prior split
        if let Ok(rd) = fs::read_dir(&ext_task_dir) {
            for entry in rd.flatten() {
                let p = entry.path();
                if let Some(n) = p.file_name().and_then(|s| s.to_str()) {
                    if n.starts_with("enc_") && n.ends_with(".mkv") && !reused_enc_names.contains(n)
                    {
                        let _ = fs::remove_file(p);
                    }
                }
            }
        }

        let (prev_audio, prev_audio_size) = manifest_opt
            .as_ref()
            .and_then(|m| {
                if m.audio_done {
                    let f = m.audio_file.as_ref()?;
                    let sz = m.audio_size?;
                    let ok = fs::metadata(ext_task_dir.join(f))
                        .map(|meta| meta.is_file() && meta.len() == sz && sz > 0)
                        .unwrap_or(false);
                    if ok {
                        Some((Some(f.clone()), Some(sz)))
                    } else {
                        None
                    }
                } else {
                    None
                }
            })
            .unwrap_or((None, None));

        let mut manifest = TaskManifest {
            app_marker: CACHE_APP_MARKER.to_string(),
            version: MANIFEST_VERSION,
            task_key,
            source_path: src.to_string_lossy().to_string(),
            source_size: src_size,
            source_mtime_secs: src_mtime,
            encoding_signature: sig.clone(),
            duration_secs: total_dur,
            has_audio: probe.audio_count > 0,
            has_embedded_subs: !probe.sub_codecs.is_empty(),
            stage: TaskStage::EncodingChunks,
            chunks,
            audio_file: prev_audio,
            audio_size: prev_audio_size,
            audio_done: prev_audio_size.is_some(),
            updated_at: String::new(),
        };
        if let Err(e) = save_manifest(&task_dir, &mut manifest) {
            return Some(JobOutcome::Failed(e));
        }
        manifest_opt = Some(manifest);
    }

    let mut manifest = manifest_opt.unwrap();
    let total_chunks = manifest.chunks.len();

    // Stage 2: Encode each pending chunk
    for idx in 0..total_chunks {
        if manifest.chunks[idx].completed {
            continue;
        }
        if cancel_flag.load(Ordering::Relaxed) {
            return Some(JobOutcome::Cancelled);
        }

        let done_count: usize = manifest.chunks.iter().filter(|c| c.completed).count();
        let done_dur: f64 = manifest
            .chunks
            .iter()
            .filter(|c| c.completed)
            .map(|c| c.duration_secs)
            .sum();
        let done_bytes: u64 = manifest
            .chunks
            .iter()
            .filter(|c| c.completed)
            .filter_map(|c| c.output_size)
            .sum();

        let src_chunk_name = manifest.chunks[idx].src_file.clone();
        let src_chunk_path = ext_task_dir.join(&src_chunk_name);
        let enc_tmp_name = format!("enc_{:05}.tmp.mkv", idx);
        let enc_tmp_path = ext_task_dir.join(&enc_tmp_name);
        let enc_final_path = ext_task_dir.join(&manifest.chunks[idx].enc_file);
        let _ = fs::remove_file(&enc_tmp_path);

        let mut chunk_args = vec![
            "-hide_banner".to_string(),
            "-y".to_string(),
            "-nostdin".to_string(),
            "-i".to_string(),
            src_chunk_name.clone(),
            "-map".to_string(),
            "0:v:0".to_string(),
            "-an".to_string(),
            "-sn".to_string(),
            "-dn".to_string(),
        ];
        push_video_encode_args(&mut chunk_args, cfg, probe);
        chunk_args.extend([
            "-progress".into(),
            "pipe:1".into(),
            "-nostats".into(),
            enc_tmp_name.clone(),
        ]);

        let chunk_dur = manifest.chunks[idx].duration_secs;
        let exec_res = run_ffmpeg_with_progress(
            &cfg.ffmpeg_path,
            &chunk_args,
            Some(&ext_task_dir),
            &cancel_flag,
            &active_pid,
            |out_us, fps, speed, cur_sz, is_end| {
                let chunk_elapsed = (out_us as f64 / 1_000_000.0).min(chunk_dur);
                let total_elapsed = done_dur + if is_end { chunk_dur } else { chunk_elapsed };
                let pct = ((total_elapsed / total_dur) * 98.0).clamp(0.0, 98.0);
                let eta = speed.and_then(|spd| {
                    if spd > 0.0 {
                        Some(((total_dur - total_elapsed).max(0.0) / spd).round() as u64)
                    } else {
                        None
                    }
                });
                on_progress(JobProgressUpdate {
                    status: JobStatus::Encoding,
                    source_codec: probe.video_codec.clone(),
                    duration_secs: probe.duration_secs,
                    progress_pct: pct,
                    fps,
                    speed,
                    eta_secs: eta,
                    output_size: Some(done_bytes + cur_sz.unwrap_or(0)),
                    chunks_done: Some(done_count),
                    chunks_total: Some(total_chunks),
                    chunk_committed: false,
                    detail_override: None,
                });
            },
        )
        .await;

        match exec_res {
            FfmpegExecOutcome::Cancelled => {
                let _ = fs::remove_file(&enc_tmp_path);
                return Some(JobOutcome::Cancelled);
            }
            FfmpegExecOutcome::Failed(e) => {
                let _ = fs::remove_file(&enc_tmp_path);
                return Some(JobOutcome::Failed(format!("Chunk {} failed: {}", idx, e)));
            }
            FfmpegExecOutcome::Success => {}
        }

        let chunk_size = fs::metadata(&enc_tmp_path).map(|m| m.len()).unwrap_or(0);
        if chunk_size == 0 {
            let _ = fs::remove_file(&enc_tmp_path);
            return Some(JobOutcome::Failed(format!(
                "Chunk {} produced empty output",
                idx
            )));
        }

        if let Err(e) = atomic_replace_file(&enc_tmp_path, &enc_final_path) {
            let _ = fs::remove_file(&enc_tmp_path);
            return Some(JobOutcome::Failed(format!(
                "Failed finalizing chunk {}: {}",
                idx, e
            )));
        }
        let _ = fs::remove_file(&src_chunk_path);

        manifest.chunks[idx].completed = true;
        manifest.chunks[idx].output_size = Some(chunk_size);
        if let Err(e) = save_manifest(&task_dir, &mut manifest) {
            return Some(JobOutcome::Failed(e));
        }

        let new_done = manifest.chunks.iter().filter(|c| c.completed).count();
        let new_done_dur: f64 = manifest
            .chunks
            .iter()
            .filter(|c| c.completed)
            .map(|c| c.duration_secs)
            .sum();
        let new_done_bytes: u64 = manifest
            .chunks
            .iter()
            .filter(|c| c.completed)
            .filter_map(|c| c.output_size)
            .sum();
        on_progress(JobProgressUpdate {
            status: JobStatus::Encoding,
            source_codec: probe.video_codec.clone(),
            duration_secs: probe.duration_secs,
            progress_pct: ((new_done_dur / total_dur) * 98.0).clamp(0.0, 98.0),
            fps: None,
            speed: None,
            eta_secs: None,
            output_size: Some(new_done_bytes),
            chunks_done: Some(new_done),
            chunks_total: Some(total_chunks),
            chunk_committed: true,
            detail_override: None,
        });
    }

    // Stage 3: Audio transcode (once, cached in task_dir)
    if probe.audio_count > 0 && cfg.audio_codec != "copy" && !manifest.audio_done {
        if cancel_flag.load(Ordering::Relaxed) {
            return Some(JobOutcome::Cancelled);
        }
        manifest.stage = TaskStage::EncodingAudio;
        let _ = save_manifest(&task_dir, &mut manifest);

        on_progress(JobProgressUpdate {
            status: JobStatus::Encoding,
            source_codec: probe.video_codec.clone(),
            duration_secs: probe.duration_secs,
            progress_pct: 98.5,
            fps: None,
            speed: None,
            eta_secs: None,
            output_size: None,
            chunks_done: Some(total_chunks),
            chunks_total: Some(total_chunks),
            chunk_committed: false,
            detail_override: Some("Encoding audio stream...".to_string()),
        });

        let use_m4a = cfg.container == "mp4" && cfg.audio_codec != "libopus";
        let audio_fname = if use_m4a { "audio.m4a" } else { "audio.mka" };
        let audio_tmp_name = if use_m4a {
            "audio.tmp.m4a"
        } else {
            "audio.tmp.mka"
        };
        let audio_tmp = ext_task_dir.join(audio_tmp_name);
        let audio_final = ext_task_dir.join(audio_fname);
        let _ = fs::remove_file(&audio_tmp);

        let mut audio_args = vec![
            "-hide_banner".to_string(),
            "-y".to_string(),
            "-nostdin".to_string(),
            "-i".to_string(),
            abs_ffmpeg_path(src),
            "-map".to_string(),
            "0:a".to_string(),
            "-vn".to_string(),
            "-sn".to_string(),
            "-dn".to_string(),
            "-c:a".to_string(),
            cfg.audio_codec.clone(),
            "-b:a".to_string(),
            cfg.audio_bitrate.clone(),
        ];
        if cfg.downmix_stereo {
            audio_args.extend(["-ac".into(), "2".into()]);
        }
        audio_args.extend([
            "-progress".into(),
            "pipe:1".into(),
            "-nostats".into(),
            audio_tmp_name.to_string(),
        ]);

        match run_ffmpeg_with_progress(
            &cfg.ffmpeg_path,
            &audio_args,
            Some(&ext_task_dir),
            &cancel_flag,
            &active_pid,
            |_, _, _, _, _| {},
        )
        .await
        {
            FfmpegExecOutcome::Cancelled => {
                let _ = fs::remove_file(&audio_tmp);
                return Some(JobOutcome::Cancelled);
            }
            FfmpegExecOutcome::Failed(e) => {
                let _ = fs::remove_file(&audio_tmp);
                return Some(JobOutcome::Failed(format!("Audio encode failed: {}", e)));
            }
            FfmpegExecOutcome::Success => {}
        }

        let audio_size = fs::metadata(&audio_tmp).map(|m| m.len()).unwrap_or(0);
        if audio_size == 0 {
            let _ = fs::remove_file(&audio_tmp);
            return Some(JobOutcome::Failed("Audio encode produced empty output".to_string()));
        }

        if let Err(e) = atomic_replace_file(&audio_tmp, &audio_final) {
            let _ = fs::remove_file(&audio_tmp);
            return Some(JobOutcome::Failed(format!(
                "Failed finalizing audio track: {}",
                e
            )));
        }

        manifest.audio_file = Some(audio_fname.to_string());
        manifest.audio_size = Some(audio_size);
        manifest.audio_done = true;
        if let Err(e) = save_manifest(&task_dir, &mut manifest) {
            return Some(JobOutcome::Failed(e));
        }
    }

    // Stage 4: Stream-copy mux (with working_dir=task_dir & `-i concat.txt` for `#`-path safety) + validate + atomic publish + cache cleanup
    if cancel_flag.load(Ordering::Relaxed) {
        return Some(JobOutcome::Cancelled);
    }
    manifest.stage = TaskStage::Muxing;
    let _ = save_manifest(&task_dir, &mut manifest);

    on_progress(JobProgressUpdate {
        status: JobStatus::Encoding,
        source_codec: probe.video_codec.clone(),
        duration_secs: probe.duration_secs,
        progress_pct: 99.2,
        fps: None,
        speed: None,
        eta_secs: Some(1),
        output_size: None,
        chunks_done: Some(total_chunks),
        chunks_total: Some(total_chunks),
        chunk_committed: false,
        detail_override: Some("Muxing final AV1 file...".to_string()),
    });

    let concat_path = ext_task_dir.join("concat.txt");
    let mut concat_body = String::new();
    for chunk in &manifest.chunks {
        let escaped = chunk.enc_file.replace('\'', "'\\''");
        concat_body.push_str(&format!("file '{}'\n", escaped));
    }
    if let Err(e) = fs::write(&concat_path, concat_body) {
        return Some(JobOutcome::Failed(format!(
            "Failed writing concat list: {}",
            e
        )));
    }

    let tmp_out = make_staging_output_path(&task_dir, &cfg.container);
    let ext_tmp_out = to_extended_win_path(&tmp_out);
    let tmp_out_name = tmp_out
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("stage.mkv")
        .to_string();
    let _ = fs::remove_file(&ext_tmp_out);

    let mut mux_args = vec![
        "-hide_banner".to_string(),
        "-y".to_string(),
        "-nostdin".to_string(),
        "-f".to_string(),
        "concat".to_string(),
        "-safe".to_string(),
        "0".to_string(),
        "-i".to_string(),
        "concat.txt".to_string(),
        "-i".to_string(),
        abs_ffmpeg_path(src),
    ];

    let has_cached_audio = manifest
        .audio_file
        .as_ref()
        .map(|f| ext_task_dir.join(f).is_file())
        .unwrap_or(false);
    if let Some(ref af) = manifest.audio_file {
        if has_cached_audio {
            mux_args.push("-i".into());
            mux_args.push(af.clone());
        }
    }

    mux_args.extend(["-map".into(), "0:v:0".into()]);
    if has_cached_audio {
        mux_args.extend(["-map".into(), "2:a?".into()]);
    } else if probe.audio_count > 0 {
        mux_args.extend(["-map".into(), "1:a?".into()]);
    }

    let (retained_subs, dropped_sub_codecs) =
        push_subtitle_args(&mut mux_args, &cfg.container, probe, 1);

    mux_args.extend([
        "-map_chapters".into(),
        "1".into(),
        "-c:v".into(),
        "copy".into(),
        "-c:a".into(),
        "copy".into(),
    ]);

    if cfg.container == "mp4" {
        mux_args.extend(["-movflags".into(), "+faststart".into()]);
    }

    mux_args.extend([
        "-progress".into(),
        "pipe:1".into(),
        "-nostats".into(),
        tmp_out_name,
    ]);

    match run_ffmpeg_with_progress(
        &cfg.ffmpeg_path,
        &mux_args,
        Some(&ext_task_dir),
        &cancel_flag,
        &active_pid,
        |_, _, _, _, _| {},
    )
    .await
    {
        FfmpegExecOutcome::Cancelled => {
            let _ = fs::remove_file(&ext_tmp_out);
            return Some(JobOutcome::Cancelled);
        }
        FfmpegExecOutcome::Failed(e) => {
            let _ = fs::remove_file(&ext_tmp_out);
            return Some(JobOutcome::Failed(format!("Muxing failed: {}", e)));
        }
        FfmpegExecOutcome::Success => {}
    }

    let out_probe =
        match validate_encoded_output(&cfg.ffprobe_path, src, probe, &tmp_out, true).await {
            Ok(p) => p,
            Err(e) => {
                let _ = fs::remove_file(&ext_tmp_out);
                return Some(JobOutcome::Failed(format!("Output validation failed: {}", e)));
            }
        };

    if let Err(e) =
        verify_source_ready_for_publish(src, initial_stamp, initial_fingerprint).await
    {
        let _ = fs::remove_file(&ext_tmp_out);
        return Some(JobOutcome::Failed(e));
    }

    if let Err(e) = publish_with_approval(&tmp_out, dst, overwrite_approval) {
        let _ = fs::remove_file(&ext_tmp_out);
        return Some(JobOutcome::Failed(format!(
            "Failed publishing output {:?}: {}",
            dst, e
        )));
    }

    // Video succeeded and is atomically published: remove task cache now
    remove_task_cache_for_source(src, dst);

    let (out_size, out_mtime) = source_file_stamp(dst).unwrap_or((0, 0));
    let out_fp = file_fingerprint(dst);
    let has_retained_subs = retained_subs > 0;
    let measured_dur = out_probe.video_duration_secs.or(out_probe.duration_secs);

    match sync_sidecar_subtitles(src, dst, has_retained_subs, cfg, synced_digests) {
        Ok(copied_subtitles) => Some(JobOutcome::Completed {
            output_size: out_size,
            output_mtime_secs: Some(out_mtime),
            output_fingerprint: out_fp,
            encoding_signature: sig,
            source_mtime_secs: src_mtime,
            source_fingerprint: initial_fingerprint.map(|s| s.to_string()),
            source_codec: probe.video_codec.clone(),
            duration_secs: measured_dur,
            output_codec: out_probe.video_codec.clone(),
            copied_subtitles,
            was_copy: false,
            has_embedded_subs: has_retained_subs,
            updated_sidecar_digests: synced_digests.clone(),
            dropped_sub_codecs,
        }),
        Err(err) => Some(JobOutcome::SubtitleFailed {
            error: err,
            output_size: out_size,
            output_mtime_secs: Some(out_mtime),
            output_fingerprint: out_fp,
            encoding_signature: sig,
            source_mtime_secs: src_mtime,
            source_fingerprint: initial_fingerprint.map(|s| s.to_string()),
            source_codec: probe.video_codec.clone(),
            duration_secs: measured_dur,
            output_codec: out_probe.video_codec.clone(),
            updated_sidecar_digests: synced_digests.clone(),
            dropped_sub_codecs,
        }),
    }
}

pub async fn run_job<F>(
    job: &Job,
    cfg: &AppConfig,
    cancel_flag: Arc<AtomicBool>,
    active_pid: Arc<Mutex<Option<u32>>>,
    mut on_progress: F,
) -> JobOutcome
where
    F: FnMut(JobProgressUpdate) + Send,
{
    let src = PathBuf::from(&job.source_path);
    let dst = PathBuf::from(&job.output_path);

    if let Some((_, expected_dst)) = compute_mirrored_output_path(
        Path::new(&cfg.source_dir),
        Path::new(&cfg.output_dir),
        &src,
        &cfg.container,
    ) {
        if normalize_path(&expected_dst) != normalize_path(&dst) {
            return JobOutcome::Failed(format!(
                "Queued destination {:?} does not match current config target {:?}; rescan required",
                dst, expected_dst
            ));
        }
    } else if !cfg.source_dir.trim().is_empty() && !cfg.output_dir.trim().is_empty() {
        return JobOutcome::Failed(
            "Queued source is outside current configured source directory; rescan required"
                .to_string(),
        );
    }

    if is_temp_or_incomplete_name(&src) {
        return JobOutcome::Failed(
            "Source file has an incomplete download marker (.!qB/.part/.crdownload/.tmp)"
                .to_string(),
        );
    }
    if !file_is_readable_unlocked(&src) {
        return JobOutcome::Failed(
            "Source file is currently locked by an active writer".to_string(),
        );
    }
    let Some(initial_stamp) = source_file_stamp(&src) else {
        return JobOutcome::Failed("Source file not found or unreadable".to_string());
    };
    if !job.subtitle_retry_pending && job.source_size > 0 {
        if initial_stamp.0 != job.source_size
            || (job.source_mtime_secs.is_some()
                && job.source_mtime_secs != Some(initial_stamp.1))
        {
            return JobOutcome::Failed(
                "Source file changed on disk before encoding started; rescanning for stability"
                    .to_string(),
            );
        }
    }
    let initial_fingerprint = file_fingerprint(&src);

    if let Err(e) = check_ffmpeg_path_len(&src, "Source") {
        return JobOutcome::Failed(e);
    }

    let probe = match probe_video(&cfg.ffprobe_path, &src).await {
        Ok(p) => p,
        Err(e) => return JobOutcome::Failed(e),
    };

    let sig = encoding_signature(cfg);
    let mut synced_digests = job.synced_sidecar_digests.clone();

    // If a verified output already exists and only subtitle sync previously failed, retry subtitles without re-encoding video
    if job.subtitle_retry_pending || job.subtitle_error.is_some() {
        let v_src_ok = match (job.verified_source_size, job.verified_source_mtime_secs) {
            (Some(sz), Some(mt)) => sz == initial_stamp.0 && mt == initial_stamp.1,
            _ => job.source_size == initial_stamp.0 && job.source_mtime_secs == Some(initial_stamp.1),
        };
        if v_src_ok {
            if let Some((dst_size, dst_mtime)) = source_file_stamp(&dst) {
                let dst_fp_ok = job
                    .verified_output_fingerprint
                    .as_ref()
                    .map(|exp| file_fingerprint(&dst).as_deref() == Some(exp.as_str()))
                    .unwrap_or(true);
                if job.verified_output_size == Some(dst_size)
                    && job.verified_output_mtime_secs == Some(dst_mtime)
                    && dst_fp_ok
                {
                    if let Ok(out_probe) = probe_video(&cfg.ffprobe_path, &dst).await {
                        let has_retained = !out_probe.sub_codecs.is_empty();
                        let measured_dur = out_probe.video_duration_secs.or(out_probe.duration_secs);
                        return match sync_sidecar_subtitles(
                            &src,
                            &dst,
                            has_retained,
                            cfg,
                            &mut synced_digests,
                        ) {
                            Ok(copied_subtitles) => JobOutcome::Completed {
                                output_size: dst_size,
                                output_mtime_secs: Some(dst_mtime),
                                output_fingerprint: file_fingerprint(&dst),
                                encoding_signature: job
                                    .verified_encoding_signature
                                    .clone()
                                    .unwrap_or_else(|| sig.clone()),
                                source_mtime_secs: initial_stamp.1,
                                source_fingerprint: initial_fingerprint.clone(),
                                source_codec: probe.video_codec.clone(),
                                duration_secs: measured_dur,
                                output_codec: out_probe.video_codec.clone(),
                                copied_subtitles,
                                was_copy: false,
                                has_embedded_subs: has_retained,
                                updated_sidecar_digests: synced_digests,
                                dropped_sub_codecs: Vec::new(),
                            },
                            Err(err) => JobOutcome::SubtitleFailed {
                                error: err,
                                output_size: dst_size,
                                output_mtime_secs: Some(dst_mtime),
                                output_fingerprint: file_fingerprint(&dst),
                                encoding_signature: job
                                    .verified_encoding_signature
                                    .clone()
                                    .unwrap_or_else(|| sig.clone()),
                                source_mtime_secs: initial_stamp.1,
                                source_fingerprint: initial_fingerprint.clone(),
                                source_codec: probe.video_codec.clone(),
                                duration_secs: measured_dur,
                                output_codec: out_probe.video_codec.clone(),
                                updated_sidecar_digests: synced_digests,
                                dropped_sub_codecs: Vec::new(),
                            },
                        };
                    }
                }
            }
        }
    }

    let is_av1 = probe
        .video_codec
        .as_deref()
        .map(|c| c.eq_ignore_ascii_case("av1"))
        .unwrap_or(false);

    if let Some(parent) = dst.parent() {
        let ext_parent = to_extended_win_path(parent);
        if let Err(e) = fs::create_dir_all(&ext_parent) {
            return JobOutcome::Failed(format!("Failed creating output folder {:?}: {}", parent, e));
        }
    }

    let task_dir = task_cache_dir_for_source(&src, &dst);
    let ext_task_dir = to_extended_win_path(&task_dir);

    if is_av1 {
        match cfg.already_av1_action.as_str() {
            "skip" => {
                let has_any_subs = !probe.sub_codecs.is_empty();
                let (copied_subs, sub_err) = match sync_sidecar_subtitles(
                    &src,
                    &dst,
                    has_any_subs,
                    cfg,
                    &mut synced_digests,
                ) {
                    Ok(n) => (n, None),
                    Err(e) => (0, Some(e)),
                };
                if let Some(e) = sub_err {
                    return JobOutcome::Failed(e);
                }
                remove_task_cache_for_source(&src, &dst);
                return JobOutcome::Skipped {
                    reason: "Source video is already AV1".to_string(),
                    source_codec: probe.video_codec,
                    source_size: initial_stamp.0,
                    source_mtime_secs: initial_stamp.1,
                    duration_secs: probe.duration_secs,
                    copied_subtitles: copied_subs,
                    updated_sidecar_digests: synced_digests,
                };
            }
            "copy" => {
                if cancel_flag.load(Ordering::Relaxed) {
                    return JobOutcome::Cancelled;
                }
                if let Err(e) = ensure_task_cache_dir(&task_dir) {
                    return JobOutcome::Failed(e);
                }
                let tmp = make_staging_output_path(&task_dir, &cfg.container);
                let ext_tmp = to_extended_win_path(&tmp);
                let tmp_name = tmp
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("stage.mkv")
                    .to_string();
                let _ = fs::remove_file(&ext_tmp);

                let exact_container =
                    source_container_matches(probe.format_name.as_deref(), &src, &cfg.container);
                let mut dropped_sub_codecs = Vec::new();
                let retained_subs;

                if exact_container {
                    if let Err(e) = tokio::fs::copy(&to_extended_win_path(&src), &ext_tmp).await {
                        let _ = tokio::fs::remove_file(&ext_tmp).await;
                        remove_task_cache_for_source(&src, &dst);
                        return JobOutcome::Failed(format!("Failed copying AV1 source: {}", e));
                    }
                    retained_subs = probe.sub_codecs.len();
                } else {
                    let mut remux_args = vec![
                        "-hide_banner".to_string(),
                        "-y".to_string(),
                        "-nostdin".to_string(),
                        "-i".to_string(),
                        abs_ffmpeg_path(&src),
                        "-map".to_string(),
                        "0:v:0".to_string(),
                        "-map".to_string(),
                        "0:a?".to_string(),
                    ];
                    let (ret, drop_list) =
                        push_subtitle_args(&mut remux_args, &cfg.container, &probe, 0);
                    retained_subs = ret;
                    dropped_sub_codecs = drop_list;
                    remux_args.extend([
                        "-map_chapters".into(),
                        "0".into(),
                        "-c:v".into(),
                        "copy".into(),
                        "-c:a".into(),
                        "copy".into(),
                    ]);
                    if cfg.container == "mp4" {
                        remux_args.extend(["-movflags".into(), "+faststart".into()]);
                    }
                    remux_args.extend([
                        "-progress".into(),
                        "pipe:1".into(),
                        "-nostats".into(),
                        tmp_name,
                    ]);

                    match run_ffmpeg_with_progress(
                        &cfg.ffmpeg_path,
                        &remux_args,
                        Some(&ext_task_dir),
                        &cancel_flag,
                        &active_pid,
                        |_, _, _, _, _| {},
                    )
                    .await
                    {
                        FfmpegExecOutcome::Cancelled => {
                            let _ = fs::remove_file(&ext_tmp);
                            remove_task_cache_for_source(&src, &dst);
                            return JobOutcome::Cancelled;
                        }
                        FfmpegExecOutcome::Failed(e) => {
                            let _ = fs::remove_file(&ext_tmp);
                            remove_task_cache_for_source(&src, &dst);
                            return JobOutcome::Failed(format!(
                                "Failed remuxing AV1 source into {}: {}",
                                cfg.container, e
                            ));
                        }
                        FfmpegExecOutcome::Success => {}
                    }
                }

                if cancel_flag.load(Ordering::Relaxed) {
                    let _ = tokio::fs::remove_file(&ext_tmp).await;
                    remove_task_cache_for_source(&src, &dst);
                    return JobOutcome::Cancelled;
                }

                let out_probe =
                    match validate_encoded_output(&cfg.ffprobe_path, &src, &probe, &tmp, true).await
                    {
                        Ok(p) => p,
                        Err(e) => {
                            let _ = fs::remove_file(&ext_tmp);
                            remove_task_cache_for_source(&src, &dst);
                            return JobOutcome::Failed(format!(
                                "Copied/remuxed output validation failed: {}",
                                e
                            ));
                        }
                    };

                if let Err(e) = verify_source_ready_for_publish(
                    &src,
                    initial_stamp,
                    initial_fingerprint.as_deref(),
                )
                .await
                {
                    let _ = fs::remove_file(&ext_tmp);
                    remove_task_cache_for_source(&src, &dst);
                    return JobOutcome::Failed(e);
                }

                if let Err(e) =
                    publish_with_approval(&tmp, &dst, job.overwrite_approval.as_ref())
                {
                    let _ = fs::remove_file(&ext_tmp);
                    remove_task_cache_for_source(&src, &dst);
                    return JobOutcome::Failed(format!("Failed finalizing copied file: {}", e));
                }
                remove_task_cache_for_source(&src, &dst);

                let (out_size, out_mtime) = source_file_stamp(&dst).unwrap_or((0, 0));
                let out_fp = file_fingerprint(&dst);
                let has_retained_subs = retained_subs > 0;
                let measured_dur = out_probe.video_duration_secs.or(out_probe.duration_secs);

                return match sync_sidecar_subtitles(
                    &src,
                    &dst,
                    has_retained_subs,
                    cfg,
                    &mut synced_digests,
                ) {
                    Ok(copied_subs) => JobOutcome::Completed {
                        output_size: out_size,
                        output_mtime_secs: Some(out_mtime),
                        output_fingerprint: out_fp,
                        encoding_signature: sig,
                        source_mtime_secs: initial_stamp.1,
                        source_fingerprint: initial_fingerprint,
                        source_codec: probe.video_codec,
                        duration_secs: measured_dur,
                        output_codec: out_probe.video_codec,
                        copied_subtitles: copied_subs,
                        was_copy: true,
                        has_embedded_subs: has_retained_subs,
                        updated_sidecar_digests: synced_digests,
                        dropped_sub_codecs,
                    },
                    Err(err) => JobOutcome::SubtitleFailed {
                        error: err,
                        output_size: out_size,
                        output_mtime_secs: Some(out_mtime),
                        output_fingerprint: out_fp,
                        encoding_signature: sig,
                        source_mtime_secs: initial_stamp.1,
                        source_fingerprint: initial_fingerprint,
                        source_codec: probe.video_codec,
                        duration_secs: measured_dur,
                        output_codec: out_probe.video_codec,
                        updated_sidecar_digests: synced_digests,
                        dropped_sub_codecs,
                    },
                };
            }
            _ => {}
        }
    }

    let should_chunk = cfg.enable_chunk_cache
        && probe
            .duration_secs
            .map(|d| d > cfg.chunk_duration_secs as f64)
            .unwrap_or(false);

    if should_chunk {
        if let Some(outcome) = run_chunked_job(
            &src,
            &dst,
            cfg,
            &probe,
            initial_stamp,
            initial_fingerprint.as_deref(),
            job.overwrite_approval.as_ref(),
            &mut synced_digests,
            cancel_flag.clone(),
            active_pid.clone(),
            &mut on_progress,
        )
        .await
        {
            return outcome;
        }
    }

    // Single-pass fallback (short clips or chunk cache disabled)
    if let Err(e) = ensure_task_cache_dir(&task_dir) {
        return JobOutcome::Failed(e);
    }
    let tmp = make_staging_output_path(&task_dir, &cfg.container);
    let ext_tmp = to_extended_win_path(&tmp);
    let tmp_name = tmp
        .file_name()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("stage.mkv"));
    let _ = fs::remove_file(&ext_tmp);
    let (args, retained_subs, dropped_sub_codecs) = build_ffmpeg_args(cfg, &probe, &src, &tmp_name);

    on_progress(JobProgressUpdate {
        status: JobStatus::Encoding,
        source_codec: probe.video_codec.clone(),
        duration_secs: probe.duration_secs,
        progress_pct: 0.0,
        fps: None,
        speed: None,
        eta_secs: None,
        output_size: None,
        chunks_done: None,
        chunks_total: None,
        chunk_committed: false,
        detail_override: None,
    });

    let exec_res = run_ffmpeg_with_progress(
        &cfg.ffmpeg_path,
        &args,
        Some(&ext_task_dir),
        &cancel_flag,
        &active_pid,
        |out_us, fps, speed, cur_size, is_end| {
            let pct = match probe.duration_secs {
                Some(dur) if dur > 0.0 => {
                    ((out_us as f64 / 1_000_000.0) / dur * 100.0).clamp(0.0, 99.9)
                }
                _ => 0.0,
            };
            let eta = match (probe.duration_secs, speed) {
                (Some(dur), Some(spd)) if spd > 0.0 => {
                    let elapsed = out_us as f64 / 1_000_000.0;
                    Some(((dur - elapsed).max(0.0) / spd).round() as u64)
                }
                _ => None,
            };
            on_progress(JobProgressUpdate {
                status: JobStatus::Encoding,
                source_codec: probe.video_codec.clone(),
                duration_secs: probe.duration_secs,
                progress_pct: if is_end { 99.9 } else { pct },
                fps,
                speed,
                eta_secs: eta,
                output_size: cur_size,
                chunks_done: None,
                chunks_total: None,
                chunk_committed: false,
                detail_override: None,
            });
        },
    )
    .await;

    match exec_res {
        FfmpegExecOutcome::Cancelled => {
            let _ = fs::remove_file(&ext_tmp);
            remove_task_cache_for_source(&src, &dst);
            return JobOutcome::Cancelled;
        }
        FfmpegExecOutcome::Failed(e) => {
            let _ = fs::remove_file(&ext_tmp);
            remove_task_cache_for_source(&src, &dst);
            return JobOutcome::Failed(e);
        }
        FfmpegExecOutcome::Success => {}
    }

    let out_probe = match validate_encoded_output(&cfg.ffprobe_path, &src, &probe, &tmp, true).await
    {
        Ok(p) => p,
        Err(e) => {
            let _ = fs::remove_file(&ext_tmp);
            remove_task_cache_for_source(&src, &dst);
            return JobOutcome::Failed(format!("Output validation failed: {}", e));
        }
    };

    if let Err(e) =
        verify_source_ready_for_publish(&src, initial_stamp, initial_fingerprint.as_deref()).await
    {
        let _ = fs::remove_file(&ext_tmp);
        remove_task_cache_for_source(&src, &dst);
        return JobOutcome::Failed(e);
    }

    if let Err(e) = publish_with_approval(&tmp, &dst, job.overwrite_approval.as_ref()) {
        let _ = fs::remove_file(&ext_tmp);
        remove_task_cache_for_source(&src, &dst);
        return JobOutcome::Failed(format!("Failed publishing output {:?}: {}", dst, e));
    }
    remove_task_cache_for_source(&src, &dst);

    let (out_size, out_mtime) = source_file_stamp(&dst).unwrap_or((0, 0));
    let out_fp = file_fingerprint(&dst);
    let has_retained_subs = retained_subs > 0;
    let measured_dur = out_probe.video_duration_secs.or(out_probe.duration_secs);

    match sync_sidecar_subtitles(&src, &dst, has_retained_subs, cfg, &mut synced_digests) {
        Ok(copied_subtitles) => JobOutcome::Completed {
            output_size: out_size,
            output_mtime_secs: Some(out_mtime),
            output_fingerprint: out_fp,
            encoding_signature: sig,
            source_mtime_secs: initial_stamp.1,
            source_fingerprint: initial_fingerprint,
            source_codec: probe.video_codec,
            duration_secs: measured_dur,
            output_codec: out_probe.video_codec,
            copied_subtitles,
            was_copy: false,
            has_embedded_subs: has_retained_subs,
            updated_sidecar_digests: synced_digests,
            dropped_sub_codecs,
        },
        Err(err) => JobOutcome::SubtitleFailed {
            error: err,
            output_size: out_size,
            output_mtime_secs: Some(out_mtime),
            output_fingerprint: out_fp,
            encoding_signature: sig,
            source_mtime_secs: initial_stamp.1,
            source_fingerprint: initial_fingerprint,
            source_codec: probe.video_codec,
            duration_secs: measured_dur,
            output_codec: out_probe.video_codec,
            updated_sidecar_digests: synced_digests,
            dropped_sub_codecs,
        },
    }
}

#[derive(Debug, Clone)]
pub struct JobProgressUpdate {
    pub status: JobStatus,
    pub source_codec: Option<String>,
    pub duration_secs: Option<f64>,
    pub progress_pct: f64,
    pub fps: Option<f64>,
    pub speed: Option<f64>,
    pub eta_secs: Option<u64>,
    pub output_size: Option<u64>,
    pub chunks_done: Option<usize>,
    pub chunks_total: Option<usize>,
    pub chunk_committed: bool,
    pub detail_override: Option<String>,
}

#[derive(Debug)]
pub enum JobOutcome {
    Completed {
        output_size: u64,
        output_mtime_secs: Option<u64>,
        output_fingerprint: Option<String>,
        encoding_signature: String,
        source_mtime_secs: u64,
        source_fingerprint: Option<String>,
        source_codec: Option<String>,
        duration_secs: Option<f64>,
        output_codec: Option<String>,
        copied_subtitles: usize,
        was_copy: bool,
        has_embedded_subs: bool,
        updated_sidecar_digests: HashMap<String, String>,
        dropped_sub_codecs: Vec<String>,
    },
    SubtitleFailed {
        error: String,
        output_size: u64,
        output_mtime_secs: Option<u64>,
        output_fingerprint: Option<String>,
        encoding_signature: String,
        source_mtime_secs: u64,
        source_fingerprint: Option<String>,
        source_codec: Option<String>,
        duration_secs: Option<f64>,
        output_codec: Option<String>,
        updated_sidecar_digests: HashMap<String, String>,
        dropped_sub_codecs: Vec<String>,
    },
    Skipped {
        reason: String,
        source_codec: Option<String>,
        source_size: u64,
        source_mtime_secs: u64,
        duration_secs: Option<f64>,
        copied_subtitles: usize,
        updated_sidecar_digests: HashMap<String, String>,
    },
    Failed(String),
    Cancelled,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_test_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("{}_{}_{}", prefix, std::process::id(), nanos))
    }

    #[test]
    fn test_build_ffmpeg_args_svtav1_mkv_and_libaom_cpu_used() {
        let cfg = AppConfig::default();
        let probe = ProbeInfo {
            format_name: Some("matroska,webm".into()),
            duration_secs: Some(120.0),
            video_duration_secs: Some(120.0),
            video_codec: Some("hevc".into()),
            width: Some(1920),
            height: Some(1080),
            audio_count: 1,
            sub_codecs: vec!["ass".into()],
        };
        let (args, retained, dropped) = build_ffmpeg_args(
            &cfg,
            &probe,
            Path::new("media/Original/Show/ep01.mkv"),
            Path::new("media/Compressed/Show/ep01.av1.tmp.mkv"),
        );
        assert_eq!(retained, 1);
        assert!(dropped.is_empty());
        assert!(args.contains(&"libsvtav1".to_string()));
        assert!(args.contains(&"yuv420p10le".to_string()));
        assert!(args.contains(&"libopus".to_string()));
        assert!(args.contains(&"-svtav1-params".to_string()));
        assert!(args.contains(&"0:t?".to_string()));
        assert!(args.contains(&"pipe:1".to_string()));

        let mut aom_cfg = AppConfig::default();
        aom_cfg.video_encoder = "libaom-av1".to_string();
        aom_cfg.preset = 0;
        let (aom_args, _, _) = build_ffmpeg_args(
            &aom_cfg,
            &probe,
            Path::new("media/Orig/a.mkv"),
            Path::new("media/Out/a.mkv"),
        );
        assert!(aom_args.contains(&"-cpu-used".to_string()));
        assert!(!aom_args.contains(&"-preset".to_string()));

        // MP4 with PGS bitmap subtitle drops PGS and sets retained = 0
        let mut mp4_cfg = AppConfig::default();
        mp4_cfg.container = "mp4".to_string();
        let pgs_probe = ProbeInfo {
            format_name: Some("matroska,webm".into()),
            duration_secs: Some(120.0),
            video_duration_secs: Some(120.0),
            video_codec: Some("hevc".into()),
            width: Some(1920),
            height: Some(1080),
            audio_count: 1,
            sub_codecs: vec!["hdmv_pgs_subtitle".into()],
        };
        let (_, mp4_ret, mp4_drop) = build_ffmpeg_args(
            &mp4_cfg,
            &pgs_probe,
            Path::new("media/Orig/pgs.mkv"),
            Path::new("media/Out/pgs.mp4"),
        );
        assert_eq!(mp4_ret, 0);
        assert_eq!(mp4_drop, vec!["hdmv_pgs_subtitle".to_string()]);
    }

    #[test]
    fn test_sidecar_ass_copied_only_when_not_embedded_and_preserves_user_edits() {
        let root = unique_test_dir("av1_sub_test");
        let src_dir = root.join("src").join("Show");
        let dst_dir = root.join("dst").join("Show");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();

        let ep1 = src_dir.join("Show - 01.mkv");
        let ep2 = src_dir.join("Show - 02.mkv");
        let sub1_sc = src_dir.join("Show - 01.sc.ass");
        let sub1_tc = src_dir.join("Show - 01.tc.ass");
        let sub2_sc = src_dir.join("Show - 02.sc.ass");

        fs::write(&ep1, b"video1").unwrap();
        fs::write(&ep2, b"video2").unwrap();
        fs::write(&sub1_sc, b"[Script Info]\nsc1").unwrap();
        fs::write(&sub1_tc, b"[Script Info]\ntc1").unwrap();
        fs::write(&sub2_sc, b"[Script Info]\nsc2").unwrap();

        let out_ep1 = dst_dir.join("Show - 01.mkv");
        let cfg = AppConfig::default();
        let mut stamps = HashMap::new();

        let copied_embedded =
            sync_sidecar_subtitles(&ep1, &out_ep1, true, &cfg, &mut stamps).unwrap();
        assert_eq!(copied_embedded, 0);
        assert!(!dst_dir.join("Show - 01.sc.ass").exists());

        let copied_missing =
            sync_sidecar_subtitles(&ep1, &out_ep1, false, &cfg, &mut stamps).unwrap();
        assert_eq!(copied_missing, 2);
        assert!(dst_dir.join("Show - 01.sc.ass").exists());
        assert!(dst_dir.join("Show - 01.tc.ass").exists());
        assert!(!dst_dir.join("Show - 02.sc.ass").exists());

        let copied_again =
            sync_sidecar_subtitles(&ep1, &out_ep1, false, &cfg, &mut stamps).unwrap();
        assert_eq!(copied_again, 0);

        // Regression test #8: same-length edit on destination subtitle must be detected via digest & preserved
        fs::write(dst_dir.join("Show - 01.sc.ass"), b"[Script Info]\nXYZ").unwrap();
        fs::write(&sub1_sc, b"[Script Info]\nNEW").unwrap();
        let err_same_len =
            sync_sidecar_subtitles(&ep1, &out_ep1, false, &cfg, &mut stamps).unwrap_err();
        assert!(err_same_len.contains("Subtitle conflict"));
        assert_eq!(
            fs::read_to_string(dst_dir.join("Show - 01.sc.ass")).unwrap(),
            "[Script Info]\nXYZ"
        );

        // User modifies destination subtitle -> must NOT be overwritten; conflict error returned
        fs::write(dst_dir.join("Show - 01.sc.ass"), b"user manual edit").unwrap();
        let err = sync_sidecar_subtitles(&ep1, &out_ep1, false, &cfg, &mut stamps).unwrap_err();
        assert!(err.contains("Subtitle conflict"));
        assert_eq!(
            fs::read_to_string(dst_dir.join("Show - 01.sc.ass")).unwrap(),
            "user manual edit"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_single_video_folder_matches_differently_named_ass() {
        let root = unique_test_dir("av1_single_sub_test");
        let src_dir = root.join("Movie");
        fs::create_dir_all(&src_dir).unwrap();

        let movie = src_dir.join("Sample Movie [HEVC-10bit].mkv");
        let sub = src_dir.join("Sample Movie [HEVC-yuv420p10].sc.ass");
        fs::write(&movie, b"movie").unwrap();
        fs::write(&sub, b"ass").unwrap();

        let cfg = AppConfig::default();
        let matched = find_matching_sidecar_subtitles(&movie, &cfg.video_extensions);
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0], sub);

        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn test_chunk_cache_crash_resume_split_change_and_hash_path_e2e() {
        let root = unique_test_dir("av1_Season#1_e2e");
        let src_dir = root.join("Original").join("Anime#1");
        let dst_dir = root.join("Compressed").join("Anime#1");
        fs::create_dir_all(&src_dir).unwrap();

        let src_video = src_dir.join("ep01.mkv");
        let src_ass = src_dir.join("ep01.sc.ass");
        let dst_video = dst_dir.join("ep01.mkv");

        // Generate a 6-second synthetic video (keyframe every 1s)
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x120:rate=24:duration=6",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=6",
                "-c:v",
                "libx264",
                "-g",
                "24",
                "-keyint_min",
                "24",
                "-c:a",
                "aac",
            ])
            .arg(&src_video)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("ffmpeg must be installed for integration test");
        assert!(status.success());

        fs::write(
            &src_ass,
            b"[Script Info]\nTitle: Test\n[Events]\nDialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,Hello\n",
        )
        .unwrap();

        let mut cfg = AppConfig::default();
        cfg.source_dir = root.join("Original").to_string_lossy().to_string();
        cfg.output_dir = root.join("Compressed").to_string_lossy().to_string();
        cfg.preset = 12;
        cfg.svtav1_params = String::new();
        cfg.enable_chunk_cache = true;
        cfg.chunk_duration_secs = 2;

        let job = Job {
            id: "test-job".into(),
            source_path: src_video.to_string_lossy().to_string(),
            relative_path: r"Anime#1\ep01.mkv".into(),
            output_path: dst_video.to_string_lossy().to_string(),
            status: JobStatus::Queued,
            source_size: fs::metadata(&src_video).unwrap().len(),
            ..Default::default()
        };

        // Run 1: cancel right after the 1st chunk commits
        let cancel1 = Arc::new(AtomicBool::new(false));
        let pid1 = Arc::new(Mutex::new(None));
        let cancel_trigger = cancel1.clone();
        let outcome1 = run_job(&job, &cfg, cancel1, pid1, move |upd| {
            if upd.chunk_committed {
                cancel_trigger.store(true, Ordering::Relaxed);
            }
        })
        .await;
        assert!(matches!(outcome1, JobOutcome::Cancelled));

        let cache_dir = task_cache_dir_for_source(&src_video, &dst_video);
        assert!(cache_dir.exists(), "cache dir must exist after interrupt");
        assert!(cache_dir.join(".ignore").exists());

        // Regression test #1: delete pending src_00001.mkv AND change chunk_duration_secs -> must re-split safely & produce FULL ~6s video (not truncated!)
        let _ = fs::remove_file(cache_dir.join("src_00001.mkv"));
        let mut changed_split_cfg = cfg.clone();
        changed_split_cfg.chunk_duration_secs = 4;

        let cancel_split = Arc::new(AtomicBool::new(false));
        let pid_split = Arc::new(Mutex::new(None));
        let outcome_split = run_job(&job, &changed_split_cfg, cancel_split, pid_split, |_| {}).await;
        assert!(
            matches!(
                outcome_split,
                JobOutcome::Completed {
                    copied_subtitles: 1,
                    duration_secs: Some(d),
                    ..
                } if d >= 5.5
            ),
            "unexpected split-change outcome (note `#` in path + full duration check): {:?}",
            outcome_split
        );
        assert!(dst_video.is_file());
        assert!(dst_dir.join("ep01.sc.ass").is_file());
        assert!(!cache_dir.exists(), "cache dir must be removed after finish");

        let final_metrics = probe_video_packet_metrics(&cfg.ffprobe_path, &dst_video)
            .await
            .unwrap()
            .unwrap();
        assert!(
            final_metrics.span_secs >= 5.5,
            "video track must be full ~6s, measured {}s",
            final_metrics.span_secs
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn test_already_av1_mp4_to_mkv_remux_and_movtext_subs_and_qb_marker() {
        let root = unique_test_dir("av1_container_subs");
        let src_dir = root.join("Original");
        let dst_dir = root.join("Compressed");
        fs::create_dir_all(&src_dir).unwrap();

        // 1. AV1 MP4 source copied/remuxed to MKV target must become genuine Matroska
        let src_av1_mp4 = src_dir.join("av1_clip.mp4");
        let dst_av1_mkv = dst_dir.join("av1_clip.mkv");
        let st1 = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=64x64:rate=10:duration=2",
                "-c:v",
                "libsvtav1",
                "-preset",
                "12",
            ])
            .arg(&src_av1_mp4)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(st1.success());

        let mut cfg = AppConfig::default();
        cfg.source_dir = src_dir.to_string_lossy().to_string();
        cfg.output_dir = dst_dir.to_string_lossy().to_string();
        cfg.already_av1_action = "copy".to_string();
        cfg.container = "mkv".to_string();
        cfg.preset = 12;
        cfg.svtav1_params = String::new();
        cfg.enable_chunk_cache = false;

        let job1 = Job {
            id: "remux-av1".into(),
            source_path: src_av1_mp4.to_string_lossy().to_string(),
            relative_path: "av1_clip.mp4".into(),
            output_path: dst_av1_mkv.to_string_lossy().to_string(),
            source_size: fs::metadata(&src_av1_mp4).unwrap().len(),
            ..Default::default()
        };
        let out1 = run_job(
            &job1,
            &cfg,
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(None)),
            |_| {},
        )
        .await;
        assert!(matches!(out1, JobOutcome::Completed { .. }), "{:?}", out1);
        let p1 = probe_video(&cfg.ffprobe_path, &dst_av1_mkv).await.unwrap();
        assert!(p1.format_name.unwrap_or_default().contains("matroska"));

        // 2. Adding .!qB marker after scan must block run_job
        fs::write(format!("{}.!qB", src_av1_mp4.to_string_lossy()), b"marker").unwrap();
        let blocked = run_job(
            &job1,
            &cfg,
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(None)),
            |_| {},
        )
        .await;
        assert!(matches!(blocked, JobOutcome::Failed(_)));

        // 3. H.264 MP4 with mov_text subtitles -> MKV must succeed (mov_text -> srt)
        let srt_file = root.join("sub.srt");
        fs::write(&srt_file, b"1\n00:00:00,000 --> 00:00:01,500\nHello mov_text\n").unwrap();
        let src_movtext = src_dir.join("has_movtext.mp4");
        let dst_movtext_mkv = dst_dir.join("has_movtext.mkv");
        let st2 = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=64x64:rate=10:duration=2",
                "-i",
            ])
            .arg(&srt_file)
            .args(["-c:v", "libx264", "-c:s", "mov_text"])
            .arg(&src_movtext)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(st2.success());

        let job2 = Job {
            id: "movtext-mkv".into(),
            source_path: src_movtext.to_string_lossy().to_string(),
            relative_path: "has_movtext.mp4".into(),
            output_path: dst_movtext_mkv.to_string_lossy().to_string(),
            source_size: fs::metadata(&src_movtext).unwrap().len(),
            ..Default::default()
        };
        let out2 = run_job(
            &job2,
            &cfg,
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(None)),
            |_| {},
        )
        .await;
        assert!(matches!(out2, JobOutcome::Completed { .. }), "{:?}", out2);
        let p2 = probe_video(&cfg.ffprobe_path, &dst_movtext_mkv)
            .await
            .unwrap();
        assert_eq!(p2.video_codec.as_deref(), Some("av1"));
        assert!(!p2.sub_codecs.is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn test_validate_output_rejects_internal_gap_and_run_job_rejects_stale_config_and_overwrite() {
        let root = unique_test_dir("av1_gap_and_guards");
        let src_dir = root.join("Original");
        let dst_dir = root.join("Compressed");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();

        let src_10s = src_dir.join("src_10s.mkv");
        let gap_out = dst_dir.join("src_10s.mkv");

        let st_src = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=64x64:rate=5:duration=10",
                "-c:v",
                "libx264",
            ])
            .arg(&src_10s)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(st_src.success());

        // Inject a 4-second internal gap (3s..7s removed, retaining timestamps 0..10s)
        let st_gap = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-y", "-i"])
            .arg(&src_10s)
            .args([
                "-vf",
                "select='lt(t,3)+gte(t,7)'",
                "-fps_mode",
                "passthrough",
                "-c:v",
                "libsvtav1",
                "-preset",
                "12",
            ])
            .arg(&gap_out)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(st_gap.success());

        let src_probe = probe_video("ffprobe", &src_10s).await.unwrap();
        let val_err = validate_encoded_output("ffprobe", &src_10s, &src_probe, &gap_out, true)
            .await
            .unwrap_err();
        assert!(
            val_err.contains("gap") || val_err.contains("packet count"),
            "unexpected gap error: {}",
            val_err
        );

        // Regression test #2: run_job rejects stale destination (container/output_dir changed) & changed source size
        let mut cfg = AppConfig::default();
        cfg.source_dir = src_dir.to_string_lossy().to_string();
        cfg.output_dir = root.join("OtherOut").to_string_lossy().to_string();
        let stale_job = Job {
            id: "stale".into(),
            source_path: src_10s.to_string_lossy().to_string(),
            output_path: gap_out.to_string_lossy().to_string(),
            source_size: fs::metadata(&src_10s).unwrap().len(),
            ..Default::default()
        };
        let res_stale = run_job(
            &stale_job,
            &cfg,
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(None)),
            |_| {},
        )
        .await;
        assert!(matches!(res_stale, JobOutcome::Failed(ref msg) if msg.contains("rescan")));

        cfg.output_dir = dst_dir.to_string_lossy().to_string();
        let changed_job = Job {
            id: "changed".into(),
            source_path: src_10s.to_string_lossy().to_string(),
            output_path: gap_out.to_string_lossy().to_string(),
            source_size: 1, // does not match live file size
            ..Default::default()
        };
        let res_changed = run_job(
            &changed_job,
            &cfg,
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(None)),
            |_| {},
        )
        .await;
        assert!(matches!(res_changed, JobOutcome::Failed(ref msg) if msg.contains("changed")));

        let _ = fs::remove_dir_all(&root);
    }
}
