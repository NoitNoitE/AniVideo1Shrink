use crate::config::AppConfig;
use crate::models::QbConnectionStatus;
use chrono::Utc;
use reqwest::Client;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct QbFileState {
    pub progress: f64,
    pub torrent_state: String,
    #[allow(dead_code)]
    pub torrent_name: String,
}

#[derive(Debug, Clone, Default)]
pub struct QbSnapshot {
    pub reachable: bool,
    pub version: Option<String>,
    pub active_torrents: usize,
    pub files: HashMap<String, QbFileState>,
    pub failed_torrents: usize,
    pub incomplete_roots: Vec<String>,
    pub message: String,
}

impl QbSnapshot {
    pub fn is_path_affected_by_incomplete(&self, norm_path: &str) -> bool {
        if self.failed_torrents == 0 {
            return false;
        }
        if self.incomplete_roots.is_empty() {
            return true;
        }
        let sep = if cfg!(windows) { '\\' } else { '/' };
        self.incomplete_roots.iter().any(|root| {
            let r = root.trim_end_matches(sep);
            let p = norm_path.trim_end_matches(sep);
            p == r
                || p.starts_with(&format!("{}{}", r, sep))
                || r.starts_with(&format!("{}{}", p, sep))
        })
    }
}

#[derive(Debug, Deserialize)]
struct TorrentInfo {
    hash: String,
    name: String,
    state: String,
    #[serde(default)]
    save_path: String,
    #[serde(default)]
    content_path: String,
    #[serde(default)]
    progress: f64,
}

#[derive(Debug, Deserialize)]
struct TorrentFile {
    name: String,
    #[serde(default)]
    progress: f64,
}

#[derive(Clone)]
pub struct QbClient {
    client: Client,
}

impl QbClient {
    pub fn new() -> Self {
        let client = Client::builder()
            .cookie_store(true)
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_else(|_| Client::new());
        Self { client }
    }

    async fn login_if_needed(&self, cfg: &AppConfig) -> Result<(), String> {
        let base = cfg.qb_url.trim_end_matches('/');
        if base.is_empty() {
            return Err("qBittorrent WebUI URL is empty".to_string());
        }
        let version_url = format!("{}/api/v2/app/version", base);
        let probe = self
            .client
            .get(&version_url)
            .send()
            .await
            .map_err(|e| format!("Cannot reach qBittorrent at {}: {}", base, e))?;

        if probe.status().is_success() {
            return Ok(());
        }

        if probe.status().as_u16() != 403 && probe.status().as_u16() != 401 {
            return Err(format!(
                "qBittorrent returned HTTP {} for {}",
                probe.status(),
                version_url
            ));
        }

        let login_url = format!("{}/api/v2/auth/login", base);
        let password = crate::secret::unprotect_secret(&cfg.qb_password)?;
        let resp = self
            .client
            .post(&login_url)
            .form(&[
                ("username", cfg.qb_username.as_str()),
                ("password", password.as_str()),
            ])
            .send()
            .await
            .map_err(|e| format!("qBittorrent login request failed: {}", e))?;

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if status.is_success() && body.trim().eq_ignore_ascii_case("Ok.") {
            Ok(())
        } else {
            Err(format!(
                "qBittorrent login rejected (HTTP {}): {}",
                status,
                body.trim()
            ))
        }
    }

    pub async fn test_connection(&self, cfg: &AppConfig) -> QbConnectionStatus {
        let checked_at = Some(Utc::now().to_rfc3339());
        if let Err(err) = self.login_if_needed(cfg).await {
            return QbConnectionStatus {
                connected: false,
                version: None,
                active_torrents: 0,
                message: err,
                checked_at,
            };
        }

        let base = cfg.qb_url.trim_end_matches('/');
        let version = match self
            .client
            .get(format!("{}/api/v2/app/version", base))
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => r.text().await.ok().map(|s| s.trim().to_string()),
            _ => None,
        };

        match self
            .client
            .get(format!("{}/api/v2/torrents/info", base))
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => {
                let torrents: Vec<TorrentInfo> = r.json().await.unwrap_or_default();
                let active = torrents
                    .iter()
                    .filter(|t| !is_completed_torrent_state(&t.state) || t.progress < 1.0)
                    .count();
                QbConnectionStatus {
                    connected: true,
                    version: version.clone(),
                    active_torrents: active,
                    message: format!(
                        "Connected{} ({} total torrents, {} downloading/active)",
                        version
                            .as_deref()
                            .map(|v| format!(" (qBittorrent {})", v))
                            .unwrap_or_default(),
                        torrents.len(),
                        active
                    ),
                    checked_at,
                }
            }
            Ok(r) => QbConnectionStatus {
                connected: false,
                version,
                active_torrents: 0,
                message: format!("qBittorrent torrents API returned HTTP {}", r.status()),
                checked_at,
            },
            Err(e) => QbConnectionStatus {
                connected: false,
                version,
                active_torrents: 0,
                message: format!("Failed querying qBittorrent torrents: {}", e),
                checked_at,
            },
        }
    }

    pub async fn fetch_snapshot(&self, cfg: &AppConfig) -> Result<QbSnapshot, String> {
        self.login_if_needed(cfg).await?;
        let base = cfg.qb_url.trim_end_matches('/');

        let version = match self
            .client
            .get(format!("{}/api/v2/app/version", base))
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => r.text().await.ok().map(|s| s.trim().to_string()),
            _ => None,
        };

        let torrents_resp = self
            .client
            .get(format!("{}/api/v2/torrents/info", base))
            .send()
            .await
            .map_err(|e| format!("Failed querying torrents/info: {}", e))?;
        if !torrents_resp.status().is_success() {
            return Err(format!(
                "torrents/info returned HTTP {}",
                torrents_resp.status()
            ));
        }
        let torrents: Vec<TorrentInfo> = torrents_resp
            .json()
            .await
            .map_err(|e| format!("Invalid torrents/info JSON: {}", e))?;

        let norm_source = normalize_path_str(&cfg.source_dir);
        let active_torrents = torrents
            .iter()
            .filter(|t| !is_completed_torrent_state(&t.state) || t.progress < 1.0)
            .count();

        let mut files_map = HashMap::new();
        let mut failed_torrents = 0usize;
        let mut incomplete_roots = Vec::new();
        for t in &torrents {
            let norm_save = normalize_path_str(&t.save_path);
            let norm_content = normalize_path_str(&t.content_path);
            let relevant = (!norm_save.is_empty()
                && (norm_save.starts_with(&norm_source) || norm_source.starts_with(&norm_save)))
                || (!norm_content.is_empty() && norm_content.starts_with(&norm_source));
            if !relevant {
                continue;
            }

            let files_url = format!("{}/api/v2/torrents/files?hash={}", base, t.hash);
            let mut mapped_ok = false;
            if let Ok(resp) = self.client.get(&files_url).send().await {
                if resp.status().is_success() {
                    if let Ok(t_files) = resp.json::<Vec<TorrentFile>>().await {
                        mapped_ok = true;
                        for tf in t_files {
                            let full = join_qb_path(&t.save_path, &tf.name);
                            let key = normalize_path_str(&full);
                            files_map.insert(
                                key,
                                QbFileState {
                                    progress: tf.progress,
                                    torrent_state: t.state.clone(),
                                    torrent_name: t.name.clone(),
                                },
                            );
                        }
                    }
                }
            }
            if !mapped_ok {
                failed_torrents += 1;
                if !norm_content.is_empty() {
                    incomplete_roots.push(norm_content);
                } else if !norm_save.is_empty() {
                    incomplete_roots.push(norm_save);
                }
            }
        }

        let message = if failed_torrents > 0 {
            format!(
                "Synced {} mapped file(s) across {} torrent(s) ({} file lookup(s) failed — deferring unknown files)",
                files_map.len(),
                torrents.len(),
                failed_torrents
            )
        } else {
            format!(
                "Synced {} mapped file(s) across {} torrent(s)",
                files_map.len(),
                torrents.len()
            )
        };

        Ok(QbSnapshot {
            reachable: true,
            version,
            active_torrents,
            files: files_map,
            failed_torrents,
            incomplete_roots,
            message,
        })
    }
}

pub fn normalize_path_str(raw: &str) -> String {
    #[cfg(windows)]
    {
        let mut s = raw.trim().replace('/', "\\");
        while s.ends_with('\\') && !s.ends_with(":\\") && s.len() > 1 {
            s.pop();
        }
        s.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        let mut s = raw.trim().replace('\\', "/");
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

pub fn normalize_path(path: &Path) -> String {
    normalize_path_str(&path.to_string_lossy())
}

fn join_qb_path(save_path: &str, relative_name: &str) -> String {
    #[cfg(windows)]
    {
        let base = PathBuf::from(save_path.replace('/', "\\"));
        let rel = relative_name.replace('/', "\\");
        base.join(rel).to_string_lossy().to_string()
    }
    #[cfg(not(windows))]
    {
        let base = PathBuf::from(save_path.replace('\\', "/"));
        let rel = relative_name.replace('\\', "/");
        base.join(rel).to_string_lossy().to_string()
    }
}

pub fn is_completed_torrent_state(state: &str) -> bool {
    matches!(
        state,
        "uploading" | "stalledUP" | "queuedUP" | "forcedUP" | "pausedUP" | "stoppedUP"
    )
}

pub fn is_file_completed(state: &QbFileState) -> bool {
    state.progress >= 1.0 && is_completed_torrent_state(&state.torrent_state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_platform_paths() {
        #[cfg(windows)]
        {
            assert_eq!(
                normalize_path_str("C:/Media/Original/Show/ep01.mkv"),
                normalize_path_str(r"C:\Media\Original\Show\ep01.mkv")
            );
            assert_eq!(
                normalize_path_str(r"C:\Media\Original\"),
                r"c:\media\original"
            );
        }
        #[cfg(not(windows))]
        {
            assert_eq!(
                normalize_path_str("/mnt/Video/Original/"),
                if cfg!(target_os = "macos") {
                    "/mnt/video/original"
                } else {
                    "/mnt/Video/Original"
                }
            );
            assert_eq!(
                join_qb_path("/mnt/Video/Original", r"Show\ep01.mkv"),
                "/mnt/Video/Original/Show/ep01.mkv"
            );
        }
    }

    #[test]
    fn test_completion_states() {
        let done = QbFileState {
            progress: 1.0,
            torrent_state: "uploading".into(),
            torrent_name: "Show".into(),
        };
        assert!(is_file_completed(&done));

        let paused_up = QbFileState {
            progress: 1.0,
            torrent_state: "pausedUP".into(),
            torrent_name: "Show".into(),
        };
        assert!(is_file_completed(&paused_up));

        let downloading = QbFileState {
            progress: 0.99991,
            torrent_state: "queuedDL".into(),
            torrent_name: "Show".into(),
        };
        assert!(!is_file_completed(&downloading));

        let moving = QbFileState {
            progress: 1.0,
            torrent_state: "moving".into(),
            torrent_name: "Show".into(),
        };
        assert!(!is_file_completed(&moving));

        let paused_dl = QbFileState {
            progress: 1.0,
            torrent_state: "pausedDL".into(),
            torrent_name: "Show".into(),
        };
        assert!(!is_file_completed(&paused_dl));
    }

    #[tokio::test]
    async fn test_login_with_dpapi_protected_password() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            // Request 1: GET /api/v2/app/version -> 403 Forbidden
            let (mut s1, _) = listener.accept().await.unwrap();
            let mut buf1 = [0u8; 2048];
            let _ = s1.read(&mut buf1).await.unwrap();
            s1.write_all(
                b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 9\r\n\r\nForbidden",
            )
            .await
            .unwrap();
            drop(s1);

            // Request 2: POST /api/v2/auth/login -> verify plaintext password in body
            let (mut s2, _) = listener.accept().await.unwrap();
            let mut buf2 = [0u8; 4096];
            let n2 = s2.read(&mut buf2).await.unwrap();
            let req2 = String::from_utf8_lossy(&buf2[..n2]).to_string();
            assert!(req2.contains("username=admin"));
            assert!(req2.contains("password=dummy_pass_123"));
            s2.write_all(
                b"HTTP/1.1 200 OK\r\nConnection: close\r\nSet-Cookie: SID=abc123; Path=/\r\nContent-Length: 3\r\n\r\nOk.",
            )
            .await
            .unwrap();
        });

        let mut cfg = AppConfig::default();
        cfg.qb_url = format!("http://{}", addr);
        cfg.qb_username = "admin".to_string();
        cfg.qb_password = crate::secret::protect_secret("dummy_pass_123").unwrap();
        assert!(crate::secret::is_protected(&cfg.qb_password));

        let client = QbClient::new();
        client.login_if_needed(&cfg).await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn test_fetch_snapshot_tracks_failed_files_lookup_503() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let source_root = if cfg!(windows) {
            r"C:\Media\Original"
        } else {
            "/media/Original"
        };
        let ep_path = if cfg!(windows) {
            r"C:\Media\Original\ep01.mkv"
        } else {
            "/media/Original/ep01.mkv"
        };
        let json_save = source_root.replace('\\', r"\\");
        let json_content = ep_path.replace('\\', r"\\");

        let server = tokio::spawn(async move {
            for _ in 0..4 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = req.lines().next().unwrap_or("");
                if first_line.contains("/api/v2/app/version") {
                    sock.write_all(
                        b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 6\r\n\r\nv5.0.3",
                    )
                    .await
                    .unwrap();
                } else if first_line.contains("/api/v2/torrents/info") {
                    let body = format!(
                        r#"[{{"hash":"abc123","name":"Show","state":"downloading","save_path":"{}","content_path":"{}","progress":0.3}}]"#,
                        json_save, json_content
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                } else if first_line.contains("/api/v2/torrents/files") {
                    sock.write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 11\r\n\r\nunavailable",
                    )
                    .await
                    .unwrap();
                }
            }
        });

        let mut cfg = AppConfig::default();
        cfg.source_dir = source_root.to_string();
        cfg.qb_url = format!("http://{}", addr);

        let client = QbClient::new();
        let snap = client.fetch_snapshot(&cfg).await.unwrap();
        server.await.unwrap();

        assert!(snap.reachable);
        assert_eq!(snap.files.len(), 0);
        assert_eq!(snap.failed_torrents, 1);
        assert!(snap.is_path_affected_by_incomplete(&normalize_path_str(ep_path)));
        assert!(snap.message.contains("0 mapped file(s)"));
        assert!(snap.message.contains("1 file lookup(s) failed"));
    }
}
