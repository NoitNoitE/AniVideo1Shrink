use crate::config::{to_extended_win_path, write_atomic, AppConfig};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;
use walkdir::WalkDir;

pub const CACHE_DIR_SUFFIX: &str = ".av1cache";
pub const MANIFEST_VERSION: u32 = 2;
pub const CACHE_APP_MARKER: &str = "anivideo1shrink-cache-v2";
pub const OWNER_MARKER_FILE: &str = ".av1compressor-owner";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskStage {
    Splitting,
    EncodingChunks,
    EncodingAudio,
    Muxing,
    Done,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkEntry {
    pub index: usize,
    pub src_file: String,
    pub enc_file: String,
    pub start_secs: f64,
    pub end_secs: f64,
    pub duration_secs: f64,
    pub completed: bool,
    pub output_size: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskManifest {
    #[serde(default)]
    pub app_marker: String,
    pub version: u32,
    pub task_key: String,
    pub source_path: String,
    pub source_size: u64,
    pub source_mtime_secs: u64,
    pub encoding_signature: String,
    pub duration_secs: f64,
    pub has_audio: bool,
    pub has_embedded_subs: bool,
    pub stage: TaskStage,
    pub chunks: Vec<ChunkEntry>,
    pub audio_file: Option<String>,
    #[serde(default)]
    pub audio_size: Option<u64>,
    pub audio_done: bool,
    pub updated_at: String,
}

pub fn task_cache_dir_for_source(source_path: &Path, output_path: &Path) -> PathBuf {
    let parent = output_path.parent().unwrap_or_else(|| Path::new("."));
    let norm_src = crate::qbittorrent::normalize_path(source_path);
    let src_hash = fnv1a_128_hex(norm_src.as_bytes());
    let src_tag = &src_hash[..12];
    parent.join(format!(".av1_{}{}", src_tag, CACHE_DIR_SUFFIX))
}

pub fn is_cache_dir_name(name: &str) -> bool {
    name.ends_with(CACHE_DIR_SUFFIX)
}

pub fn fnv1a_128_hex(input: &[u8]) -> String {
    let mut hash: u128 = 0x6c62272e07bb0142_62b821756295c58d;
    const PRIME: u128 = 0x0000000001000000_000000000000013b;
    for &b in input {
        hash ^= b as u128;
        hash = hash.wrapping_mul(PRIME);
    }
    format!("{:032x}", hash)
}

pub fn encoding_signature(cfg: &AppConfig) -> String {
    let raw = format!(
        "v2|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
        cfg.video_encoder,
        cfg.container,
        cfg.crf,
        cfg.preset,
        cfg.pixel_format,
        cfg.svtav1_params.trim(),
        cfg.audio_codec,
        cfg.audio_bitrate,
        cfg.downmix_stereo,
        cfg.max_height,
        cfg.enable_chunk_cache,
        cfg.chunk_duration_secs
    );
    fnv1a_128_hex(raw.as_bytes())
}

pub fn compute_task_key(
    source_path: &Path,
    source_size: u64,
    source_mtime_secs: u64,
    encoding_sig: &str,
) -> String {
    let norm = crate::qbittorrent::normalize_path(source_path);
    let raw = format!(
        "{}|{}|{}|{}",
        norm, source_size, source_mtime_secs, encoding_sig
    );
    fnv1a_128_hex(raw.as_bytes())
}

pub fn source_file_stamp(path: &Path) -> Option<(u64, u64)> {
    let ext = to_extended_win_path(path);
    let meta = fs::metadata(&ext).ok()?;
    let size = meta.len();
    let mtime_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Some((size, mtime_secs))
}

pub fn file_fingerprint(path: &Path) -> Option<String> {
    const CHUNK: usize = 64 * 1024;
    let ext = to_extended_win_path(path);
    let mut f = fs::File::open(&ext).ok()?;
    let len = f.metadata().ok()?.len();
    let mut hash: u128 = 0x6c62272e07bb0142_62b821756295c58d;
    const PRIME: u128 = 0x0000000001000000_000000000000013b;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= b as u128;
            hash = hash.wrapping_mul(PRIME);
        }
    };
    feed(&len.to_le_bytes());

    if len <= (CHUNK as u64) * 3 {
        let mut buf = [0u8; 8192];
        while let Ok(n) = f.read(&mut buf) {
            if n == 0 {
                break;
            }
            feed(&buf[..n]);
        }
    } else {
        let mut buf = vec![0u8; CHUNK];
        if f.read_exact(&mut buf).is_ok() {
            feed(&buf);
        }
        let mid_offset = (len / 2).saturating_sub((CHUNK / 2) as u64);
        if f.seek(SeekFrom::Start(mid_offset)).is_ok() && f.read_exact(&mut buf).is_ok() {
            feed(&buf);
        }
        let tail_offset = len.saturating_sub(CHUNK as u64);
        if f.seek(SeekFrom::Start(tail_offset)).is_ok() && f.read_exact(&mut buf).is_ok() {
            feed(&buf);
        }
    }
    Some(format!("{:032x}", hash))
}

pub fn ensure_task_cache_dir(task_dir: &Path) -> Result<(), String> {
    let ext_dir = to_extended_win_path(task_dir);
    if ext_dir.exists() {
        if !is_verified_app_cache_dir(&ext_dir) {
            return Err(format!(
                "Refusing to claim existing unowned directory {:?} as task cache",
                task_dir
            ));
        }
        let ignore_path = ext_dir.join(".ignore");
        if !ignore_path.exists() {
            fs::write(&ignore_path, b"")
                .map_err(|e| format!("Failed creating {:?}: {}", ignore_path, e))?;
        }
        return Ok(());
    }

    if let Some(parent) = ext_dir.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed creating parent cache dir {:?}: {}", parent, e))?;
    }
    match fs::create_dir(&ext_dir) {
        Ok(()) => {}
        Err(e) => {
            if ext_dir.exists() && is_verified_app_cache_dir(&ext_dir) {
                return Ok(());
            }
            return Err(format!(
                "Failed creating task cache dir {:?} exclusively: {}",
                task_dir, e
            ));
        }
    }

    fs::write(ext_dir.join(".ignore"), b"")
        .map_err(|e| format!("Failed creating cache .ignore in {:?}: {}", task_dir, e))?;
    fs::write(ext_dir.join(OWNER_MARKER_FILE), CACHE_APP_MARKER.as_bytes()).map_err(|e| {
        format!(
            "Failed creating cache ownership marker in {:?}: {}",
            task_dir, e
        )
    })?;
    Ok(())
}

pub fn is_verified_app_cache_dir(dir: &Path) -> bool {
    let ext_dir = to_extended_win_path(dir);
    if !ext_dir.is_dir() {
        return false;
    }
    let Some(name) = ext_dir.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    if !name.starts_with('.') || !is_cache_dir_name(name) {
        return false;
    }
    let owner_path = ext_dir.join(OWNER_MARKER_FILE);
    if let Ok(raw) = fs::read_to_string(&owner_path) {
        if raw.trim() == CACHE_APP_MARKER {
            return true;
        }
    }
    let manifest_path = ext_dir.join("manifest.json");
    if let Ok(raw) = fs::read_to_string(&manifest_path) {
        if let Ok(m) = serde_json::from_str::<TaskManifest>(&raw) {
            return !m.task_key.is_empty() && !m.encoding_signature.is_empty();
        }
    }
    false
}

pub fn cleanup_tmp_in_task_dir(task_dir: &Path) {
    let ext_dir = to_extended_win_path(task_dir);
    if !is_verified_app_cache_dir(&ext_dir) {
        return;
    }
    if let Ok(rd) = fs::read_dir(&ext_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_file() {
                if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                    if name.contains(".tmp.")
                        || name.ends_with(".tmp")
                        || name.starts_with("stage_")
                        || name.starts_with("s_")
                    {
                        let _ = fs::remove_file(p);
                    }
                }
            }
        }
    }
}

pub fn read_valid_manifest(
    task_dir: &Path,
    expected_task_key: &str,
    expected_source_path: &Path,
    expected_sig: &str,
    source_size: u64,
    source_mtime_secs: u64,
) -> Option<TaskManifest> {
    let ext_dir = to_extended_win_path(task_dir);
    if !ext_dir.exists() {
        return None;
    }

    let manifest_path = ext_dir.join("manifest.json");
    let raw = fs::read_to_string(&manifest_path).ok()?;
    let mut manifest: TaskManifest = serde_json::from_str(&raw).ok()?;

    let expected_norm_src = crate::qbittorrent::normalize_path(expected_source_path);
    let manifest_norm_src = crate::qbittorrent::normalize_path_str(&manifest.source_path);

    if manifest.app_marker != CACHE_APP_MARKER
        || manifest.version != MANIFEST_VERSION
        || manifest.task_key != expected_task_key
        || manifest_norm_src != expected_norm_src
        || manifest.encoding_signature != expected_sig
        || manifest.source_size != source_size
        || manifest.source_mtime_secs != source_mtime_secs
    {
        return None;
    }

    for chunk in &mut manifest.chunks {
        if chunk.completed {
            let enc_path = ext_dir.join(&chunk.enc_file);
            let ok = match chunk.output_size {
                Some(expected_len) if expected_len > 0 => fs::metadata(&enc_path)
                    .map(|m| m.is_file() && m.len() == expected_len)
                    .unwrap_or(false),
                _ => false,
            };
            if !ok {
                chunk.completed = false;
                chunk.output_size = None;
            }
        }
    }

    if manifest.audio_done {
        let audio_ok = match (manifest.audio_file.as_ref(), manifest.audio_size) {
            (Some(f), Some(expected_len)) if expected_len > 0 => fs::metadata(ext_dir.join(f))
                .map(|m| m.is_file() && m.len() == expected_len)
                .unwrap_or(false),
            _ => false,
        };
        if !audio_ok {
            manifest.audio_done = false;
            manifest.audio_size = None;
        }
    }

    Some(manifest)
}

pub fn prepare_valid_manifest(
    task_dir: &Path,
    expected_task_key: &str,
    expected_source_path: &Path,
    expected_sig: &str,
    source_size: u64,
    source_mtime_secs: u64,
) -> Option<TaskManifest> {
    let ext_dir = to_extended_win_path(task_dir);
    if !ext_dir.exists() {
        return None;
    }
    if let Some(m) = read_valid_manifest(
        task_dir,
        expected_task_key,
        expected_source_path,
        expected_sig,
        source_size,
        source_mtime_secs,
    ) {
        cleanup_tmp_in_task_dir(task_dir);
        return Some(m);
    }
    if is_verified_app_cache_dir(&ext_dir) {
        let _ = fs::remove_dir_all(&ext_dir);
    }
    None
}

pub fn save_manifest(task_dir: &Path, manifest: &mut TaskManifest) -> Result<(), String> {
    ensure_task_cache_dir(task_dir)?;
    manifest.app_marker = CACHE_APP_MARKER.to_string();
    manifest.version = MANIFEST_VERSION;
    manifest.updated_at = Utc::now().to_rfc3339();
    let json = serde_json::to_string_pretty(manifest)
        .map_err(|e| format!("Failed serializing task manifest: {}", e))?;
    write_atomic(&task_dir.join("manifest.json"), &json)
}

pub fn inspect_task_cache_progress(
    cfg: &AppConfig,
    source_path: &Path,
    output_path: &Path,
) -> Option<(usize, usize)> {
    if !cfg.enable_chunk_cache {
        return None;
    }
    let (src_size, src_mtime) = source_file_stamp(source_path)?;
    let sig = encoding_signature(cfg);
    let task_key = compute_task_key(source_path, src_size, src_mtime, &sig);
    let task_dir = task_cache_dir_for_source(source_path, output_path);
    let manifest =
        read_valid_manifest(&task_dir, &task_key, source_path, &sig, src_size, src_mtime)?;
    if manifest.chunks.is_empty() {
        return None;
    }
    let done = manifest.chunks.iter().filter(|c| c.completed).count();
    Some((done, manifest.chunks.len()))
}

pub fn cleanup_tmp_files_only(output_dir: &str, active_cache_dir: Option<&Path>) {
    let root = to_extended_win_path(Path::new(output_dir));
    if !root.exists() {
        return;
    }
    let active_norm = active_cache_dir.map(|p| {
        crate::qbittorrent::normalize_path(&crate::config::strip_verbatim_prefix(p))
    });
    let mut empty_staging_dirs = Vec::new();
    for entry in WalkDir::new(&root).follow_links(false).into_iter().flatten() {
        let path = entry.path();
        if path.is_dir() && is_verified_app_cache_dir(path) {
            if active_norm
                .as_ref()
                .map(|a| {
                    a == &crate::qbittorrent::normalize_path(&crate::config::strip_verbatim_prefix(
                        path,
                    ))
                })
                .unwrap_or(false)
            {
                continue;
            }
            cleanup_tmp_in_task_dir(path);
            if !to_extended_win_path(path).join("manifest.json").exists() {
                empty_staging_dirs.push(path.to_path_buf());
            }
        }
    }
    for dir in empty_staging_dirs {
        if is_verified_app_cache_dir(&dir) {
            let _ = fs::remove_dir_all(to_extended_win_path(&dir));
        }
    }
}

pub fn remove_task_cache_for_source(source_path: &Path, output_path: &Path) {
    let task_dir = to_extended_win_path(&task_cache_dir_for_source(source_path, output_path));
    if is_verified_app_cache_dir(&task_dir) {
        let _ = fs::remove_dir_all(&task_dir);
    }
}

pub fn clear_all_caches(output_dir: &str, active_cache_dir: Option<&Path>) -> usize {
    let root = to_extended_win_path(Path::new(output_dir));
    if !root.exists() {
        return 0;
    }
    let active_norm = active_cache_dir.map(|p| {
        crate::qbittorrent::normalize_path(&crate::config::strip_verbatim_prefix(p))
    });
    let mut cache_dirs = Vec::new();
    for entry in WalkDir::new(&root).follow_links(false).into_iter().flatten() {
        let path = entry.path();
        if path.is_dir() && is_verified_app_cache_dir(path) {
            if active_norm
                .as_ref()
                .map(|a| {
                    a == &crate::qbittorrent::normalize_path(&crate::config::strip_verbatim_prefix(
                        path,
                    ))
                })
                .unwrap_or(false)
            {
                continue;
            }
            cache_dirs.push(to_extended_win_path(path));
        }
    }
    let mut removed = 0usize;
    for dir in cache_dirs {
        if fs::remove_dir_all(dir).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    fn unique_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("{}_{}_{}", prefix, std::process::id(), nanos))
    }

    #[test]
    fn test_task_cache_dir_inside_target_folder_and_unique_per_source() {
        let src_mkv = Path::new("media/Original/Show/ep01.mkv");
        let src_mp4 = Path::new("media/Original/Show/ep01.mp4");
        let out = Path::new("media/Compressed/Show/ep01.mkv");
        let dir_mkv = task_cache_dir_for_source(src_mkv, out);
        let dir_mp4 = task_cache_dir_for_source(src_mp4, out);
        assert_eq!(dir_mkv.parent().unwrap(), out.parent().unwrap());
        let name_mkv = dir_mkv.file_name().unwrap().to_string_lossy().to_string();
        assert!(name_mkv.starts_with(".av1_"));
        assert!(name_mkv.ends_with(".av1cache"));
        assert!(name_mkv.len() <= 28);
        assert_ne!(dir_mkv, dir_mp4);
    }

    #[test]
    fn test_signature_invalidation_and_missing_chunk_revalidation() {
        let root = unique_dir("av1_cache_unit");
        let src_file = root.join("src").join("ep01.mkv");
        let out_file = root.join("Show").join("ep01.mkv");
        let task_dir = task_cache_dir_for_source(&src_file, &out_file);
        ensure_task_cache_dir(&task_dir).unwrap();
        assert!(task_dir.join(".ignore").exists());
        assert!(is_verified_app_cache_dir(&task_dir));

        // Unrelated files & unowned .av1cache dirs in output_dir must NEVER be touched
        let unrelated_file = root.join("Show").join("notes.av1.tmp.txt");
        fs::write(&unrelated_file, b"keep me").unwrap();
        let unowned_cache_dir = root.join("Show").join("user.av1cache");
        fs::create_dir_all(&unowned_cache_dir).unwrap();
        fs::write(unowned_cache_dir.join("notes.txt"), b"user data").unwrap();

        let cfg = AppConfig::default();
        let sig = encoding_signature(&cfg);
        let task_key = compute_task_key(&src_file, 12345, 999, &sig);
        let enc0 = task_dir.join("enc_00000.mkv");
        let enc1 = task_dir.join("enc_00001.mkv");
        let enc2 = task_dir.join("enc_00002.mkv");
        let tmp_leftover = task_dir.join("enc_00003.tmp.mkv");
        fs::write(&enc0, b"av1chunk0").unwrap();
        fs::write(&enc2, b"x").unwrap(); // 1-byte file vs 1024 recorded!
        fs::write(&tmp_leftover, b"partial").unwrap();

        let mut manifest = TaskManifest {
            app_marker: CACHE_APP_MARKER.to_string(),
            version: MANIFEST_VERSION,
            task_key: task_key.clone(),
            source_path: src_file.to_string_lossy().to_string(),
            source_size: 12345,
            source_mtime_secs: 999,
            encoding_signature: sig.clone(),
            duration_secs: 15.0,
            has_audio: false,
            has_embedded_subs: false,
            stage: TaskStage::EncodingChunks,
            chunks: vec![
                ChunkEntry {
                    index: 0,
                    src_file: "src_00000.mkv".into(),
                    enc_file: "enc_00000.mkv".into(),
                    start_secs: 0.0,
                    end_secs: 5.0,
                    duration_secs: 5.0,
                    completed: true,
                    output_size: Some(9),
                },
                ChunkEntry {
                    index: 1,
                    src_file: "src_00001.mkv".into(),
                    enc_file: "enc_00001.mkv".into(),
                    start_secs: 5.0,
                    end_secs: 10.0,
                    duration_secs: 5.0,
                    completed: true, // missing enc_00001.mkv on disk!
                    output_size: Some(9),
                },
                ChunkEntry {
                    index: 2,
                    src_file: "src_00002.mkv".into(),
                    enc_file: "enc_00002.mkv".into(),
                    start_secs: 10.0,
                    end_secs: 15.0,
                    duration_secs: 5.0,
                    completed: true,
                    output_size: Some(1024), // actual file is 1 byte!
                },
            ],
            audio_file: None,
            audio_size: None,
            audio_done: false,
            updated_at: String::new(),
        };
        save_manifest(&task_dir, &mut manifest).unwrap();
        assert!(!enc1.exists());

        // cleanup_tmp_files_only deletes .tmp.mkv inside verified cache dir while preserving enc0, manifest, notes.av1.tmp.txt, and user.av1cache
        cleanup_tmp_files_only(&root.to_string_lossy(), None);
        assert!(!tmp_leftover.exists());
        assert!(enc0.exists());
        assert!(task_dir.join("manifest.json").exists());
        assert!(unrelated_file.is_file());
        assert!(unowned_cache_dir.join("notes.txt").is_file());

        // read_valid_manifest verifies chunk 0 stays true, chunk 1 (missing) and chunk 2 (1-byte mismatch) reset to false
        let loaded =
            read_valid_manifest(&task_dir, &task_key, &src_file, &sig, 12345, 999).unwrap();
        assert!(loaded.chunks[0].completed);
        assert!(!loaded.chunks[1].completed);
        assert!(!loaded.chunks[2].completed);

        // Read-only check rejects wrong source path WITHOUT deleting the cache dir
        let wrong_src = root.join("src").join("ep01.mp4");
        assert!(read_valid_manifest(&task_dir, &task_key, &wrong_src, &sig, 12345, 999).is_none());
        assert!(task_dir.exists());

        // chunk_duration_secs change invalidates signature
        let mut split_changed_cfg = cfg.clone();
        split_changed_cfg.chunk_duration_secs = 40;
        let split_sig = encoding_signature(&split_changed_cfg);
        assert_ne!(split_sig, sig);
        assert!(
            prepare_valid_manifest(&task_dir, &task_key, &src_file, &split_sig, 12345, 999)
                .is_none()
        );
        assert!(!task_dir.exists());

        // clear_all_caches must NOT touch user.av1cache without ownership marker/manifest
        assert_eq!(clear_all_caches(&root.to_string_lossy(), None), 0);
        assert!(unowned_cache_dir.join("notes.txt").is_file());

        // Regression test #7: existing unowned folder at exact computed task_cache_dir must NOT be claimed or deleted
        let clash_src = root.join("src").join("clash.mkv");
        let clash_out = root.join("Show").join("clash.mkv");
        let exact_dir = task_cache_dir_for_source(&clash_src, &clash_out);
        fs::create_dir_all(&exact_dir).unwrap();
        fs::write(exact_dir.join("notes.txt"), b"important user file").unwrap();
        assert!(!is_verified_app_cache_dir(&exact_dir));
        assert!(ensure_task_cache_dir(&exact_dir).is_err());
        assert!(!exact_dir.join(OWNER_MARKER_FILE).exists());
        assert!(exact_dir.join("notes.txt").is_file());
        remove_task_cache_for_source(&clash_src, &clash_out);
        assert!(exact_dir.join("notes.txt").is_file());

        let _ = fs::remove_dir_all(&root);
    }
}
