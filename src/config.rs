use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Component, Path, PathBuf};

#[cfg(windows)]
use std::ffi::OsStr;
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;

#[cfg(windows)]
const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
#[cfg(windows)]
const MOVEFILE_WRITE_THROUGH: u32 = 0x8;

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn MoveFileExW(
        lpExistingFileName: *const u16,
        lpNewFileName: *const u16,
        dwFlags: u32,
    ) -> i32;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub enabled: bool,
    pub source_dir: String,
    pub output_dir: String,
    pub ffmpeg_path: String,
    pub ffprobe_path: String,
    pub video_extensions: Vec<String>,
    pub scan_interval_secs: u64,
    pub stability_secs: u64,
    pub qb_check_mode: String,
    pub qb_url: String,
    pub qb_username: String,
    pub qb_password: String,
    #[serde(default)]
    pub qb_password_scope: String,
    pub allow_encode_when_qb_offline: bool,
    pub video_encoder: String,
    pub container: String,
    pub crf: u8,
    pub preset: u8,
    pub pixel_format: String,
    pub svtav1_params: String,
    pub audio_codec: String,
    pub audio_bitrate: String,
    pub downmix_stereo: bool,
    pub sidecar_subtitle_mode: String,
    pub already_av1_action: String,
    pub max_height: u32,
    pub enable_chunk_cache: bool,
    pub chunk_duration_secs: u64,
}

fn default_library_dirs() -> (String, String) {
    let base = dirs::video_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join("Videos")))
        .unwrap_or_else(|| PathBuf::from("."));
    (
        base.join("Original").to_string_lossy().to_string(),
        base.join("Compressed").to_string_lossy().to_string(),
    )
}

impl Default for AppConfig {
    fn default() -> Self {
        let (source_dir, output_dir) = default_library_dirs();
        Self {
            enabled: false,
            source_dir,
            output_dir,
            ffmpeg_path: "ffmpeg".to_string(),
            ffprobe_path: "ffprobe".to_string(),
            video_extensions: vec![
                "mkv".into(),
                "mp4".into(),
                "avi".into(),
                "mov".into(),
                "m4v".into(),
                "ts".into(),
                "wmv".into(),
                "webm".into(),
            ],
            scan_interval_secs: 15,
            stability_secs: 15,
            qb_check_mode: "hybrid".to_string(),
            qb_url: "http://127.0.0.1:8080".to_string(),
            qb_username: "admin".to_string(),
            qb_password: String::new(),
            qb_password_scope: String::new(),
            allow_encode_when_qb_offline: true,
            video_encoder: "libsvtav1".to_string(),
            container: "mkv".to_string(),
            crf: 30,
            preset: 6,
            pixel_format: "yuv420p10le".to_string(),
            svtav1_params: "tune=0:film-grain=4".to_string(),
            audio_codec: "libopus".to_string(),
            audio_bitrate: "128k".to_string(),
            downmix_stereo: true,
            sidecar_subtitle_mode: "if_not_embedded".to_string(),
            already_av1_action: "copy".to_string(),
            max_height: 0,
            enable_chunk_cache: true,
            chunk_duration_secs: 120,
        }
    }
}

impl AppConfig {
    pub fn normalize(&mut self) {
        self.source_dir = self.source_dir.trim().to_string();
        self.output_dir = self.output_dir.trim().to_string();
        self.ffmpeg_path = if self.ffmpeg_path.trim().is_empty() {
            "ffmpeg".to_string()
        } else {
            self.ffmpeg_path.trim().to_string()
        };
        self.ffprobe_path = if self.ffprobe_path.trim().is_empty() {
            "ffprobe".to_string()
        } else {
            self.ffprobe_path.trim().to_string()
        };
        self.video_extensions = self
            .video_extensions
            .iter()
            .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|e| !e.is_empty())
            .collect();
        if self.video_extensions.is_empty() {
            self.video_extensions = Self::default().video_extensions;
        }
        self.scan_interval_secs = self.scan_interval_secs.clamp(5, 3600);
        self.stability_secs = self.stability_secs.clamp(3, 600);
        if !matches!(
            self.qb_check_mode.as_str(),
            "hybrid" | "qbittorrent_only" | "filesystem_only"
        ) {
            self.qb_check_mode = "hybrid".to_string();
        }
        self.qb_url = self.qb_url.trim().trim_end_matches('/').to_string();
        if !matches!(self.container.as_str(), "mkv" | "mp4") {
            self.container = "mkv".to_string();
        }
        self.crf = self.crf.clamp(10, 63);
        self.preset = self.preset.clamp(0, 13);
        if !matches!(
            self.sidecar_subtitle_mode.as_str(),
            "if_not_embedded" | "always" | "never"
        ) {
            self.sidecar_subtitle_mode = "if_not_embedded".to_string();
        }
        if !matches!(
            self.already_av1_action.as_str(),
            "copy" | "skip" | "reencode"
        ) {
            self.already_av1_action = "copy".to_string();
        }
        self.chunk_duration_secs = self.chunk_duration_secs.clamp(30, 1800);
    }

    pub fn validate_directories(&self) -> Result<(), String> {
        let src = self.source_dir.trim();
        let dst = self.output_dir.trim();
        if src.is_empty() {
            return Err("Source directory cannot be empty".to_string());
        }
        if dst.is_empty() {
            return Err("Output directory cannot be empty".to_string());
        }
        if paths_overlap(Path::new(src), Path::new(dst)) {
            return Err(format!(
                "Source directory ({}) and output directory ({}) cannot be equal or nested inside each other",
                src, dst
            ));
        }
        Ok(())
    }
}

pub fn strip_verbatim_prefix(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{}", rest))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p.to_path_buf()
    }
}

fn lexically_clean_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let abs = strip_verbatim_prefix(&abs);
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            _ => out.push(comp.as_os_str()),
        }
    }
    out
}

pub fn canonical_normalized_path(path: &Path) -> String {
    if path.as_os_str().is_empty() {
        return String::new();
    }
    let resolved = if let Ok(canon) = fs::canonicalize(path) {
        strip_verbatim_prefix(&canon)
    } else {
        let cleaned = lexically_clean_path(path);
        let mut suffix: Vec<std::ffi::OsString> = Vec::new();
        let mut cur = cleaned.as_path();
        let mut resolved_opt: Option<PathBuf> = None;
        loop {
            if cur.exists() {
                if let Ok(canon) = fs::canonicalize(cur) {
                    let mut p = strip_verbatim_prefix(&canon);
                    for comp in suffix.iter().rev() {
                        p.push(comp);
                    }
                    resolved_opt = Some(p);
                    break;
                }
            }
            match (cur.file_name(), cur.parent()) {
                (Some(name), Some(parent)) => {
                    suffix.push(name.to_os_string());
                    cur = parent;
                }
                _ => break,
            }
        }
        resolved_opt.unwrap_or(cleaned)
    };

    #[cfg(windows)]
    {
        let mut s = resolved.to_string_lossy().replace('/', "\\");
        while s.ends_with('\\') && !s.ends_with(":\\") && s.len() > 1 {
            s.pop();
        }
        s.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        let mut s = resolved.to_string_lossy().replace('\\', "/");
        while s.ends_with('/') && s.len() > 1 {
            s.pop();
        }
        #[cfg(target_os = "macos")]
        {
            s.to_ascii_lowercase()
        }
        #[cfg(not(target_os = "macos"))]
        {
            s
        }
    }
}

pub fn paths_overlap(a: &Path, b: &Path) -> bool {
    let na = canonical_normalized_path(a);
    let nb = canonical_normalized_path(b);
    if na.is_empty() || nb.is_empty() {
        return false;
    }
    if na == nb {
        return true;
    }
    let sep = if cfg!(windows) { '\\' } else { '/' };
    let a_prefix = if na.ends_with(sep) {
        na.clone()
    } else {
        format!("{}{}", na, sep)
    };
    let b_prefix = if nb.ends_with(sep) {
        nb.clone()
    } else {
        format!("{}{}", nb, sep)
    };
    nb.starts_with(&a_prefix) || na.starts_with(&b_prefix)
}

pub fn qb_credential_scope(qb_url: &str, qb_username: &str) -> String {
    let trimmed = qb_url.trim();
    let Ok(url) = reqwest::Url::parse(trimmed) else {
        return String::new();
    };
    let Some(host) = url.host_str() else {
        return String::new();
    };
    let scheme = url.scheme().to_ascii_lowercase();
    let port = url.port_or_known_default().unwrap_or(0);
    format!(
        "{}://{}:{}|{}",
        scheme,
        host.to_ascii_lowercase(),
        port,
        qb_username.trim()
    )
}

pub fn to_extended_win_path(path: &Path) -> PathBuf {
    if path.as_os_str().is_empty() {
        return PathBuf::new();
    }
    let cleaned = lexically_clean_path(path);
    #[cfg(windows)]
    {
        let s = cleaned.to_string_lossy();
        if s.starts_with(r"\\?\") {
            cleaned
        } else if let Some(rest) = s.strip_prefix(r"\\") {
            PathBuf::from(format!(r"\\?\UNC\{}", rest))
        } else {
            PathBuf::from(format!(r"\\?\{}", s))
        }
    }
    #[cfg(not(windows))]
    {
        cleaned
    }
}

#[cfg(windows)]
fn to_wide_null(path: &Path) -> Vec<u16> {
    let ext = to_extended_win_path(path);
    OsStr::new(ext.as_os_str())
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub fn atomic_publish_file(src_tmp: &Path, dst: &Path, allow_overwrite: bool) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        let ext_parent = to_extended_win_path(parent);
        fs::create_dir_all(&ext_parent)
            .map_err(|e| format!("Failed creating parent directory {:?}: {}", parent, e))?;
    }
    #[cfg(windows)]
    {
        let flags = if allow_overwrite {
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH
        } else {
            MOVEFILE_WRITE_THROUGH
        };
        let w_src = to_wide_null(src_tmp);
        let w_dst = to_wide_null(dst);
        let ok = unsafe { MoveFileExW(w_src.as_ptr(), w_dst.as_ptr(), flags) };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!(
                "Failed publishing {:?} -> {:?}: {}",
                src_tmp, dst, err
            ));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        if !allow_overwrite {
            return match fs::hard_link(src_tmp, dst) {
                Ok(()) => {
                    let _ = fs::remove_file(src_tmp);
                    Ok(())
                }
                Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
                    if dst.exists() {
                        return Err(format!(
                            "Refusing unexpected overwrite of existing file {:?}",
                            dst
                        ));
                    }
                    fs::rename(src_tmp, dst).map_err(|re| {
                        format!("Failed renaming {:?} -> {:?}: {}", src_tmp, dst, re)
                    })
                }
                Err(e) => Err(format!(
                    "Failed linking {:?} -> {:?} (destination may already exist): {}",
                    src_tmp, dst, e
                )),
            };
        }
        fs::rename(src_tmp, dst).map_err(|e| {
            format!("Failed renaming {:?} -> {:?}: {}", src_tmp, dst, e)
        })
    }
}

pub fn atomic_replace_file(src_tmp: &Path, dst: &Path) -> Result<(), String> {
    atomic_publish_file(src_tmp, dst, true)
}

pub fn app_data_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("ANIVIDEO1SHRINK_DATA_DIR") {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    let base = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
    base.join("AniVideo1Shrink")
}

pub fn config_file_path() -> PathBuf {
    app_data_dir().join("config.json")
}

pub fn state_file_path() -> PathBuf {
    app_data_dir().join("state.json")
}

pub fn write_atomic(path: &Path, content: &str) -> Result<(), String> {
    use std::io::Write;

    let ext_path = to_extended_win_path(path);
    if let Some(parent) = ext_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Failed creating {:?}: {}", parent, e))?;
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let tmp = parent.join(format!("{}.{}.tmp", fname, uuid::Uuid::new_v4()));
    let ext_tmp = to_extended_win_path(&tmp);

    {
        let mut f = fs::File::create(&ext_tmp)
            .map_err(|e| format!("Failed creating temp file {:?}: {}", tmp, e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
        }
        if let Err(e) = f.write_all(content.as_bytes()) {
            let _ = fs::remove_file(&ext_tmp);
            return Err(format!("Failed writing {:?}: {}", tmp, e));
        }
        if let Err(e) = f.sync_all() {
            let _ = fs::remove_file(&ext_tmp);
            return Err(format!("Failed syncing {:?}: {}", tmp, e));
        }
    }

    if let Err(e) = atomic_replace_file(&ext_tmp, &ext_path) {
        let _ = fs::remove_file(&ext_tmp);
        return Err(e);
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct ConfigLoadResult {
    pub config: AppConfig,
    pub load_error: Option<String>,
    pub writes_suspended: bool,
}

pub fn load_or_create_config() -> ConfigLoadResult {
    load_or_create_config_at(&config_file_path())
}

pub fn load_or_create_config_at(path: &Path) -> ConfigLoadResult {
    if !path.exists() {
        let mut cfg = AppConfig::default();
        cfg.normalize();
        let err = save_config_at(&cfg, path).err();
        return ConfigLoadResult {
            config: cfg,
            load_error: err,
            writes_suspended: false,
        };
    }

    let raw = match fs::read_to_string(path) {
        Ok(r) => r,
        Err(e) => {
            let mut cfg = AppConfig::default();
            cfg.enabled = false;
            cfg.normalize();
            return ConfigLoadResult {
                config: cfg,
                load_error: Some(format!(
                    "Failed reading config file {:?}: {}. Original file preserved; config writes suspended until Reset or repair.",
                    path, e
                )),
                writes_suspended: true,
            };
        }
    };

    match serde_json::from_str::<AppConfig>(&raw) {
        Ok(mut cfg) => {
            cfg.normalize();
            let mut changed = false;
            if !cfg.qb_password.is_empty() && !crate::secret::is_protected(&cfg.qb_password) {
                if let Ok(enc) = crate::secret::protect_secret(&cfg.qb_password) {
                    cfg.qb_password = enc;
                    changed = true;
                }
            }
            if !cfg.qb_password.is_empty() && cfg.qb_password_scope.is_empty() {
                cfg.qb_password_scope = qb_credential_scope(&cfg.qb_url, &cfg.qb_username);
                changed = true;
            }
            if changed {
                let _ = save_config_at(&cfg, path);
            }
            ConfigLoadResult {
                config: cfg,
                load_error: None,
                writes_suspended: false,
            }
        }
        Err(e) => {
            let mut cfg = AppConfig::default();
            cfg.enabled = false;
            cfg.normalize();
            ConfigLoadResult {
                config: cfg,
                load_error: Some(format!(
                    "Malformed config file {:?}: {}. Original file preserved; config writes suspended until Reset or repair.",
                    path, e
                )),
                writes_suspended: true,
            }
        }
    }
}

pub fn backup_corrupt_config_if_exists() -> Result<Option<PathBuf>, String> {
    let path = config_file_path();
    if !path.exists() {
        return Ok(None);
    }
    let ts = chrono::Utc::now().format("%Y%m%d_%H%M%S");
    let fname = format!("config.json.corrupt.{}.bak", ts);
    let backup = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(fname);
    fs::copy(&path, &backup)
        .map_err(|e| format!("Failed backing up {:?} -> {:?}: {}", path, backup, e))?;
    Ok(Some(backup))
}

pub fn save_config_at(cfg: &AppConfig, path: &Path) -> Result<(), String> {
    let mut copy = cfg.clone();
    copy.normalize();
    if copy.qb_password.is_empty() {
        copy.qb_password_scope.clear();
    } else {
        if !crate::secret::is_protected(&copy.qb_password) {
            copy.qb_password = crate::secret::protect_secret(&copy.qb_password)?;
        }
        if copy.qb_password_scope.is_empty() {
            copy.qb_password_scope = qb_credential_scope(&copy.qb_url, &copy.qb_username);
        }
    }
    let json = serde_json::to_string_pretty(&copy)
        .map_err(|e| format!("Failed serializing config: {}", e))?;
    write_atomic(path, &json)
}

pub fn save_config(cfg: &AppConfig) -> Result<(), String> {
    save_config_at(cfg, &config_file_path())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("{}_{}_{}", prefix, std::process::id(), nanos))
    }

    #[test]
    fn test_paths_overlap_and_validate_directories() {
        let base = std::env::temp_dir().join("av1_overlap_unit");
        assert!(paths_overlap(&base.join("Original"), &base.join("Original")));
        assert!(paths_overlap(
            &base.join("Original"),
            &base.join("Original").join("Compressed")
        ));
        assert!(paths_overlap(
            &base.join("Original").join("Sub"),
            &base.join("Original")
        ));
        assert!(!paths_overlap(
            &base.join("Original"),
            &base.join("Original2")
        ));
        assert!(!paths_overlap(
            &base.join("Original"),
            &base.join("Compressed")
        ));

        let mut bad_cfg = AppConfig::default();
        bad_cfg.source_dir = base.join("Root").to_string_lossy().to_string();
        bad_cfg.output_dir = base.join("Root").join("Out").to_string_lossy().to_string();
        assert!(bad_cfg.validate_directories().is_err());

        let mut ok_cfg = AppConfig::default();
        ok_cfg.source_dir = base.join("Original").to_string_lossy().to_string();
        ok_cfg.output_dir = base.join("Compressed").to_string_lossy().to_string();
        assert!(ok_cfg.validate_directories().is_ok());
    }

    #[test]
    fn test_malformed_config_preserved_and_writes_suspended() {
        let root = unique_dir("av1_malformed_cfg");
        fs::create_dir_all(&root).unwrap();
        let cfg_path = root.join("config.json");
        let bad_content = "{ broken json ::: \"qb_password\": \"dpapi:keepme\" ";
        fs::write(&cfg_path, bad_content).unwrap();

        let res = load_or_create_config_at(&cfg_path);
        assert!(res.writes_suspended);
        assert!(res.load_error.is_some());
        assert!(!res.config.enabled);
        assert_eq!(fs::read_to_string(&cfg_path).unwrap(), bad_content);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_atomic_publish_refuses_unexpected_overwrite_and_replaces_when_allowed() {
        let root = unique_dir("av1_atomic_pub");
        fs::create_dir_all(&root).unwrap();
        let dst = root.join("out.mkv");
        let tmp1 = root.join("tmp1.mkv");
        let tmp2 = root.join("tmp2.mkv");

        fs::write(&dst, b"existing").unwrap();
        fs::write(&tmp1, b"unexpected-new").unwrap();
        assert!(atomic_publish_file(&tmp1, &dst, false).is_err());
        assert_eq!(fs::read(&dst).unwrap(), b"existing");

        fs::write(&tmp2, b"intentional-replace").unwrap();
        atomic_publish_file(&tmp2, &dst, true).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"intentional-replace");
        assert!(!tmp2.exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_qb_credential_scope_and_long_windows_staging_publish() {
        assert_eq!(
            qb_credential_scope("http://127.0.0.1:8080/", "admin"),
            "http://127.0.0.1:8080|admin"
        );
        assert_eq!(
            qb_credential_scope("HTTP://LOCALHOST/sub", "admin"),
            "http://localhost:80|admin"
        );
        assert_ne!(
            qb_credential_scope("http://127.0.0.1:8080", "admin"),
            qb_credential_scope("http://192.168.1.50:8080", "admin")
        );
        assert_ne!(
            qb_credential_scope("http://127.0.0.1:8080", "admin"),
            qb_credential_scope("http://127.0.0.1:8080", "other")
        );

        let root = unique_dir("av1_longpath");
        let deep_cache = root
            .join("a".repeat(80))
            .join("b".repeat(80))
            .join(".av1_123456789abc.av1cache");
        let ext_cache = to_extended_win_path(&deep_cache);
        fs::create_dir_all(&ext_cache).unwrap();

        let long_staging = deep_cache.join(format!("stage_{}.mkv", "x".repeat(80)));
        assert!(
            long_staging.to_string_lossy().len() > 265,
            "expected >265 chars, got {}",
            long_staging.to_string_lossy().len()
        );
        let ext_staging = to_extended_win_path(&long_staging);
        fs::write(&ext_staging, b"long-staging-payload").unwrap();

        let dst = root.join("short_out.mkv");
        atomic_publish_file(&long_staging, &dst, false).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"long-staging-payload");

        let manifest_path = deep_cache.join("manifest.json");
        write_atomic(&manifest_path, "{\"ok\":true}").unwrap();
        assert_eq!(
            fs::read_to_string(to_extended_win_path(&manifest_path)).unwrap(),
            "{\"ok\":true}"
        );

        let _ = fs::remove_dir_all(to_extended_win_path(&root));
    }
}
