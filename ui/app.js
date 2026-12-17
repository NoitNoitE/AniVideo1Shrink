const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

let latestSnapshot = null;
let configDirty = false;

const el = (id) => document.getElementById(id);

function escapeHtml(str) {
  return String(str ?? "")
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}

function formatBytes(bytes) {
  if (!bytes || bytes <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let val = bytes;
  let idx = 0;
  while (val >= 1024 && idx < units.length - 1) {
    val /= 1024;
    idx++;
  }
  return `${val.toFixed(idx === 0 ? 0 : 2)} ${units[idx]}`;
}

function formatEta(secs) {
  if (secs == null) return "ETA -";
  const h = Math.floor(secs / 3600);
  const m = Math.floor((secs % 3600) / 60);
  const s = secs % 60;
  if (h > 0) return `ETA ${h}h ${m}m`;
  if (m > 0) return `ETA ${m}m ${s}s`;
  return `ETA ${s}s`;
}

function formatTimestamp(ts) {
  if (!ts) return "";
  try {
    return new Date(ts).toLocaleTimeString();
  } catch {
    return ts;
  }
}

function populateConfigForm(cfg, qbPasswordConfigured) {
  el("cfgSourceDir").value = cfg.source_dir || "";
  el("cfgOutputDir").value = cfg.output_dir || "";
  el("cfgFfmpegPath").value = cfg.ffmpeg_path || "ffmpeg";
  el("cfgFfprobePath").value = cfg.ffprobe_path || "ffprobe";
  el("cfgVideoExts").value = (cfg.video_extensions || []).join(", ");
  el("cfgScanInterval").value = cfg.scan_interval_secs ?? 15;
  el("cfgStabilitySecs").value = cfg.stability_secs ?? 15;

  el("cfgQbMode").value = cfg.qb_check_mode || "hybrid";
  el("cfgQbUrl").value = cfg.qb_url || "";
  el("cfgQbUser").value = cfg.qb_username || "";
  el("cfgQbPass").value = "";
  el("cfgQbPass").placeholder = qbPasswordConfigured
    ? "Saved — leave blank to keep"
    : "Leave blank if localhost auth bypassed";
  el("cfgClearQbPass").checked = false;
  el("cfgAllowOffline").checked = !!cfg.allow_encode_when_qb_offline;

  el("cfgVideoEncoder").value = cfg.video_encoder || "libsvtav1";
  el("cfgContainer").value = cfg.container || "mkv";
  el("cfgCrf").value = cfg.crf ?? 30;
  el("cfgPreset").value = cfg.preset ?? 6;
  el("cfgPixFmt").value = cfg.pixel_format || "yuv420p10le";
  el("cfgSvtParams").value = cfg.svtav1_params || "";
  el("cfgAudioCodec").value = cfg.audio_codec || "libopus";
  el("cfgAudioBitrate").value = cfg.audio_bitrate || "128k";
  el("cfgMaxHeight").value = cfg.max_height ?? 0;
  el("cfgSidecarSubMode").value = cfg.sidecar_subtitle_mode || "if_not_embedded";
  el("cfgAlreadyAv1").value = cfg.already_av1_action || "copy";
  el("cfgChunkDurationSecs").value = cfg.chunk_duration_secs ?? 120;
  el("cfgEnableChunkCache").checked = cfg.enable_chunk_cache !== false;
  el("cfgDownmixStereo").checked = !!cfg.downmix_stereo;
  configDirty = false;
}

function parseNumOr(raw, fallback) {
  const s = String(raw ?? "").trim();
  if (s === "") return fallback;
  const n = Number(s);
  return Number.isFinite(n) ? n : fallback;
}

function readConfigForm() {
  const base = latestSnapshot?.config || {};
  return {
    ...base,
    enabled: el("enableToggle").checked,
    source_dir: el("cfgSourceDir").value.trim(),
    output_dir: el("cfgOutputDir").value.trim(),
    ffmpeg_path: el("cfgFfmpegPath").value.trim(),
    ffprobe_path: el("cfgFfprobePath").value.trim(),
    video_extensions: el("cfgVideoExts")
      .value.split(",")
      .map((s) => s.trim().replace(/^\./, "").toLowerCase())
      .filter(Boolean),
    scan_interval_secs: parseNumOr(el("cfgScanInterval").value, 15),
    stability_secs: parseNumOr(el("cfgStabilitySecs").value, 15),
    qb_check_mode: el("cfgQbMode").value,
    qb_url: el("cfgQbUrl").value.trim(),
    qb_username: el("cfgQbUser").value.trim(),
    qb_password: el("cfgQbPass").value,
    allow_encode_when_qb_offline: el("cfgAllowOffline").checked,
    video_encoder: el("cfgVideoEncoder").value,
    container: el("cfgContainer").value,
    crf: parseNumOr(el("cfgCrf").value, 30),
    preset: parseNumOr(el("cfgPreset").value, 6),
    pixel_format: el("cfgPixFmt").value,
    svtav1_params: el("cfgSvtParams").value.trim(),
    audio_codec: el("cfgAudioCodec").value,
    audio_bitrate: el("cfgAudioBitrate").value.trim() || "128k",
    max_height: parseNumOr(el("cfgMaxHeight").value, 0),
    sidecar_subtitle_mode: el("cfgSidecarSubMode").value,
    already_av1_action: el("cfgAlreadyAv1").value,
    chunk_duration_secs: parseNumOr(el("cfgChunkDurationSecs").value, 120),
    enable_chunk_cache: el("cfgEnableChunkCache").checked,
    downmix_stereo: el("cfgDownmixStereo").checked,
  };
}

function renderSnapshot(snap) {
  latestSnapshot = snap;

  // Toggle
  el("enableToggle").checked = !!snap.config.enabled;
  el("enableLabel").textContent = snap.config.enabled ? "Enabled" : "Disabled";

  if (snap.config_error) {
    el("saveToast").textContent = `Config error: ${snap.config_error}`;
  }

  // qBittorrent status badge
  const qbBadge = el("qbBadge");
  qbBadge.title = snap.qb_status.message || "";
  if (snap.config.qb_check_mode === "filesystem_only") {
    qbBadge.className = "pill pill-muted";
    qbBadge.textContent = "qBittorrent: FS Only";
  } else if (snap.qb_status.connected) {
    qbBadge.className = "pill pill-ok";
    qbBadge.textContent = `qBittorrent: Online (${snap.qb_status.active_torrents} active)`;
  } else {
    qbBadge.className = "pill pill-warn";
    qbBadge.textContent = "qBittorrent: Offline";
  }

  // Scan badge
  const scanBadge = el("scanBadge");
  if (snap.is_scanning) {
    scanBadge.className = "pill pill-info";
    scanBadge.textContent = "Scanning...";
  } else if (snap.active_job_id) {
    scanBadge.className = "pill pill-info";
    scanBadge.textContent = "Encoding...";
  } else {
    scanBadge.className = "pill pill-muted";
    scanBadge.textContent = snap.config.enabled ? "Watching" : "Paused";
  }

  // Stats
  el("statQueued").textContent = snap.stats.queued;
  el("statWaiting").textContent = snap.stats.waiting;
  el("statCompleted").textContent = snap.stats.completed;
  el("statFailed").textContent = snap.stats.failed;

  // Active job card
  const activeJob = snap.jobs.find((j) => j.id === snap.active_job_id);
  const activeCard = el("activeCard");
  const cancelBtn = el("cancelActiveBtn");
  if (activeJob) {
    activeCard.classList.remove("hidden");
    cancelBtn.classList.remove("hidden");
    el("activeTitle").textContent = activeJob.relative_path;
    el("activeDetail").textContent = `${activeJob.source_codec || "?"} -> ${snap.config.video_encoder} | ${activeJob.status_detail}`;
    el("activePct").textContent = `${(activeJob.progress_pct || 0).toFixed(1)}%`;
    el("activeSpeed").textContent =
      activeJob.fps != null || activeJob.speed != null
        ? `${activeJob.fps ? activeJob.fps.toFixed(1) + " fps" : ""} ${activeJob.speed ? activeJob.speed.toFixed(2) + "x" : ""}`.trim()
        : "-";
    el("activeEta").textContent = formatEta(activeJob.eta_secs);
    el("activeProgressBar").style.width = `${Math.min(100, activeJob.progress_pct || 0)}%`;
  } else {
    activeCard.classList.add("hidden");
    cancelBtn.classList.add("hidden");
  }

  renderJobsTable(snap.jobs);
  renderLogs(snap.logs);

  if (!configDirty) {
    populateConfigForm(snap.config, !!snap.qb_password_configured);
  }
}

function renderJobsTable(jobs) {
  const filterStatus = el("statusFilter").value;
  const query = el("searchInput").value.trim().toLowerCase();

  const filtered = jobs.filter((j) => {
    if (filterStatus !== "all" && j.status !== filterStatus) return false;
    if (query && !j.relative_path.toLowerCase().includes(query)) return false;
    return true;
  });

  // Show active/queued/waiting/failed first, then recent
  const priority = {
    encoding: 0,
    copying: 0,
    queued: 1,
    waiting_download: 2,
    failed: 3,
    cancelled: 4,
    completed: 5,
    skipped: 6,
  };
  filtered.sort((a, b) => (priority[a.status] ?? 9) - (priority[b.status] ?? 9));

  const tbody = el("jobsTbody");
  if (filtered.length === 0) {
    tbody.innerHTML = `<tr><td colspan="5" class="empty-cell">No matching jobs.</td></tr>`;
    return;
  }

  tbody.innerHTML = filtered
    .map((j) => {
      const sizeStr = j.output_size
        ? `${formatBytes(j.source_size)} -> ${formatBytes(j.output_size)}`
        : formatBytes(j.source_size);
      const fk = j.failure_kind || "";
      const isBlockedDest =
        fk === "unverified_destination" || fk === "legacy_needs_adoption";
      const isCollision = fk === "output_collision";
      const canRetry =
        (j.status === "failed" && !isBlockedDest && !isCollision) ||
        j.status === "cancelled" ||
        j.status === "skipped";
      const retryLabel =
        fk === "subtitle_error" || j.subtitle_error ? "Retry Subs" : "Retry";
      const canRemove = j.status !== "encoding" && j.status !== "copying";
      const hasCache = (j.cache_chunks_total || 0) > 0 && canRemove;
      const chunkNote =
        (j.cache_chunks_total || 0) > 0
          ? ` (Chunks: ${j.cache_chunks_done || 0}/${j.cache_chunks_total})`
          : "";
      const openTarget = j.status === "completed" ? j.output_path : j.source_path;

      return `
        <tr>
          <td class="path-cell">
            <div>${escapeHtml(j.relative_path)}</div>
            <div class="subline ${j.error ? "error-text" : ""}">
              ${escapeHtml(j.error || j.status_detail || "")}
            </div>
          </td>
          <td>
            <span class="status-badge status-${escapeHtml(j.status)}">
              ${escapeHtml(j.status.replace("_", " "))}
            </span>
          </td>
          <td>
            <div class="mini-progress"><div style="width:${Math.min(100, j.progress_pct || 0)}%"></div></div>
            <div class="subline">${(j.progress_pct || 0).toFixed(1)}%${escapeHtml(chunkNote)}</div>
          </td>
          <td>${escapeHtml(sizeStr)}</td>
          <td class="actions-cell"><div class="actions-wrap">
            <button class="btn btn-secondary btn-xs" data-action="open" data-path="${escapeHtml(openTarget)}">Open Folder</button>
            ${canRetry ? `<button class="btn btn-primary btn-xs" data-action="retry" data-id="${escapeHtml(j.id)}">${retryLabel}</button>` : ""}
            ${j.status === "failed" && isBlockedDest ? `<button class="btn btn-primary btn-xs" data-action="adopt" data-id="${escapeHtml(j.id)}">Adopt</button><button class="btn btn-secondary btn-xs" data-action="replace" data-id="${escapeHtml(j.id)}">Replace</button>` : ""}
            ${hasCache ? `<button class="btn btn-secondary btn-xs" data-action="clear-cache" data-id="${escapeHtml(j.id)}">Clear Cache</button>` : ""}
            ${canRemove ? `<button class="btn btn-secondary btn-xs" data-action="remove" data-id="${escapeHtml(j.id)}">Remove</button>` : ""}
          </div></td>
        </tr>
      `;
    })
    .join("");
}

function renderLogs(logs) {
  const box = el("logsContainer");
  if (!logs || logs.length === 0) {
    box.innerHTML = `<div class="muted">No logs yet.</div>`;
    return;
  }
  box.innerHTML = logs
    .map(
      (l) => `
      <div class="log-row">
        <span class="log-ts">${escapeHtml(formatTimestamp(l.timestamp))}</span>
        <span class="log-lvl log-lvl-${escapeHtml(l.level)}">${escapeHtml(l.level)}</span>
        <span>${escapeHtml(l.message)}</span>
      </div>
    `
    )
    .join("");
}

const THEME_KEY = "anivideo1shrink-theme";

function applyTheme(theme) {
  document.documentElement.dataset.theme = theme === "light" ? "light" : "dark";
}

function initTheme() {
  let saved = "dark";
  try {
    saved = localStorage.getItem(THEME_KEY) || "dark";
  } catch {
    saved = "dark";
  }
  applyTheme(saved);
}

function setupEvents() {
  el("themeToggleBtn").addEventListener("click", () => {
    const next = document.documentElement.dataset.theme === "light" ? "dark" : "light";
    applyTheme(next);
    try {
      localStorage.setItem(THEME_KEY, next);
    } catch {
      /* storage unavailable; theme applies for this session only */
    }
  });

  // Tabs
  document.querySelectorAll(".tab").forEach((btn) => {
    btn.addEventListener("click", () => {
      document.querySelectorAll(".tab").forEach((b) => {
        b.classList.remove("active");
        b.setAttribute("aria-selected", "false");
      });
      document.querySelectorAll(".tab-panel").forEach((p) => p.classList.remove("active"));
      btn.classList.add("active");
      btn.setAttribute("aria-selected", "true");
      el(`tab-${btn.dataset.tab}`).classList.add("active");
    });
  });

  // Enable / Disable switch
  el("enableToggle").addEventListener("change", async (e) => {
    try {
      const snap = await invoke("set_enabled", { enabled: e.target.checked });
      renderSnapshot(snap);
    } catch (err) {
      e.target.checked = !e.target.checked;
      alert(`Failed updating enabled state: ${err}`);
    }
  });

  el("scanNowBtn").addEventListener("click", async () => {
    await invoke("trigger_scan");
  });

  el("cancelActiveBtn").addEventListener("click", async () => {
    try {
      await invoke("cancel_active_job");
    } catch (err) {
      alert(String(err));
    }
  });

  el("clearAllCachesBtn").addEventListener("click", async () => {
    try {
      await invoke("clear_all_caches");
    } catch (err) {
      alert(String(err));
    }
  });

  el("clearFinishedBtn").addEventListener("click", async () => {
    await invoke("clear_finished_jobs");
  });

  el("clearLogsBtn").addEventListener("click", async () => {
    await invoke("clear_logs");
  });

  el("statusFilter").addEventListener("change", () => {
    if (latestSnapshot) renderJobsTable(latestSnapshot.jobs);
  });

  el("searchInput").addEventListener("input", () => {
    if (latestSnapshot) renderJobsTable(latestSnapshot.jobs);
  });

  el("jobsTbody").addEventListener("click", async (e) => {
    const btn = e.target.closest("button[data-action]");
    if (!btn) return;
    const action = btn.dataset.action;
    try {
      if (action === "retry") {
        await invoke("retry_job", { jobId: btn.dataset.id });
      } else if (action === "adopt") {
        await invoke("adopt_existing_output", { jobId: btn.dataset.id });
      } else if (action === "replace") {
        await invoke("replace_destination_job", { jobId: btn.dataset.id });
      } else if (action === "clear-cache") {
        await invoke("clear_job_cache", { jobId: btn.dataset.id });
      } else if (action === "remove") {
        await invoke("remove_job", { jobId: btn.dataset.id });
      } else if (action === "open") {
        await invoke("open_path_in_explorer", { path: btn.dataset.path });
      }
    } catch (err) {
      alert(String(err));
    }
  });

  // Config dirty tracking
  el("configForm").addEventListener("input", () => {
    configDirty = true;
    el("saveToast").textContent = "Unsaved changes";
  });
  el("configForm").addEventListener("change", () => {
    configDirty = true;
    el("saveToast").textContent = "Unsaved changes";
  });

  el("configForm").addEventListener("submit", async (e) => {
    e.preventDefault();
    try {
      const cfg = readConfigForm();
      const clearQbPassword = el("cfgClearQbPass").checked;
      const snap = await invoke("save_config", { config: cfg, clearQbPassword });
      configDirty = false;
      el("cfgQbPass").value = "";
      el("cfgClearQbPass").checked = false;
      el("saveToast").textContent = "Saved!";
      renderSnapshot(snap);
    } catch (err) {
      el("saveToast").textContent = `Error: ${err}`;
    }
  });

  el("resetConfigBtn").addEventListener("click", async () => {
    const snap = await invoke("reset_config");
    configDirty = false;
    el("saveToast").textContent = "Reset to defaults";
    renderSnapshot(snap);
  });

  el("testQbBtn").addEventListener("click", async () => {
    const resultEl = el("qbTestResult");
    resultEl.textContent = "Testing qBittorrent connection...";
    try {
      const status = await invoke("test_qbittorrent", {
        config: readConfigForm(),
        clearQbPassword: el("cfgClearQbPass").checked,
      });
      resultEl.textContent = status.message;
    } catch (err) {
      resultEl.textContent = `Error: ${err}`;
    }
  });
}

async function init() {
  initTheme();
  setupEvents();
  const snap = await invoke("get_snapshot");
  renderSnapshot(snap);
  await listen("state-changed", (event) => {
    renderSnapshot(event.payload);
  });
}

init();
