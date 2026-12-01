//! The remaining IPC handlers: Steam/Workshop queries, DayZ install &
//! profiles, Discord presence, event reminders, updater, and the small
//! system-integration ones (tray flags, autostart, suspension).

use launcher_core::process::NoWindow;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};

use launcher_core::dayz;
use launcher_core::limits;
use launcher_core::mods::item_state;
use launcher_core::pe_version;
use launcher_core::platform;
use launcher_core::reminders;
use launcher_core::store::JsonStore;
use launcher_core::updater;
use launcher_core::vdf::Edition;

use crate::appmods::{self};
use crate::discord::DiscordService;
use crate::join::{self, ServerData};
use crate::queries;
use crate::AppState;

fn hide_server_flag(state: &AppState) -> bool {
    join::hide_server(&state.store)
}

// =============================================================================
// File logging — port of electron/logger.ts (userData/app-debug.log, 5 MB then
// rotate to .1). The file lives in app_log_dir so open-log-folder finds it.
// =============================================================================

const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

/// Append one timestamped line to app-debug.log. Never fails loudly — logging
/// must not take the app down with it.
pub fn log_to_file(state: &AppState, msg: &str) {
    write_log_line(&state.log_path, msg);
}

/// Append one timestamped line to an arbitrary log path (same format/rotation
/// as log_to_file). Usable from closures that only carry the path.
pub(crate) fn write_log_line(path: &std::path::Path, msg: &str) {
    eprintln!("{msg}");
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let line = format!("{} {}\n", reminders::iso_string(now_ms), msg);
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() >= MAX_LOG_BYTES {
            let _ = std::fs::rename(path, path.with_extension("log.1"));
        }
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(line.as_bytes());
    }
}

// =============================================================================
// Steam / Workshop
// =============================================================================

pub fn steam_is_initialized(state: &AppState) -> bool {
    state.steam.is_initialized()
}

pub fn steam_ensure_initialized(state: &AppState) -> bool {
    state.steam.ensure_initialized()
}

pub fn steam_is_running(state: &AppState) -> bool {
    state
        .steam
        .with_client(|c| c.is_steam_running())
        .unwrap_or_else(platform::is_steam_running)
}

/// `steam-get-diagnostics` — port of steam-diagnostics.ts: collect facts,
/// classify into a reason code, and render a redacted plain-text report.
pub fn steam_get_diagnostics(state: &AppState) -> Value {
    let install = platform::detect_steam_installation();
    let running = platform::is_steam_running();
    let initialized = state.steam.is_initialized();
    let last_failure = state.steam.last_failure();
    let cwd = std::env::current_dir().unwrap_or_default();
    let cwd_writable = dir_writable_probe(&cwd);
    let exec_path = std::env::current_exe().unwrap_or_default();
    let elevated: Option<bool> = if cfg!(windows) {
        windows_elevated()
    } else {
        Some(libc_getuid() == 0)
    };
    let launched_from_protocol = std::env::args().any(|a| a.starts_with("dayzbeans://"));
    let app_id_file = app_id_file_note(&state.data_dir);

    let mut d = json!({
        "generatedAt": iso_now(),
        "app": {
            "version": crate::APP_VERSION,
            "packaged": !cfg!(debug_assertions),
            "platform": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "osRelease": os_release_string(),
            "locale": std::env::var("LANG").unwrap_or_else(|_| "en_US.UTF-8".into()),
        },
        "process": {
            "cwd": cwd.to_string_lossy(),
            "cwdWritable": cwd_writable,
            "execPath": exec_path.to_string_lossy(),
            "elevated": elevated,
            "launchedFromProtocol": launched_from_protocol,
        },
        "steam": {
            "initialized": initialized,
            "lastFailure": last_failure,
            "appIdFile": app_id_file,
            "installation": serde_json::to_value(&install).unwrap_or(Value::Null),
            "running": running,
            "windowsRegistry": Value::Null,
        },
        "logFile": state.log_path.to_string_lossy(),
    });

    let (reason, headline) = classify_steam_failure(&d, elevated);
    d["reason"] = json!(reason);
    d["headline"] = json!(headline);
    d["rawError"] = d["steam"]["lastFailure"]
        .get("message")
        .cloned()
        .unwrap_or(Value::Null);

    let report = format_diagnostics_report(&d);
    json!({ "success": true, "diagnostics": d, "report": redact(&report) })
}

/// Electron's probe: `whoami /groups` lists the token's integrity level; high
/// (or system) means "Run as administrator", which cannot reach a non-elevated
/// Steam. None when whoami itself fails.
fn windows_elevated() -> Option<bool> {
    let out = std::process::Command::new("whoami")
        .no_window()
        .arg("/groups")
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    Some(whoami_groups_elevated(&String::from_utf8_lossy(&out.stdout)))
}

/// S-1-16-12288 = High Mandatory Level, S-1-16-16384 = System.
fn whoami_groups_elevated(groups: &str) -> bool {
    groups.contains("S-1-16-12288") || groups.contains("S-1-16-16384")
}

/// UID 0 probe without libc — /proc/self/status carries `Uid:`.
fn libc_getuid() -> u32 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Uid:"))
                .and_then(|l| l.split_whitespace().nth(1).map(str::to_string))
        })
        .and_then(|u| u.parse().ok())
        .unwrap_or(u32::MAX)
}

fn dir_writable_probe(dir: &Path) -> bool {
    let probe = dir.join(format!(".dzbl-write-probe-{}", std::process::id()));
    match std::fs::write(&probe, b"") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn app_id_file_note(data_dir: &Path) -> Value {
    let p = data_dir.join("steam_appid.txt");
    let written = std::fs::read_to_string(&p)
        .map(|s| s.trim() == launcher_core::vdf::DAYZ_APP_ID)
        .unwrap_or(false);
    json!({ "path": p.to_string_lossy(), "written": written, "error": Value::Null })
}

fn os_release_string() -> String {
    #[cfg(target_os = "linux")]
    if let Ok(s) = std::fs::read_to_string("/etc/os-release") {
        for line in s.lines() {
            if let Some(v) = line.strip_prefix("PRETTY_NAME=") {
                return v.trim_matches('"').to_string();
            }
        }
    }
    "unknown".into()
}

/// The classify() decision order from steam-diagnostics.ts, kept identical.
fn classify_steam_failure(d: &Value, elevated: Option<bool>) -> (&'static str, &'static str) {
    if d["steam"]["initialized"].as_bool().unwrap_or(false) {
        return ("ready", "Steam is connected.");
    }
    let stage = d["steam"]["lastFailure"].get("stage").and_then(Value::as_str);
    let message = d["steam"]["lastFailure"]
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("");
    if stage == Some("disabled") {
        return ("disabled", "Steam integration is switched off (STEAM_ENABLED=false).");
    }
    if stage == Some("native-module") {
        return (
            "native-module-blocked",
            "The launcher's Steam component could not be loaded — it is missing or was blocked by antivirus.",
        );
    }
    let steam_up = d["steam"]["running"].as_bool().unwrap_or(false)
        || d["steam"]["installation"]["isRunning"].as_bool().unwrap_or(false);
    if steam_up && elevated == Some(true) {
        return (
            "elevation-mismatch",
            "Steam is running, but the launcher is running as administrator and cannot connect to it.",
        );
    }
    if !d["steam"]["installation"]["isInstalled"].as_bool().unwrap_or(false) {
        return ("steam-not-installed", "Steam could not be found on this computer.");
    }
    let looks_not_running = stage == Some("steam-api")
        && (message.to_lowercase().contains("ipc pipe")
            || message.to_lowercase().contains("not running")
            || message.to_lowercase().contains("no instance"));
    if !steam_up || looks_not_running {
        return (
            "steam-not-running",
            "Steam is installed but not running (or still starting up).",
        );
    }
    if stage == Some("steam-api") {
        return (
            "steam-api-unreachable",
            "Steam is running, but the launcher could not connect to it.",
        );
    }
    ("unknown", "Steam could not be initialized, and the cause could not be determined.")
}

fn iso_now() -> String {
    // Millisecond ISO-8601 UTC — close enough to toISOString() for the report.
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let days = secs / 86_400_000;
    let ms_in_day = secs % 86_400_000;
    let (h, m, s, ms) = (
        ms_in_day / 3_600_000,
        ms_in_day / 60_000 % 60,
        ms_in_day / 1000 % 60,
        ms_in_day % 1000,
    );
    // Civil-from-days (Howard Hinnant).
    let z = days as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}.{ms:03}Z")
}

/// Home dir + username redaction — the report is meant for public pasting.
fn redact(text: &str) -> String {
    let vars: Vec<(&str, String)> = [
        "HOME", "USERPROFILE", "LOCALAPPDATA", "APPDATA", "USER", "LOGNAME", "USERNAME",
    ]
    .into_iter()
    .filter_map(|k| std::env::var(k).ok().map(|v| (k, v)))
    .collect();
    redact_with(text, &vars, cfg!(windows))
}

/// `vars` are (env name, value). Longest value first, so LOCALAPPDATA is not
/// half-eaten by USERPROFILE (its prefix). Windows paths and names compare
/// case-insensitively (`C:\Users\Bob` vs `c:\users\bob`).
fn redact_with(text: &str, vars: &[(&str, String)], ignore_case: bool) -> String {
    let mut pairs: Vec<(&str, &str)> = vars
        .iter()
        .filter_map(|(k, v)| {
            let label = match *k {
                "HOME" | "USERPROFILE" => "<HOME>",
                "LOCALAPPDATA" => "<LOCALAPPDATA>",
                "APPDATA" => "<APPDATA>",
                _ => "<USER>",
            };
            // Short names ("a", "pc") would shred unrelated words.
            let min = if label == "<USER>" { 3 } else { 1 };
            (v.len() >= min).then_some((v.as_str(), label))
        })
        .collect();
    pairs.sort_by_key(|(v, _)| std::cmp::Reverse(v.len()));
    let mut out = text.to_string();
    for (value, label) in pairs {
        out = if ignore_case { replace_ignore_ascii_case(&out, value, label) } else { out.replace(value, label) };
    }
    out
}

/// ASCII case folding keeps byte offsets identical between the folded and
/// original text, so match positions map straight back.
fn replace_ignore_ascii_case(text: &str, needle: &str, with: &str) -> String {
    let hay = text.to_ascii_lowercase();
    let needle = needle.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (i, _) in hay.match_indices(&needle) {
        out.push_str(&text[last..i]);
        out.push_str(with);
        last = i + needle.len();
    }
    out.push_str(&text[last..]);
    out
}

fn yn(v: &Value) -> &'static str {
    if v.is_null() {
        "unknown"
    } else if v.as_bool().unwrap_or(false) {
        "yes"
    } else {
        "no"
    }
}

/// formatDiagnosticsReport — flat text for the clipboard, same field order.
fn format_diagnostics_report(d: &Value) -> String {
    let g = |path: &str| -> Value {
        let mut cur = d.clone();
        for k in path.split('.') {
            cur = cur.get(k).cloned().unwrap_or(Value::Null);
        }
        cur
    };
    let mut lines = vec![
        "=== Day(Z) Beans Launcher — Steam diagnostics ===".to_string(),
        format!("Generated:      {}", g("generatedAt").as_str().unwrap_or("")),
        format!("Reason:         {}", g("reason").as_str().unwrap_or("")),
        format!("Summary:        {}", g("headline").as_str().unwrap_or("")),
        "".into(),
        "--- Launcher ---".into(),
        format!(
            "Version:        {}{}",
            g("app.version").as_str().unwrap_or(""),
            if g("app.packaged").as_bool().unwrap_or(false) { "" } else { " (unpackaged/dev)" }
        ),
        format!(
            "Platform:       {} {} ({})",
            g("app.platform").as_str().unwrap_or(""),
            g("app.arch").as_str().unwrap_or(""),
            g("app.osRelease").as_str().unwrap_or("")
        ),
        format!("Locale:         {}", g("app.locale").as_str().unwrap_or("")),
        format!("Executable:     {}", g("process.execPath").as_str().unwrap_or("")),
        format!("Working dir:    {}", g("process.cwd").as_str().unwrap_or("")),
        format!("Wd writable:    {}", yn(&g("process.cwdWritable"))),
        format!("Elevated:       {}", yn(&g("process.elevated"))),
        format!("From protocol:  {}", yn(&g("process.launchedFromProtocol"))),
        "".into(),
        "--- Steam ---".into(),
        format!("Initialized:    {}", yn(&g("steam.initialized"))),
        format!(
            "Detected as:    {}",
            g("steam.installation.type").as_str().unwrap_or("unknown")
        ),
        format!("Installed:      {}", yn(&g("steam.installation.isInstalled"))),
        format!(
            "Install path:   {}",
            g("steam.installation.installPath").as_str().unwrap_or("not found")
        ),
        format!("Running:        {}", yn(&g("steam.running"))),
    ];
    if !g("steam.windowsRegistry").is_null() {
        lines.push(format!(
            "Registry path:  {}",
            g("steam.windowsRegistry.installPath").as_str().unwrap_or("not found")
        ));
    }
    if !g("steam.appIdFile").is_null() {
        lines.push(format!(
            "App ID file:    {}",
            g("steam.appIdFile.path").as_str().unwrap_or("")
        ));
        lines.push(format!("App ID written: {}", yn(&g("steam.appIdFile.written"))));
    }
    if !g("steam.lastFailure").is_null() {
        lines.push("".into());
        lines.push("--- Failure ---".into());
        lines.push(format!("Stage:          {}", g("steam.lastFailure.stage").as_str().unwrap_or("")));
        lines.push(format!("Error:          {}", g("steam.lastFailure.message").as_str().unwrap_or("")));
        lines.push(format!("Attempts:       {}", g("steam.lastFailure.attempts").as_u64().unwrap_or(0)));
        lines.push(format!("At:             {}", g("steam.lastFailure.at").as_u64().unwrap_or(0)));
    }
    lines.push("".into());
    lines.push(format!("Log file:       {}", g("logFile").as_str().unwrap_or("")));
    lines.join("\n")
}

pub fn steam_detect_installation(_state: &AppState) -> Value {
    serde_json::to_value(platform::detect_steam_installation()).unwrap_or(Value::Null)
}

/// `steam-get-friends-playing` — Steam friends in DayZ right now and the
/// server each one is on. The steam id goes out as a string: JS numbers
/// cannot hold a u64.
pub fn steam_get_friends_playing(state: &AppState) -> Value {
    match state.steam.with_client(|c| c.friends_in_game()) {
        Some(friends) => json!({
            "success": true,
            "friends": friends
                .iter()
                .map(|f| json!({
                    "steamId": f.steam_id.to_string(),
                    "name": f.name,
                    "ip": f.ip,
                    "port": f.port,
                    "queryPort": f.query_port,
                }))
                .collect::<Vec<_>>(),
        }),
        None => json!({ "success": false, "error": "Steam not initialized" }),
    }
}

/// A friend's avatar as RGBA pixels; the launcher draws them into an image.
/// `avatar: null` while the Steam client is still loading it.
pub fn steam_get_friend_avatar(state: &AppState, steam_id: &str) -> Value {
    let Ok(id) = steam_id.parse::<u64>() else {
        return json!({ "success": false, "error": "Invalid Steam id" });
    };
    match state.steam.with_client(|c| c.friend_avatar(id)) {
        Some(avatar) => json!({
            "success": true,
            "avatar": avatar.map(|a| json!({ "width": a.width, "height": a.height, "rgba": a.rgba })),
        }),
        None => json!({ "success": false, "error": "Steam not initialized" }),
    }
}

pub fn steam_get_user_info(state: &AppState) -> Value {
    match state.steam.with_client(|c| {
        let steam_id = c.steam_id();
        json!({
            "steamId": steam_id.to_string(),
            "personaName": c.persona_name().unwrap_or_default(),
            "level": c.level(),
            "__sid": steam_id,
        })
    }) {
        Some(mut v) => {
            v["success"] = json!(true);
            if let Some(sid) = v.get("__sid").and_then(Value::as_u64) {
                // Fill avatarUrl from cache now, fetch in background if absent.
                state.steam.ensure_avatar_fetch(sid);
            }
            if let Some(u) = state.steam.avatar_url() {
                v["avatarUrl"] = json!(u);
            }
            v.as_object_mut().map(|m| m.remove("__sid"));
            v
        }
        None => json!({ "success": false, "error": "Steam not initialized" }),
    }
}

/// UGC details keyed by their own `publishedFileId`. Steam returns results in
/// its own order and skips unknown ids, so matching by position mislabels mods.
fn details_by_id(details: Vec<Option<Value>>) -> std::collections::HashMap<u64, Value> {
    details
        .into_iter()
        .flatten()
        .filter_map(|d| {
            let id = d.get("publishedFileId")?.as_str()?.parse::<u64>().ok()?;
            Some((id, d))
        })
        .collect()
}

pub fn steam_get_subscribed_items(state: &AppState, fast: bool) -> Value {
    let started = std::time::Instant::now();
    let Some(ids) = state.steam.with_client(|c| c.subscribed_items()) else {
        return json!({ "success": false, "error": "Steam not initialized" });
    };
    let ids = match ids {
        Ok(i) => i,
        Err(e) => return json!({ "success": false, "error": e }),
    };
    let mod_name = |install: Option<&str>, id: u64| -> String {
        install
            .and_then(|f| f.rsplit(['/', '\\']).next().map(|s| s.to_string()))
            .map(|n| n.strip_prefix('@').map(str::to_string).unwrap_or(n))
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| format!("Mod {id}"))
    };
    let mut items = Vec::with_capacity(ids.len());
    if fast {
        for id in &ids {
            let (install, state_bits) = state
                .steam
                .with_client(|c| (c.install_info(*id), c.item_state(*id)))
                .unwrap_or((None, 0));
            let folder = install.as_ref().map(|(_, f, _)| f.clone());
            items.push(json!({
                "publishedFileId": id.to_string(),
                "title": mod_name(folder.as_deref(), *id),
                "fileSize": install.map(|(s, _, _)| s).unwrap_or(0),
                "installPath": folder.clone().unwrap_or_default(),
                "isInstalled": folder.is_some() || state_bits & item_state::INSTALLED != 0,
                "itemState": state_bits,
                "description": "", "tags": [], "previewUrl": "",
                "timeCreated": 0, "timeUpdated": 0,
                "subscriptions": 0, "favorited": 0,
            }));
        }
    } else {
        // Full mode: local install info + per-batch UGC details (Electron did
        // 10 ids per batch; one CreateQueryUGCDetailsRequest covers them all).
        const BATCH: usize = 10;
        for chunk in ids.chunks(BATCH) {
            let details = details_by_id(
                state
                    .steam
                    .with_client(|c| c.get_items(chunk, Duration::from_secs(30)))
                    .and_then(|r| r.ok())
                    .unwrap_or_default(),
            );
            for id in chunk {
                let (install, state_bits) = state
                    .steam
                    .with_client(|c| (c.install_info(*id), c.item_state(*id)))
                    .unwrap_or((None, 0));
                let folder = install.as_ref().map(|(_, f, _)| f.clone());
                let d = details.get(id).cloned();
                let stats = |k: &str| {
                    d.as_ref()
                        .and_then(|v| v.get("statistics"))
                        .and_then(|s| s.get(k))
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                };
                let get = |k: &str| d.as_ref().and_then(|v| v.get(k)).cloned().unwrap_or(Value::Null);
                items.push(json!({
                    "publishedFileId": id.to_string(),
                    "title": d.as_ref()
                        .and_then(|v| v.get("title"))
                        .and_then(Value::as_str)
                        .filter(|t| !t.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| mod_name(folder.as_deref(), *id)),
                    "description": get("description"),
                    "tags": get("tags"),
                    "previewUrl": get("previewUrl"),
                    "fileSize": install.map(|(sz, _, _)| sz).unwrap_or(0),
                    "timeCreated": get("timeCreated"),
                    "timeUpdated": get("timeUpdated"),
                    "visibility": get("visibility"),
                    "banned": d.as_ref().and_then(|v| v.get("banned")).and_then(Value::as_bool).unwrap_or(false),
                    "acceptedForUse": d.as_ref().and_then(|v| v.get("acceptedForUse")).and_then(Value::as_bool).unwrap_or(false),
                    "subscriptions": stats("numSubscriptions"),
                    "favorited": stats("numFavorites"),
                    "followers": stats("numFollowers"),
                    "views": stats("numUniqueWebsiteViews"),
                    "installPath": folder.clone().unwrap_or_default(),
                    "isInstalled": folder.is_some() || state_bits & item_state::INSTALLED != 0,
                    "itemState": state_bits,
                }));
            }
        }
    }
    json!({
        "success": true,
        "items": items,
        "loadTime": started.elapsed().as_millis() as u64,
    })
}

pub fn steam_subscribe_item(state: &AppState, id: String) -> Value {
    let install = platform::detect_steam_installation();
    if install.kind == platform::SteamInstallType::None {
        return json!({
            "success": false,
            "error": "Steam is not running. Please start Steam and restart the launcher.",
        });
    }
    if !state.steam.is_initialized() && !state.steam.ensure_initialized() {
        return json!({
            "success": false,
            "error": "Steam API not initialized. Try running the launcher as administrator, or add it as a non-Steam game in your Steam library.",
            "requiresElevation": true,
        });
    }
    let Ok(uid) = id.parse::<u64>() else {
        return json!({ "success": false, "error": "invalid workshop id" });
    };
    match state.steam.with_client(|c| c.subscribe(uid, Duration::from_secs(60))) {
        Some(Ok(true)) => {
            // Kick the download right away like Electron's requestWorkshopDownload.
            let started = state
                .steam
                .with_client(|c| c.download(uid, true))
                .unwrap_or(false);
            if started {
                state.steam.tracker.note_download_requested(&id, now_ms_u64());
            }
            json!({ "success": true, "downloadStarted": started, "method": "steamworks" })
        }
        Some(Ok(false)) => json!({
            "success": false,
            "error": "Failed to subscribe to mod. Try running the launcher as administrator or restart Steam.",
            "requiresElevation": true,
            "workshopId": id,
        }),
        Some(Err(e)) => json!({
            "success": false,
            "error": format!("Failed to subscribe to mod. {e}. Try running the launcher as administrator or restart Steam."),
            "requiresElevation": true,
            "workshopId": id,
        }),
        None => json!({
            "success": false,
            "error": "Steam API not initialized. Try running the launcher as administrator, or add it as a non-Steam game in your Steam library.",
            "requiresElevation": true,
        }),
    }
}

pub fn steam_unsubscribe_item(state: &AppState, id: String) -> Value {
    if !state.steam.is_initialized() {
        return json!({ "success": false, "error": "Steam not initialized" });
    }
    let Ok(uid) = id.parse::<u64>() else {
        return json!({ "success": false, "error": "invalid workshop id" });
    };
    let before = state.steam.with_client(|c| c.item_state(uid)).unwrap_or(0);
    match state.steam.with_client(|c| c.unsubscribe(uid, Duration::from_secs(60))) {
        Some(Ok(result)) => {
            let after = state.steam.with_client(|c| c.item_state(uid)).unwrap_or(0);
            json!({ "success": true, "result": result, "stateBefore": before, "stateAfter": after })
        }
        Some(Err(e)) => json!({ "success": false, "error": e }),
        None => json!({ "success": false, "error": "Steam not initialized" }),
    }
}

pub fn steam_get_item_download_info(state: &AppState, id: String) -> Value {
    match id.parse::<u64>() {
        Ok(id) => crate::steam::download_info_json(&state.steam, id),
        Err(_) => json!({ "success": false, "error": "invalid workshop id" }),
    }
}

pub fn steam_get_item_install_info(state: &AppState, id: String) -> Value {
    let Ok(id) = id.parse::<u64>() else {
        return json!({ "success": false, "error": "invalid workshop id" });
    };
    match state.steam.with_client(|c| (c.item_state(id), c.install_info(id))) {
        None => json!({ "success": false, "error": "Steam not initialized" }),
        Some((state_bits, install)) => match install {
            Some((size, folder, ts)) => json!({
                "success": true,
                "sizeOnDisk": size,
                "folder": folder,
                "timestamp": ts,
                "itemState": state_bits,
                "isInstalled": state_bits & item_state::INSTALLED != 0,
            }),
            None => json!({
                "success": true,
                "folder": null,
                "itemState": state_bits,
                "isInstalled": false,
            }),
        },
    }
}

pub fn steam_get_workshop_item_details(state: &AppState, id: String) -> Value {
    if !state.steam.is_initialized() {
        return json!({ "success": false, "error": "Steam not initialized" });
    }
    let Ok(uid) = id.parse::<u64>() else {
        return json!({ "success": false, "error": "invalid workshop id" });
    };
    match state.steam.with_client(|c| c.get_item(uid, Duration::from_secs(30))) {
        Some(Ok(Some(d))) => {
            let get = |k: &str| d.get(k).cloned().unwrap_or(Value::Null);
            json!({
                "success": true,
                "workshopId": id,
                "title": get("title"),
                "description": get("description"),
                "timeCreated": get("timeCreated"),
                "timeUpdated": get("timeUpdated"),
                "fileSize": get("fileSize"),
                "tags": get("tags"),
                "previewUrl": get("previewUrl"),
            })
        }
        Some(Ok(None)) => json!({ "success": false, "error": "Item not found" }),
        Some(Err(e)) => json!({ "success": false, "error": e }),
        None => json!({ "success": false, "error": "Steam not initialized" }),
    }
}

pub fn steam_get_workshop_items_batch(state: &AppState, ids: Vec<String>) -> Value {
    if !state.steam.is_initialized() {
        return json!({ "success": false, "error": "Steam not initialized" });
    }
    if ids.is_empty() {
        return json!({ "success": true, "items": [], "loadTime": 0 });
    }
    let started = std::time::Instant::now();
    // One details query per chunk of 15 like Electron's parallel batches —
    // a single UGC query handles a whole chunk.
    let mut items: Vec<Value> = Vec::new();
    let mut failed: Vec<Value> = Vec::new();
    const BATCH: usize = 15;
    for chunk in ids.chunks(BATCH) {
        let parsed: Vec<(String, u64)> = chunk
            .iter()
            .filter_map(|s| s.parse::<u64>().ok().map(|u| (s.clone(), u)))
            .collect();
        let raw_ids: Vec<u64> = parsed.iter().map(|(_, u)| *u).collect();
        let by_id = details_by_id(
            state
                .steam
                .with_client(|c| c.get_items(&raw_ids, Duration::from_secs(30)))
                .and_then(|r| r.ok())
                .unwrap_or_default(),
        );
        for (sid, uid) in parsed {
            let (install, state_bits) = state
                .steam
                .with_client(|c| (c.install_info(uid), c.item_state(uid)))
                .unwrap_or((None, 0));
            let folder = install.as_ref().map(|(_, f, _)| f.clone());
            // get, not remove: a duplicate id in the batch gets the same details.
            match by_id.get(&uid).cloned() {
                Some(d) => {
                    let get = |k: &str| d.get(k).cloned().unwrap_or(Value::Null);
                    let stat = |k: &str| {
                        d.get("statistics")
                            .and_then(|s| s.get(k))
                            .and_then(Value::as_u64)
                            .unwrap_or(0)
                    };
                    items.push(json!({
                        "success": true,
                        "workshopId": sid,
                        "title": get("title"),
                        "description": get("description"),
                        "timeCreated": get("timeCreated"),
                        "timeUpdated": get("timeUpdated"),
                        "fileSize": install.map(|(sz, _, _)| sz).unwrap_or_else(|| get("fileSize").as_u64().unwrap_or(0)),
                        "tags": get("tags"),
                        "previewUrl": get("previewUrl"),
                        "visibility": get("visibility"),
                        "banned": d.get("banned").and_then(Value::as_bool).unwrap_or(false),
                        "acceptedForUse": d.get("acceptedForUse").and_then(Value::as_bool).unwrap_or(false),
                        "subscriptions": stat("numSubscriptions"),
                        "favorited": stat("numFavorites"),
                        "followers": stat("numFollowers"),
                        "views": stat("numUniqueWebsiteViews"),
                        "installPath": folder.clone().unwrap_or_default(),
                        "isInstalled": folder.is_some() || state_bits & item_state::INSTALLED != 0,
                        "itemState": state_bits,
                    }));
                }
                None => failed.push(json!({
                    "success": false,
                    "workshopId": sid,
                    "error": "Item not found",
                })),
            }
        }
        for sid in chunk.iter().filter(|s| s.parse::<u64>().is_err()) {
            failed.push(json!({ "success": false, "workshopId": sid, "error": "invalid workshop id" }));
        }
    }
    let ok = items.len();
    let total = ids.len();
    json!({
        "success": true,
        "items": items,
        "failedItems": failed,
        "successCount": ok,
        "failCount": total - ok,
        "loadTime": started.elapsed().as_millis() as u64,
    })
}

pub fn steam_force_download(state: &AppState, id: String) -> Value {
    let Ok(id) = id.parse::<u64>() else {
        return json!({ "success": false, "error": "invalid workshop id" });
    };
    state
        .steam
        .tracker
        .note_download_requested(&id.to_string(), now_ms_u64());
    match state.steam.with_client(|c| c.download(id, true)) {
        Some(true) => json!({ "success": true }),
        Some(false) => json!({ "success": false, "error": "DownloadItem returned false" }),
        None => json!({ "success": false, "error": "Steam not initialized" }),
    }
}

pub fn steam_get_mod_update_status(state: &AppState, id: String, query_workshop: Option<bool>) -> Value {
    appmods::mod_update_status(
        &state.steam,
        &state.store,
        &id,
        query_workshop.unwrap_or(true),
        None,
    )
    .to_json()
}

pub fn steam_get_mod_update_statuses(state: &AppState, ids: Vec<String>) -> Value {
    let statuses = appmods::mod_update_statuses(&state.steam, &state.store, &ids, true);
    json!({
        "success": true,
        "statuses": statuses.iter().map(|s| s.to_json()).collect::<Vec<_>>(),
    })
}

/// `mods-sweep-updates` — invoked via spawn_blocking in lib.rs; a manual sweep
/// runs the same loop the background timer uses.
pub fn mods_sweep_updates(app: &AppHandle, state: &AppState) -> Value {
    appmods::sweep_mod_updates(app, &state.steam, &state.store, &state.mods)
}

/// `getModSizes` — install sizes per workshop id.
/// `getModSizes` — installInfo size first, getItem fileSize fallback.
pub fn steam_get_mod_sizes(state: &AppState, ids: Vec<String>) -> Value {
    if !state.steam.is_initialized() {
        return json!({ "success": false, "error": "Steam not initialized" });
    }
    // Install size first (local, free); the ids still at 0 go to the Workshop
    // in one details query per page instead of one 30 s round-trip each.
    let installed: Vec<(Option<u64>, u64)> = ids
        .iter()
        .map(|id| {
            let uid = id.parse::<u64>().ok();
            let size = uid
                .and_then(|u| state.steam.with_client(|c| c.install_info(u)).flatten())
                .map(|(sz, _, _)| sz)
                .unwrap_or(0);
            (uid, size)
        })
        .collect();
    let mut missing: Vec<u64> = installed
        .iter()
        .filter(|(uid, size)| uid.is_some() && *size == 0)
        .filter_map(|(uid, _)| *uid)
        .collect();
    missing.sort_unstable();
    missing.dedup();
    let mut details = std::collections::HashMap::new();
    // kNumUGCResultsPerPage: one details query returns at most 50 items.
    for chunk in missing.chunks(50) {
        if let Some(Ok(page)) = state.steam.with_client(|c| c.get_items(chunk, Duration::from_secs(30))) {
            details.extend(details_by_id(page));
        }
    }
    let mut mods = Vec::with_capacity(ids.len());
    let mut total: u64 = 0;
    let mut ok_n = 0usize;
    for (id, (uid, installed_size)) in ids.iter().zip(installed) {
        let mut size = installed_size;
        let mut name: Option<String> = None;
        let mut error: Option<String> = None;
        match uid {
            Some(uid) if size == 0 => {
                if let Some(d) = details.get(&uid) {
                    name = d.get("title").and_then(Value::as_str).map(str::to_string);
                    size = d.get("fileSize").and_then(Value::as_u64).unwrap_or(0);
                }
            }
            Some(_) => {}
            None => error = Some("invalid workshop id".into()),
        }
        if size > 0 {
            total += size;
            ok_n += 1;
            mods.push(json!({ "workshopId": id, "size": size, "name": name }));
        } else {
            mods.push(json!({
                "workshopId": id,
                "size": 0,
                "name": name,
                "error": error.unwrap_or_else(|| "Size not available".into()),
            }));
        }
    }
    json!({
        "success": true,
        "mods": mods,
        "totalSize": total,
        "totalSizeFormatted": format_size(total),
        "successCount": ok_n,
        "failCount": ids.len() - ok_n,
    })
}

fn format_size(bytes: u64) -> String {
    if bytes == 0 {
        return "0 B".into();
    }
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let i = ((bytes as f64).ln() / 1024f64.ln()).floor() as usize;
    let i = i.min(UNITS.len() - 1);
    format!("{:.2} {}", bytes as f64 / 1024f64.powi(i as i32), UNITS[i])
}

// =============================================================================
// On-disk mod probes (no Steam API needed)
// =============================================================================

pub fn is_mod_installed(state: &AppState, id: String) -> Value {
    if !state.steam.is_initialized() {
        return json!({ "success": false, "error": "Steam not initialized" });
    }
    let Ok(uid) = id.parse::<u64>() else {
        return json!({ "success": false, "error": "invalid workshop id" });
    };
    // Steam can flag INSTALLED a moment before the folder lands. The renderer
    // polls this per mod, so one short re-check covers that gap; anything
    // longer is the next poll's job (3 × 500 ms here added a second per mod).
    for attempt in 0..2 {
        let Some((bits, install)) =
            state.steam.with_client(|c| (c.item_state(uid), c.install_info(uid)))
        else {
            return json!({ "success": false, "error": "Steam not initialized" });
        };
        let is_subscribed = bits & item_state::SUBSCRIBED != 0;
        let state_installed = bits & item_state::INSTALLED != 0;
        let mut folder_exists = false;
        let mut install_path = String::new();
        if state_installed {
            if let Some((_, folder, _)) = &install {
                install_path = folder.clone();
                folder_exists = Path::new(folder).exists();
            }
        }
        if state_installed && !folder_exists && attempt == 0 {
            std::thread::sleep(Duration::from_millis(250));
            continue;
        }
        return json!({
            "success": true,
            "isInstalled": state_installed && folder_exists,
            "itemState": bits,
            "isSubscribed": is_subscribed,
            "stateInstalled": state_installed,
            "folderExists": folder_exists,
            "installPath": install_path,
        });
    }
    json!({ "success": false, "error": "Max retries exceeded" })
}

pub fn is_mod_installed_on_disk(_state: &AppState, id: String) -> Value {
    // Electron returns a bare boolean. Digits only (WorkshopIdSchema): the id
    // is joined onto the workshop root, so `..` or an absolute path would
    // probe anywhere on disk.
    if !launcher_core::workshop::is_workshop_id(&id) {
        return json!(false);
    }
    let install = platform::detect_steam_installation();
    json!(platform::is_mod_installed_on_disk(install.kind, &id))
}

pub fn get_installed_mods_from_disk(_state: &AppState) -> Value {
    // Electron returns a bare string[].
    let install = platform::detect_steam_installation();
    json!(platform::installed_mods_from_disk(install.kind))
}

pub fn open_mod_folder(_state: &AppState, id: String) -> Value {
    // Digits only: the id becomes a path that is handed to the file manager —
    // on Windows `explorer <file.exe>` runs the file.
    if !launcher_core::workshop::is_workshop_id(&id) {
        return json!({ "success": false, "error": "invalid workshop id" });
    }
    // Prefer Steam's install info; else the discovered workshop dir.
    let folder = id
        .parse::<u64>()
        .ok()
        .and_then(|uid| {
            _state
                .steam
                .with_client(|c| c.install_info(uid).map(|(_, f, _)| f))
                .flatten()
        })
        .filter(|f| !f.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            platform::resolve_workshop_root_for_mod(platform::detect_steam_installation().kind, &id)
                .map(|root| root.join(&id))
        });
    match folder {
        // is_dir, not exists: the file manager runs a file it is handed.
        Some(f) if f.is_dir() => match crate::open_in_file_manager(&f) {
            Ok(()) => json!({ "success": true }),
            Err(e) => json!({ "success": false, "error": e }),
        },
        _ => json!({ "success": false, "error": "Mod folder not found" }),
    }
}

// =============================================================================
// DayZ install & profiles
// =============================================================================

pub fn verify_dayz_installation(state: &AppState) -> Value {
    dayz::verify_dayz_installation(&state.store)
}

pub fn find_dayz_edition(state: &AppState, edition: String) -> Value {
    // Electron returns the executable path string directly (or null).
    let e = match edition.as_str() {
        "experimental" => Edition::Experimental,
        _ => Edition::Stable,
    };
    match dayz::find_dayz_executable(&state.store, e) {
        Some(p) => json!(p.to_string_lossy()),
        None => Value::Null,
    }
}

/// Installed game build of one edition, read from DayZ_x64.exe without running
/// it ("1.29.162510", or "1.29" when the exe holds no build). Null when unknown;
/// the join flow then skips its version check.
pub fn get_dayz_game_version(state: &AppState, edition: String) -> Value {
    let e = match edition.as_str() {
        "experimental" => Edition::Experimental,
        _ => Edition::Stable,
    };
    let Some(exe) = dayz::find_dayz_executable(&state.store, e) else {
        return Value::Null;
    };
    match pe_version::read_game_version(&exe) {
        Some(read) => {
            // Raw values logged once per exe build: the exe's version format is
            // not documented, and this line is how it gets confirmed.
            if read.fresh {
                let info = read.info.clone().unwrap_or_default();
                log_to_file(
                    state,
                    &format!(
                        "[DayZ version{}] {}: fixed={} FileVersion={} ProductVersion={} -> {}",
                        if matches!(e, Edition::Experimental) { " (Experimental)" } else { "" },
                        exe.with_file_name(pe_version::DAYZ_CLIENT_EXECUTABLE).display(),
                        info.fixed.as_deref().unwrap_or("-"),
                        info.file_version.as_deref().unwrap_or("-"),
                        info.product_version.as_deref().unwrap_or("-"),
                        read.version.as_deref().unwrap_or("unknown"),
                    ),
                );
            }
            read.version.map(Value::from).unwrap_or(Value::Null)
        }
        None => Value::Null,
    }
}

pub fn verify_dayz_path(_state: &AppState, path: String) -> Value {
    if path.trim().is_empty() {
        return json!({
            "isInstalled": false,
            "error": "No DayZ path provided",
            "needsConfiguration": true,
        });
    }
    let v = dayz::validate_and_fix_dayz_path(&path, Edition::Stable);
    if v.valid {
        if let Some(p) = &v.corrected_path {
            // Read-only, like Electron: "Test" must not save the path. The
            // renderer persists correctedPath itself when the player saves.
            return json!({
                "isInstalled": true,
                "executablePath": p.join("DayZ_BE.exe").to_string_lossy(),
                "correctedPath": p.to_string_lossy(),
                "needsConfiguration": false,
            });
        }
        return json!({ "isInstalled": true, "needsConfiguration": false });
    }
    json!({
        "isInstalled": false,
        "error": v.error.unwrap_or_else(|| "DayZ_BE.exe not found".into()),
        "needsConfiguration": true,
    })
}

pub fn list_dayz_profiles(state: &AppState) -> Value {
    dayz::scan_dayz_profiles(&state.store)
}

pub fn clone_dayz_profile(state: &AppState, payload: Value) -> Value {
    let name = payload.get("sourceName").and_then(Value::as_str).unwrap_or("");
    let dir = payload.get("sourceDirectory").and_then(Value::as_str).unwrap_or("");
    let new_name = payload.get("newName").and_then(Value::as_str).unwrap_or("");
    dayz::clone_dayz_profile(&state.store, name, dir, new_name)
}

pub fn check_dayz_profile_drift(state: &AppState) -> Value {
    dayz::detect_profile_drift(&state.store)
}

pub fn resolve_profiles_folder(state: &AppState) -> Value {
    dayz::resolve_profiles_folder(&state.store)
}

pub fn open_profiles_folder(state: &AppState) -> Value {
    let resolved = dayz::resolve_profiles_folder(&state.store);
    let path = resolved
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    // is_dir, not exists: settings.profilesPath is renderer-set, and
    // `explorer <file.exe>` / xdg-open would run a file instead of showing it.
    if path.is_empty() || !Path::new(&path).is_dir() {
        return json!({ "success": false, "error": "Profiles folder not found" });
    }
    match crate::open_in_file_manager(Path::new(&path)) {
        Ok(()) => json!({ "success": true }),
        Err(e) => json!({ "success": false, "error": e }),
    }
}

// =============================================================================
// Queries / discovery
// =============================================================================

pub fn ping_server(host: String) -> Value {
    if !limits::is_ping_host(&host) {
        return json!({ "success": false, "ping": 999, "error": "invalid host" });
    }
    queries::ping_server(&host)
}

pub fn ping_server_gamedig(state: &AppState, ip: String, query_port: u16, timeout_ms: Option<u64>) -> Value {
    queries::ping_server_gamedig_cached(
        &state.discovery.ping_cache,
        &ip,
        query_port,
        Duration::from_millis(limits::timeout_ms(timeout_ms, 3000)),
    )
}

pub fn ping_servers_gamedig(
    state: &AppState,
    servers: Vec<Value>,
    concurrency: Option<u32>,
    timeout_ms: Option<u64>,
) -> Value {
    let targets: Vec<(u64, String, u16)> = servers
        .iter()
        .filter_map(|s| {
            // serverId is numeric in the schema; tolerate a string too.
            let id = s.get("serverId")?.as_u64().or_else(|| {
                s.get("serverId")?.as_str()?.parse().ok()
            })?;
            Some((
                id,
                s.get("ip")?.as_str()?.to_string(),
                limits::port_from_u64(s.get("queryPort")?.as_u64()?)?,
            ))
        })
        .collect();
    Value::Array(queries::ping_servers_gamedig(
        &state.discovery.ping_cache,
        targets,
        limits::ping_concurrency(concurrency),
        Duration::from_millis(limits::timeout_ms(timeout_ms, 3000)),
    ))
}

pub fn get_server_info_gamedig(ip: String, query_port: u16, timeout_ms: Option<u64>) -> Value {
    queries::get_server_info_gamedig(&ip, query_port, Duration::from_millis(limits::timeout_ms(timeout_ms, 2000)))
}

pub fn discover_local_servers(state: &AppState, options: Value) -> Value {
    let lan = options.get("lan").and_then(Value::as_bool).unwrap_or(false);
    queries::discover_local_servers(state, lan)
}

pub fn query_dayz_server(state: &AppState, target: Value) -> Value {
    let host = target.get("host").and_then(Value::as_str).unwrap_or("");
    // `as u16` wrapped 65536+ onto real ports; reject out-of-range instead.
    let Some(game_port) = target.get("gamePort").and_then(Value::as_u64).and_then(limits::port_from_u64) else {
        return json!({ "ok": false, "reason": "rejected", "error": "invalid gamePort", "triedPorts": [] });
    };
    let hint = match target.get("queryPortHint").and_then(Value::as_u64) {
        None => None,
        Some(v) => match limits::port_from_u64(v) {
            Some(p) => Some(p),
            None => {
                return json!({ "ok": false, "reason": "rejected", "error": "invalid queryPortHint", "triedPorts": [] })
            }
        },
    };
    queries::query_address(state, host, game_port, hint)
}

pub fn get_spotlight_server_id(state: &AppState) -> Value {
    let server_id = state.store.get("lastSpotlightServerId");
    let join = state
        .store
        .get("spotlightJoinRequested")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let _ = state.store.set("lastSpotlightServerId", None);
    let _ = state.store.set("spotlightJoinRequested", None);
    json!({ "serverId": server_id, "joinRequested": join })
}

pub fn get_steam_status(state: &AppState) -> Value {
    // The live flag, not the remembered startup phase: the phase stays "ready"
    // from the first successful init, while the Steam thread now flips the
    // flag back off when Steam itself exits mid-session (steam.rs teardown),
    // and that has to surface here for the renderer to offer a retry.
    let startup = *state.steam_phase.lock().unwrap_or_else(|e| e.into_inner());
    let ready = state.steam.is_initialized();
    json!({ "ready": ready, "phase": if ready { "ready" } else { startup } })
}

// =============================================================================
// Discord
// =============================================================================

pub fn discord_update_presence(state: &AppState, discord: &DiscordService, data: Value) -> Value {
    let ok = discord.update_presence(&data, hide_server_flag(state));
    json!({ "success": ok })
}

pub fn discord_set_browsing(state: &AppState, discord: &DiscordService) -> Value {
    json!({ "success": discord.set_browsing(hide_server_flag(state)) })
}

pub fn discord_set_viewing_server(
    state: &AppState,
    discord: &DiscordService,
    name: Option<String>,
    ip: Option<String>,
    port: Option<u16>,
    players: Option<u32>,
    max: Option<u32>,
    premium: Option<bool>,
) -> Value {
    let success = discord.set_viewing_server(
        name.as_deref().unwrap_or(""),
        ip.as_deref(),
        port,
        players,
        max,
        premium.unwrap_or(false),
        hide_server_flag(state),
    );
    json!({ "success": success })
}

pub fn discord_set_connecting(
    state: &AppState,
    discord: &DiscordService,
    name: Option<String>,
    ip: Option<String>,
    port: Option<u16>,
    premium: Option<bool>,
) -> Value {
    let success = discord.set_connecting(
        name.as_deref().unwrap_or(""),
        ip.as_deref().unwrap_or(""),
        port.unwrap_or(0),
        premium.unwrap_or(false),
        hide_server_flag(state),
    );
    json!({ "success": success })
}

pub fn discord_set_downloading(
    state: &AppState,
    discord: &DiscordService,
    mod_count: Option<u32>,
    progress: Option<u32>,
    name: Option<String>,
    ip: Option<String>,
    port: Option<u16>,
    premium: Option<bool>,
) -> Value {
    let success = discord.set_downloading(
        mod_count.unwrap_or(0),
        progress,
        name.as_deref().unwrap_or(""),
        ip.as_deref().unwrap_or(""),
        port.unwrap_or(0),
        premium.unwrap_or(false),
        hide_server_flag(state),
    );
    json!({ "success": success })
}

pub fn discord_set_playing(
    state: &AppState,
    discord: &DiscordService,
    name: Option<String>,
    ip: Option<String>,
    port: Option<u16>,
    premium: Option<bool>,
    players: Option<u32>,
    max: Option<u32>,
) -> Value {
    let success = discord.set_playing(
        name.as_deref().unwrap_or(""),
        ip.as_deref().unwrap_or(""),
        port.unwrap_or(0),
        premium.unwrap_or(false),
        hide_server_flag(state),
        players,
        max,
    );
    json!({ "success": success })
}

pub fn discord_set_managing_mods(state: &AppState, discord: &DiscordService, mod_count: Option<u32>) -> Value {
    json!({ "success": discord.set_managing_mods(mod_count, hide_server_flag(state)) })
}

pub fn discord_clear_presence(discord: &DiscordService) -> Value {
    json!({ "success": discord.clear() })
}

// =============================================================================
// Event reminders
// =============================================================================

const REMINDER_STORE_KEY: &str = "eventReminders";
const MAX_REMINDERS: usize = 100;

fn now_ms_u64() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn now_ms_i64() -> i64 {
    now_ms_u64() as i64
}

/// epoch-ms → `YYYY-MM-DDTHH:MM:SS.sssZ` — `new Date(ms).toISOString()`.
fn iso_of_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86400);
    let day_secs = secs.rem_euclid(86400);
    let (h, m, s) = (day_secs / 3600, (day_secs % 3600) / 60, day_secs % 60);
    // Civil date from days since epoch (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}.{:03}Z", ms.rem_euclid(1000))
}

fn read_reminders(store: &JsonStore) -> serde_json::Map<String, Value> {
    store
        .get(REMINDER_STORE_KEY)
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn write_reminders(store: &JsonStore, all: serde_json::Map<String, Value>) {
    let _ = store.set(REMINDER_STORE_KEY, Some(Value::Object(all)));
}

fn reminder_ids(store: &JsonStore) -> Vec<String> {
    read_reminders(store).keys().cloned().collect()
}

fn to_core_reminder(v: &Value) -> Option<reminders::EventReminder> {
    serde_json::from_value(v.clone()).ok()
}

/// Guards every read-modify-write of the reminder map (set, remove, reconcile,
/// a timer's re-plan) and holds each eventId's live timer generation. A wait
/// whose generation is no longer current exits without notifying, so removing
/// or re-planning a reminder retires its old thread.
static REMINDER_TIMERS: std::sync::LazyLock<Mutex<std::collections::HashMap<String, u64>>> =
    std::sync::LazyLock::new(Default::default);
static NEXT_REMINDER_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

type ReminderTimers = std::collections::HashMap<String, u64>;

fn lock_reminders() -> std::sync::MutexGuard<'static, ReminderTimers> {
    REMINDER_TIMERS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Apply planReminder/planOnSet to one stored reminder. Caller holds the
/// reminder lock (`timers`); any earlier wait for this id is retired here.
fn plan_one(app: &AppHandle, store: &JsonStore, timers: &mut ReminderTimers, event_id: &str, just_set: bool) {
    timers.remove(event_id);
    let mut all = read_reminders(store);
    let Some(reminder) = all.get(event_id).and_then(to_core_reminder) else {
        return;
    };
    let now = now_ms_i64();
    let action = if just_set {
        reminders::plan_on_set(&reminder, now)
    } else {
        reminders::plan_reminder(&reminder, now)
    };
    match action {
        reminders::ReminderPlan::MarkNotified => {
            if let Some(v) = all.get_mut(event_id) {
                v["notified"] = json!(true);
            }
            write_reminders(store, all);
        }
        reminders::ReminderPlan::NotifyNow => {
            notify_reminder(app, &reminder);
            if let Some(v) = all.get_mut(event_id) {
                v["notified"] = json!(true);
            }
            write_reminders(store, all);
        }
        reminders::ReminderPlan::Schedule { in_ms } => {
            // A capped wait still re-plans at the end rather than firing blind.
            // It re-plans against the app's own store: a second JsonStore on
            // the same file would be overwritten by the next settings write
            // (lost `notified` → a repeat notification).
            let generation = NEXT_REMINDER_GEN.fetch_add(1, Ordering::SeqCst);
            timers.insert(event_id.to_string(), generation);
            let app2 = app.clone();
            let id = event_id.to_string();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(in_ms.min(reminders::MAX_TIMER_MS)));
                let mut timers = lock_reminders();
                if timers.get(&id) != Some(&generation) {
                    return;
                }
                let st = app2.state::<AppState>();
                plan_one(&app2, &st.store, &mut timers, &id, false);
            });
        }
        reminders::ReminderPlan::Drop => {
            all.remove(event_id);
            write_reminders(store, all);
        }
        reminders::ReminderPlan::Keep => {}
    }
}

fn notify_reminder(app: &AppHandle, reminder: &reminders::EventReminder) {
    let (title, body) = reminders::reminder_text(reminder, now_ms_i64());
    crate::send_notification(app, &title, &body);
    // Opened when the player comes back (lib.rs, Focused(true)), not now.
    let request = serde_json::to_value(reminders::open_request_for(reminder)).unwrap_or(Value::Null);
    app.state::<crate::lifecycle::ReminderOpen>().set(request);
}

pub fn event_reminder_list(state: &AppState) -> Vec<String> {
    reminder_ids(&state.store)
}

pub fn event_reminder_set(app: &AppHandle, state: &AppState, input: Value) -> Vec<String> {
    let event_id = input.get("eventId").and_then(Value::as_str).unwrap_or("").to_string();
    // Validate before touching the map: a bad startAt must not evict anyone.
    let start_ms = input.get("startAt").and_then(Value::as_str).and_then(reminders::parse_iso_ms);
    let (true, Some(ms)) = (!event_id.is_empty(), start_ms) else {
        return reminder_ids(&state.store);
    };
    let mut timers = lock_reminders();
    let mut all = read_reminders(&state.store);
    if !all.contains_key(&event_id) && all.len() >= MAX_REMINDERS {
        // Oldest-start first out.
        let oldest = all
            .iter()
            .filter_map(|(id, v)| {
                reminders::parse_iso_ms(v.get("startAt")?.as_str()?).map(|t| (id.clone(), t))
            })
            .min_by_key(|(_, t)| *t)
            .map(|(id, _)| id);
        if let Some(id) = oldest {
            all.remove(&id);
            timers.remove(&id);
        }
    }
    // Normalize startAt to ISO (new Date().toISOString() parity).
    all.insert(
        event_id.clone(),
        json!({
            "eventId": event_id,
            "title": input.get("title").and_then(Value::as_str).unwrap_or(""),
            "serverName": input.get("serverName").and_then(Value::as_str),
            "serverId": input.get("serverId").and_then(Value::as_i64),
            "startAt": iso_of_ms(ms),
        }),
    );
    write_reminders(&state.store, all);
    plan_one(app, &state.store, &mut timers, &event_id, true);
    reminder_ids(&state.store)
}

pub fn event_reminder_remove(state: &AppState, event_id: String) -> Vec<String> {
    let mut timers = lock_reminders();
    let mut all = read_reminders(&state.store);
    all.remove(&event_id);
    write_reminders(&state.store, all);
    // Its waiting thread finds no generation and exits silently.
    timers.remove(&event_id);
    reminder_ids(&state.store)
}

pub fn event_reminder_reconcile(app: &AppHandle, state: &AppState, input: Value) -> Vec<String> {
    let events: Vec<reminders::FreshEvent> = input
        .get("events")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| serde_json::from_value(v.clone()).ok()).collect())
        .unwrap_or_default();
    let complete = input.get("complete").and_then(Value::as_bool).unwrap_or(false);
    let mut timers = lock_reminders();
    let stored: std::collections::HashMap<String, reminders::EventReminder> = read_reminders(&state.store)
        .into_iter()
        .filter_map(|(k, v)| serde_json::from_value(v).ok().map(|r| (k, r)))
        .collect();
    let result = reminders::reconcile_reminders(stored, &events, complete, now_ms_i64());
    if result.updated.is_empty() && result.dropped.is_empty() {
        return reminder_ids(&state.store);
    }
    let map: serde_json::Map<String, Value> = result
        .reminders
        .into_iter()
        .filter_map(|(k, v)| serde_json::to_value(v).ok().map(|j| (k, j)))
        .collect();
    write_reminders(&state.store, map);
    for id in &result.dropped {
        timers.remove(id);
    }
    for id in &result.updated {
        plan_one(app, &state.store, &mut timers, id, false);
    }
    reminder_ids(&state.store)
}

/// Re-plan every stored reminder — called at launch and on wake/resume. Each
/// re-plan retires that id's earlier wait; waits for ids no longer stored go too.
pub fn reminders_replan_all(app: &AppHandle, state: &AppState) {
    let mut timers = lock_reminders();
    timers.clear();
    for id in reminder_ids(&state.store) {
        plan_one(app, &state.store, &mut timers, &id, false);
    }
}

// =============================================================================
// Updater
// =============================================================================

pub struct UpdateState {
    pub last_check: Mutex<Option<updater::UpdateCheckResult>>,
    /// The verified download and the sha256 it must still have when run.
    pub downloaded: Mutex<Option<(std::path::PathBuf, String)>>,
    pub downloading: AtomicBool,
    pub progress: Mutex<u32>,
    pub auto_download: AtomicBool,
    pub auto_install: AtomicBool,
}

pub fn check_for_updates(app: &AppHandle, state: &AppState) -> Value {
    let version = crate::APP_VERSION;
    match updater::check_for_updates(
        &state.api_url,
        version,
        platform_os(),
        state.anonymous_id().as_deref(),
    ) {
        Ok(mut r) => {
            // The registered Linux artifact is the AppImage; a .deb/.rpm/AUR/
            // Flatpak/tar.gz install is pointed at its own format and never
            // replaced (download_and_install_update refuses it).
            if platform_os() == "linux" {
                r.route_for_linux_install(launcher_core::linux_install::detect(), &state.api_url);
            }
            log_to_file(state, &format!("Update check: latest={:?} available={}", r.latest_version, r.update_available));
            *state.updates.last_check.lock().unwrap_or_else(|e| e.into_inner()) = Some(r.clone());
            let v = serde_json::to_value(&r).unwrap_or(Value::Null);
            // Electron's update-service pushes `update-available` on a hit;
            // the manual Settings check consumes the invoke result instead.
            if r.update_available {
                crate::lifecycle::emit_buffered(app, "update-available", v.clone());
            }
            v
        }
        Err(e) => {
            log_to_file(state, &format!("Update check failed: {e}"));
            updater::update_error(version, e)
        }
    }
}

pub fn platform_os() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "mac"
    } else {
        "linux"
    }
}

/// `download-and-install-update` — download + verify + install + relaunch.
///
/// The manifest is the one this process fetched itself (`last_check`), never
/// the renderer's copy: the renderer only ever received it from us, and taking
/// it back would let a compromised page pick the installer we run.
pub fn download_and_install_update(app: &AppHandle, state: &AppState, update_info: Option<Value>) -> Value {
    let _ = update_info;
    // Never replace a package-managed install: re-detected here, not read from
    // the manifest. The renderer's update offer opens the right download instead.
    if platform_os() == "linux" {
        let kind = launcher_core::linux_install::detect();
        if kind != launcher_core::linux_install::LinuxInstallKind::AppImage {
            log_to_file(state, &format!("Update not installed: {} install is package-managed", kind.as_str()));
            return json!({ "success": false, "error": "Package-managed install: update offered, not installed" });
        }
    }
    let info = state.updates.last_check.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let Some(info) = info.filter(|i| i.update_available) else {
        return json!({ "success": false, "error": "No update info available" });
    };
    let Some(url) = info.download_url.clone().filter(|u| updater::is_allowed_download_url(u)) else {
        log_to_file(
            state,
            &format!(
                "Update download URL refused (not one of our hosts): {}",
                info.download_url.as_deref().unwrap_or("<none>")
            ),
        );
        return json!({
            "success": false,
            "error": "The update's download URL is outside the launcher's allowed download hosts.",
        });
    };
    // Mandatory, like Electron: no checksum means an unverifiable build.
    let Some(expected) = updater::manifest_checksum(&info) else {
        log_to_file(state, "Update manifest carries no checksum; refusing to install");
        return json!({
            "success": false,
            "error": "Update manifest carries no checksum; refusing to install an unverified build.",
        });
    };
    if state.updates.downloading.swap(true, Ordering::SeqCst) {
        return json!({ "success": false, "error": "A download is already in progress" });
    }
    let _ = app.emit("update-download-started", json!({}));
    let app2 = app.clone();
    let app3 = app.clone();
    let progress_slot = app.clone();
    let expected_bytes = info.file_size.unwrap_or(0);
    *state.updates.progress.lock().unwrap_or_else(|e| e.into_inner()) = 0;
    let dest = updater::download_path(&info.latest_version.clone().unwrap_or_default(), platform_os());
    log_to_file(state, &format!("Update download started: {url} -> {}", dest.display()));
    let result = updater::download_file(&url, &dest, move |downloaded| {
        // Electron's progress payload is {progress: 0-100} — real percent
        // when the manifest gave a size, capped MB otherwise.
        let progress = if expected_bytes > 0 {
            (downloaded * 100 / expected_bytes).min(99)
        } else {
            (downloaded / (1024 * 1024)).min(99)
        };
        // get-download-status polls this; the event alone left it at 0.
        *progress_slot
            .state::<AppState>()
            .updates
            .progress
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = progress as u32;
        let _ = app2.emit("update-download-progress", json!({ "progress": progress }));
    });
    state.updates.downloading.store(false, Ordering::SeqCst);
    match result {
        Ok(()) => {
            let path = dest;
            match updater::sha256_file(&path) {
                Ok(actual) if actual != expected => {
                    let _ = std::fs::remove_file(&path);
                    let _ = app3.emit("update-download-error", json!({ "error": "checksum mismatch" }));
                    log_to_file(state, "Update checksum mismatch — download deleted");
                    return json!({ "success": false, "error": "Update checksum mismatch" });
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&path);
                    let _ = app3.emit("update-download-error", json!({ "error": e }));
                    return json!({ "success": false, "error": e });
                }
                Ok(_) => {}
            }
            *state.updates.progress.lock().unwrap_or_else(|e| e.into_inner()) = 100;
            *state.updates.downloaded.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((path.clone(), expected.clone()));
            let _ = app3.emit("update-downloaded", serde_json::to_value(&info).unwrap_or(Value::Null));
            match updater::install_update(&path, platform_os()) {
                Ok(()) => {
                    log_to_file(state, "Update installed — quitting so the replacement can run");
                    // Electron quits here: the NSIS installer / new AppImage
                    // takes over. Without this the single-instance plugin
                    // kills the new process and the update never applies.
                    app3.exit(0);
                    json!({ "success": true })
                }
                Err(e) => {
                    log_to_file(state, &format!("Update install failed: {e}"));
                    json!({ "success": false, "error": e })
                }
            }
        }
        Err(e) => {
            let _ = app3.emit("update-download-error", json!({ "error": e }));
            log_to_file(state, &format!("Update download failed: {e}"));
            json!({ "success": false, "error": e })
        }
    }
}

/// Legacy `download-update` — the Electron build never wired a handler for it;
/// we make it do the useful thing: download the last-checked update.
pub fn download_update(app: &AppHandle, state: &AppState) -> Value {
    let r = download_and_install_update(app, state, None);
    // download_and_install already installs; for parity with the name we just
    // report the same outcome.
    json!({ "success": r.get("success").and_then(Value::as_bool).unwrap_or(false) })
}

/// Legacy `install-update` — install an already-downloaded update file.
pub fn install_update(app: &AppHandle, state: &AppState) -> Value {
    let downloaded = state.updates.downloaded.lock().unwrap_or_else(|e| e.into_inner()).clone();
    match downloaded {
        // Re-hash right before running: the file may sit on disk for a long
        // time after download_and_install verified it, and could be swapped.
        Some((p, expected)) => match updater::sha256_file(&p) {
            Ok(actual) if actual == expected => match updater::install_update(&p, platform_os()) {
                Ok(()) => {
                    log_to_file(state, "Update installed — quitting so the replacement can run");
                    app.exit(0);
                    json!({ "success": true })
                }
                Err(e) => json!({ "success": false, "error": e }),
            },
            Ok(_) => {
                let _ = std::fs::remove_file(&p);
                *state.updates.downloaded.lock().unwrap_or_else(|e| e.into_inner()) = None;
                log_to_file(state, "Downloaded update changed since verification — deleted");
                json!({ "success": false, "error": "Update checksum mismatch" })
            }
            Err(e) => json!({ "success": false, "error": e }),
        },
        None => json!({ "success": false, "error": "No downloaded update" }),
    }
}

/// `show-update-dialog` — Electron's native "Update Available" box: Download
/// Now opens the download page in the browser; Exit on a mandatory update
/// quits. Returns whether the player chose to download (a boolean, as before).
pub fn show_update_dialog(app: &AppHandle, state: &AppState, update_info: Value) -> Value {
    use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
    let s = |k: &str| update_info.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let mandatory = update_info.get("isMandatory").and_then(Value::as_bool).unwrap_or(false);
    let notes = Some(s("releaseNotes")).filter(|n| !n.is_empty()).unwrap_or_else(|| "Bug fixes and improvements".into());
    let size = update_info
        .get("fileSize")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .map(|n| format!(" ({})", format_size(n)))
        .unwrap_or_default();
    let detail = if mandatory {
        format!(
            "A mandatory update is available!\n\nCurrent: {}\nLatest: {}\n\n{notes}\n\nYou must update to continue using the launcher.",
            s("currentVersion"),
            s("latestVersion")
        )
    } else {
        format!(
            "A new version is available!\n\nCurrent: {}\nLatest: {}{size}\n\n{notes}",
            s("currentVersion"),
            s("latestVersion")
        )
    };
    let later = if mandatory { "Exit" } else { "Remind Me Later" };
    let mut dialog = app
        .dialog()
        .message(detail)
        .title("Update Available")
        .kind(MessageDialogKind::Info)
        .buttons(MessageDialogButtons::OkCancelCustom("Download Now".into(), later.into()));
    if let Some(w) = app.get_webview_window("main") {
        dialog = dialog.parent(&w);
    }
    if dialog.blocking_show() {
        // Only ever hand an https URL to the OS (openDownloadPage's rule).
        let url = s("downloadUrl");
        if updater::is_https_url(&url) {
            use tauri_plugin_opener::OpenerExt;
            let _ = app.opener().open_url(url, None::<&str>);
        }
        return json!(true);
    }
    if mandatory {
        log_to_file(state, "Mandatory update declined — quitting");
        app.exit(0);
    }
    json!(false)
}

pub fn set_auto_download(state: &AppState, enabled: bool) -> Value {
    state.updates.auto_download.store(enabled, Ordering::SeqCst);
    let _ = state.store.set("autoDownload", Some(json!(enabled)));
    json!({ "success": true })
}

pub fn set_auto_install(state: &AppState, enabled: bool) -> Value {
    state.updates.auto_install.store(enabled, Ordering::SeqCst);
    let _ = state.store.set("autoInstall", Some(json!(enabled)));
    json!({ "success": true })
}

pub fn get_download_status(state: &AppState) -> Value {
    json!({
        "isDownloading": state.updates.downloading.load(Ordering::SeqCst),
        "progress": *state.updates.progress.lock().unwrap_or_else(|e| e.into_inner()),
    })
}

// =============================================================================
// System integration
// =============================================================================

pub fn set_close_to_tray(state: &AppState, enabled: bool) -> Value {
    state.close_to_tray.store(enabled, Ordering::SeqCst);
    let _ = state.store.set("closeToTray", Some(json!(enabled)));
    json!({ "success": true })
}

pub fn set_minimize_to_tray(state: &AppState, enabled: bool) -> Value {
    state.minimize_to_tray.store(enabled, Ordering::SeqCst);
    let _ = state.store.set("minimizeToTray", Some(json!(enabled)));
    json!({ "success": true })
}

/// `set-auto-start` — Linux writes a .desktop autostart file; Windows uses
/// `tauri_plugin` APIs where present, else a registry Run entry via `reg add`.
pub fn set_auto_start(state: &AppState, enabled: bool) -> Value {
    let _ = state.store.set("autoStart", Some(json!(enabled)));
    let exe = std::env::current_exe().unwrap_or_default();
    #[cfg(target_os = "linux")]
    {
        let dir = dirs_autostart();
        let file = dir.join("dayz-beans-launcher.desktop");
        if enabled {
            if let Err(e) = std::fs::create_dir_all(&dir) {
                return json!({ "success": false, "error": e.to_string() });
            }
            // Inside an AppImage current_exe is the /tmp/.mount_* path that
            // vanishes on exit; $APPIMAGE is the file the player launched.
            let target = std::env::var_os("APPIMAGE")
                .filter(|p| !p.is_empty())
                .map(std::path::PathBuf::from)
                .unwrap_or(exe);
            let content = format!(
                "[Desktop Entry]\nType=Application\nName=DayZ Beans Launcher\nExec={} --minimized\nX-GNOME-Autostart-enabled=true\n",
                desktop_exec_quote(&target.to_string_lossy())
            );
            match std::fs::write(&file, content) {
                Ok(()) => return json!({ "success": true }),
                Err(e) => return json!({ "success": false, "error": e.to_string() }),
            }
        }
        match std::fs::remove_file(&file) {
            Ok(()) => json!({ "success": true }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({ "success": true }),
            Err(e) => json!({ "success": false, "error": e.to_string() }),
        }
    }
    #[cfg(windows)]
    {
        let out = if enabled {
            let val = format!("\"{}\" --minimized", exe.display());
            std::process::Command::new("reg").no_window()
                .args(["add", r"HKCU\SOFTWARE\Microsoft\Windows\CurrentVersion\Run",
                       "/v", "DayZBeansLauncher", "/t", "REG_SZ", "/d", &val, "/f"])
                .output()
        } else {
            std::process::Command::new("reg").no_window()
                .args(["delete", r"HKCU\SOFTWARE\Microsoft\Windows\CurrentVersion\Run",
                       "/v", "DayZBeansLauncher", "/f"])
                .output()
        };
        match out {
            Ok(o) if o.status.success() => json!({ "success": true }),
            Ok(o) => json!({ "success": false, "error": String::from_utf8_lossy(&o.stderr).to_string() }),
            Err(e) => json!({ "success": false, "error": e.to_string() }),
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = exe;
        json!({ "success": false, "error": "auto-start not supported on this platform yet" })
    }
}

/// Desktop Entry spec quoting for an Exec= argument: wrap in double quotes,
/// backslash-escape `"` `` ` `` `$` `\`, then double every backslash again
/// because the whole value is itself a string-type key. `%` doubles
/// (field codes).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn desktop_exec_quote(path: &str) -> String {
    let mut arg = String::with_capacity(path.len() + 2);
    arg.push('"');
    for c in path.chars() {
        if matches!(c, '"' | '`' | '$' | '\\') {
            arg.push('\\');
        }
        arg.push(c);
    }
    arg.push('"');
    arg.replace('\\', "\\\\").replace('%', "%%")
}

#[cfg(target_os = "linux")]
fn dirs_autostart() -> std::path::PathBuf {
    std::env::var("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| platform::home_dir().join(".config"))
        .join("autostart")
}

pub fn get_auto_start(state: &AppState) -> bool {
    #[cfg(target_os = "linux")]
    {
        let _ = state;
        return dirs_autostart().join("dayz-beans-launcher.desktop").exists();
    }
    #[cfg(windows)]
    {
        let out = std::process::Command::new("reg").no_window()
            .args(["query", r"HKCU\SOFTWARE\Microsoft\Windows\CurrentVersion\Run", "/v", "DayZBeansLauncher"])
            .output();
        return out.map(|o| o.status.success()).unwrap_or(false);
    }
    #[allow(unreachable_code)]
    state
        .store
        .get("autoStart")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

pub fn start_minimized(app: &AppHandle) -> Value {
    match app.get_webview_window("main") {
        Some(w) => {
            let _ = w.minimize();
            json!({ "success": true })
        }
        None => json!({ "success": false, "error": "Window not available" }),
    }
}

// =============================================================================
// Suspension
// =============================================================================

pub struct Suspension {
    pub is_suspended: AtomicBool,
    pub suspended_at: Mutex<u64>,
    pub reason: Mutex<Option<String>>,
}

pub fn get_suspension_state(state: &AppState) -> Value {
    let suspended = state.suspension.is_suspended.load(Ordering::SeqCst);
    json!({
        "isSuspended": suspended,
        "suspendedAt": if suspended {
            Value::from(*state.suspension.suspended_at.lock().unwrap_or_else(|e| e.into_inner()))
        } else { Value::Null },
        "reason": state.suspension.reason.lock().unwrap_or_else(|e| e.into_inner()).clone(),
    })
}

// =============================================================================
// Process controls
// =============================================================================

pub fn kill_dayz_processes(_state: &AppState) -> Value {
    platform::kill_dayz_processes();
    json!({ "success": true, "message": "DayZ processes killed" })
}

pub fn is_dayz_running(_state: &AppState) -> Value {
    json!({ "success": true, "isRunning": platform::is_dayz_running() })
}

pub fn join_server(app: &AppHandle, _state: &AppState, data: Value) -> Value {
    let parsed: ServerData = match serde_json::from_value(data) {
        Ok(d) => d,
        Err(e) => return json!({ "success": false, "error": format!("invalid server data: {e}") }),
    };
    if let Err(e) = parsed.validate() {
        return json!({ "success": false, "error": format!("invalid server data: {e}") });
    }
    join::join_server(app.clone(), parsed)
}

pub fn cancel_join_process(
    app: &AppHandle,
    state: &AppState,
    discord: &DiscordService,
) -> Value {
    // Same contract as Electron: stop our own loops, reset presence, notify
    // the renderer, never unsubscribe Workshop items.
    let v = join::cancel_join(&state.mods);
    let _ = discord.set_browsing(hide_server_flag(state));
    use tauri::Emitter;
    let _ = app.emit(
        "mod-download-status",
        json!({ "status": "Download cancelled by user", "error": true }),
    );
    if v.get("success") == Some(&json!(true)) {
        json!({ "success": true, "message": "Join process cancelled" })
    } else {
        v
    }
}

// =============================================================================
// API proxy (api_request)
// =============================================================================
//
// The renderer's HttpClient runs on the `tauri://localhost` origin, which the
// backend's CORS allowlist rejects with 403 (Electron's file:// pages send no
// Origin header and pass). API traffic is therefore proxied through curl in
// the main process — no Origin, same requests Electron effectively made.

/// Only URLs under the configured API origin are allowed to leave.
fn api_url_allowed(api_base: &str, url: &str) -> bool {
    let base = api_base.trim_end_matches('/');
    url.starts_with(base) && url[base.len()..].chars().next().map(|c| c == '/' || c == '?').unwrap_or(true)
}

/// Headers the renderer is not allowed to spoof through the proxy.
const PROXY_DENY_HEADERS: &[&str] = &[
    "host", "origin", "referer", "cookie", "connection", "content-length",
    "transfer-encoding", "upgrade", "expect", "te", "trailer", "proxy-",
];

fn header_allowed(name: &str) -> bool {
    // RFC 7230 token characters only: a quote or newline in a name would end
    // the `header = "…"` line of the curl config and start a new directive
    // (`output = …`, `url = file://…`).
    let is_token = !name.is_empty()
        && name.len() <= 128
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
    let n = name.to_ascii_lowercase();
    is_token && !PROXY_DENY_HEADERS.iter().any(|d| n == *d || n.starts_with("proxy-"))
}

/// Redirect status codes the proxy follows, fetch()-style.
const PROXY_REDIRECT_STATUSES: &[u16] = &[301, 302, 303, 307, 308];
/// Redirect hops the proxy follows — fetch()'s default bound.
const MAX_PROXY_REDIRECTS: usize = 5;

/// The Location header's target, resolved absolute or relative to `current`.
fn redirect_target(current: &str, location: &str) -> Option<String> {
    let base = tauri::Url::parse(current).ok()?;
    let next = base.join(location).ok()?;
    Some(next.to_string())
}

pub fn api_request(
    state: &AppState,
    method: String,
    url: String,
    headers: Option<std::collections::HashMap<String, String>>,
    body: Option<String>,
    binary: bool,
) -> Value {
    if !api_url_allowed(&state.api_url, &url) {
        return json!({ "status": 0, "error": "URL outside the API origin" });
    }
    // e2e: the fake backend answers instead (plain http on loopback).
    #[cfg(debug_assertions)]
    let url = crate::e2e::rewrite_api_url(state.api_url, &url).unwrap_or(url);
    let proto = if crate::e2e_active() { "=http,https" } else { "=https" };
    let mut method = method.to_ascii_uppercase();
    if !matches!(method.as_str(), "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD") {
        return json!({ "status": 0, "error": format!("method {method} not allowed") });
    }

    // Redirects are followed here, one hop at a time — never by curl `-L`,
    // which forwards our custom headers (Authorization included) to whatever
    // https host a redirect points at. Each hop is re-checked against the
    // API origin before any header leaves again: a redirect outside it stops
    // the chain instead of leaking the token cross-origin.
    let mut current = url;
    let mut send_body = body.as_deref();
    let mut hops = 0usize;
    loop {
        let (dump, stdout, stderr) = match proxy_curl_once(&method, &current, headers.as_ref(), send_body, proto) {
            Ok(v) => v,
            Err(e) => return json!({ "status": 0, "error": e }),
        };

        let text = String::from_utf8_lossy(&stdout);
        let Some(idx) = text.rfind("__DZL_STATUS__") else {
            return json!({ "status": 0, "error": format!("curl: {stderr}") });
        };
        let meta = &text[idx + "__DZL_STATUS__".len()..];
        let mut parts = meta.split_whitespace();
        let status: u16 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let content_type = parts.next().unwrap_or("").to_string();
        let response_headers = parse_last_header_block(&dump);

        if hops < MAX_PROXY_REDIRECTS && PROXY_REDIRECT_STATUSES.contains(&status) {
            let location = match response_headers.get("location") {
                Some(l) => l.clone(),
                // No Location to follow: not a redirect we can act on.
                None => {
                    return final_proxy_response(status, content_type, response_headers, &stdout, meta, binary, &stderr);
                }
            };
            // A Location that resolves against nothing is returned as-is —
            // the renderer sees the 3xx, like fetch() surfacing a broken hop.
            let Some(next) = redirect_target(&current, &location) else {
                return final_proxy_response(status, content_type, response_headers, &stdout, meta, binary, &stderr);
            };
            // Same rule as the entry URL, per hop. e2e exempt: the fake
            // backend lives on loopback http, outside the origin it stands in
            // for, and the harness is a debug-only path.
            if !crate::e2e_active() && !api_url_allowed(&state.api_url, &next) {
                return json!({ "status": 0, "error": "redirect outside the API origin" });
            }
            #[cfg(debug_assertions)]
            let next = crate::e2e::rewrite_api_url(state.api_url, &next).unwrap_or(next);
            // curl -L's (and fetch()'s) conversion: 301/302/303 turn the
            // follow-up into a GET without a body. 307/308 keep both.
            if matches!(status, 301 | 302 | 303) {
                method = "GET".into();
                send_body = None;
            }
            current = next;
            hops += 1;
            continue;
        }

        return final_proxy_response(status, content_type, response_headers, &stdout, meta, binary, &stderr);
    }
}

/// The final (non-redirect) response of a proxied request, in the renderer's
/// `{status, contentType, body, headers}` shape.
fn final_proxy_response(
    status: u16,
    content_type: String,
    response_headers: std::collections::HashMap<String, String>,
    stdout: &[u8],
    meta: &str,
    binary: bool,
    stderr: &str,
) -> Value {
    // Body bytes = stdout minus sentinel line ("\n__DZL_STATUS__..." tail).
    let body_bytes = &stdout[..stdout.len().saturating_sub(meta.len() + "__DZL_STATUS__".len() + 1)];
    let body_v = if binary {
        json!(base64_encode(body_bytes))
    } else {
        json!(String::from_utf8_lossy(body_bytes).into_owned())
    };
    let content_type = response_headers
        .get("content-type")
        .cloned()
        .unwrap_or(content_type);
    let mut res = json!({
        "status": status,
        "contentType": content_type,
        "body": body_v,
        "headers": response_headers,
    });
    // Status 000 = no HTTP response at all (DNS, TLS, timeout, refused): the
    // renderer needs the reason, not an empty 0 that looks like a blank reply.
    if status == 0 {
        res["error"] = json!(if stderr.is_empty() { "curl: no response".to_string() } else { format!("curl: {stderr}") });
    }
    res
}

/// One proxied request over curl, no `-L`: redirects are the caller's to
/// validate and follow (see `api_request`).
///
/// Headers and body carry secrets (auth tokens, passwords). Passing them on
/// the command line exposes them in `ps` to any process — write a curl
/// --config file (0600) plus a body file in temp instead, and clean up.
/// Returns (header dump, stdout, stderr).
fn proxy_curl_once(
    method: &str,
    url: &str,
    headers: Option<&std::collections::HashMap<String, String>>,
    body: Option<&str>,
    proto: &str,
) -> Result<(Vec<u8>, Vec<u8>, String), String> {
    // Unique per call: concurrent api_requests share the process id.
    let uniq = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = std::env::temp_dir().join(format!("dzbl-req-{}-{uniq}", std::process::id()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&tmp)
            .map_err(|e| e.to_string())?;
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    let cleanup = |tmp: &Path| {
        let _ = std::fs::remove_dir_all(tmp);
    };

    let body_path = tmp.join("body");
    if let Some(b) = body {
        std::fs::write(&body_path, b).map_err(|e| {
            cleanup(&tmp);
            e.to_string()
        })?;
    }
    let headers_path = tmp.join("headers");
    let cfg = curl_proxy_config(headers, body.is_some().then_some(body_path.as_path()), &headers_path);

    let cfg_path = tmp.join("config");
    std::fs::write(&cfg_path, &cfg).map_err(|e| {
        cleanup(&tmp);
        e.to_string()
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&cfg_path, std::fs::Permissions::from_mode(0o600));
    }

    let out = std::process::Command::new("curl").no_window()
        .args([
            "-sS", "-X", method,
            "--max-time", "30",
            // No -L here: a redirect is followed by the caller, after the
            // origin re-check — never with our headers attached blind.
            "--proto", proto,
            "-K", &cfg_path.to_string_lossy(),
            // Final line of stdout is the sentinel; the body precedes it.
            "-w", "\n__DZL_STATUS__%{http_code} %{content_type}",
            "--compressed",
            // Globbing off: `[` / `{` in a query string are literal.
            "-g",
            "--",
            url,
        ])
        .output()
        .map_err(|e| {
            cleanup(&tmp);
            format!("proxy failed: {e}")
        })?;
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let dump = std::fs::read(&headers_path).unwrap_or_default();
    cleanup(&tmp);
    Ok((dump, out.stdout, stderr))
}

/// The `-K` config of one proxied request: allowed headers, the body file, the
/// header dump. Secrets stay off the command line (see api_request).
fn curl_proxy_config(
    headers: Option<&std::collections::HashMap<String, String>>,
    body_path: Option<&Path>,
    headers_path: &Path,
) -> String {
    let mut cfg = String::new();
    for (k, v) in headers.into_iter().flatten() {
        if header_allowed(k) {
            // One line per header: a newline would start a new directive.
            let v = curl_config_quote(&v.replace(['\r', '\n'], " "));
            cfg.push_str(&format!("header = \"{k}: {v}\"\n"));
        }
    }
    if let Some(body_path) = body_path {
        cfg.push_str(&format!("data-binary = \"@{}\"\n", curl_config_quote(&body_path.to_string_lossy())));
    }
    cfg.push_str(&format!("dump-header = \"{}\"\n", curl_config_quote(&headers_path.to_string_lossy())));
    cfg
}

/// A value inside a double-quoted curl config string: `\` and `"` escaped. Paths
/// need it as much as header values — unescaped, Windows' `C:\Users\…\body`
/// became `C:Users…body`, so POST bodies went missing and every request left its
/// header dump in the launcher's install directory.
fn curl_config_quote(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Last `Key: Value` header block of a curl --dump-header file, lowercased
/// names, last-wins. Hop-by-hop framing headers are dropped: they describe the
/// curl transfer, not the logical response the renderer reconstructs.
fn parse_last_header_block(dump: &[u8]) -> std::collections::HashMap<String, String> {
    const DROP: &[&str] = &["transfer-encoding", "connection", "keep-alive"];
    let text = String::from_utf8_lossy(dump);
    let block = text.split("\r\n\r\n").filter(|b| !b.trim().is_empty()).last().unwrap_or("");
    let mut headers = std::collections::HashMap::new();
    for line in block.lines().skip(1) {
        let Some((k, v)) = line.split_once(':') else { continue };
        let name = k.trim().to_ascii_lowercase();
        if !name.is_empty() && !DROP.contains(&name.as_str()) {
            headers.insert(name, v.trim().to_string());
        }
    }
    headers
}

fn base64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len() * 4 / 3 + 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[(n >> 18 & 63) as usize] as char);
        out.push(T[(n >> 12 & 63) as usize] as char);
        out.push(if chunk.len() > 1 { T[(n >> 6 & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn redact_covers_windows_profile_vars_longest_first() {
        let vars = vec![
            ("USERPROFILE", r"C:\Users\Bobby".to_string()),
            ("LOCALAPPDATA", r"C:\Users\Bobby\AppData\Local".to_string()),
            ("APPDATA", r"C:\Users\Bobby\AppData\Roaming".to_string()),
            ("USERNAME", "Bobby".to_string()),
        ];
        let text = r"log c:\users\bobby\appdata\local\x.log cwd C:\Users\Bobby\Games roam C:\Users\Bobby\AppData\Roaming\y by BOBBY";
        assert_eq!(
            redact_with(text, &vars, true),
            r"log <LOCALAPPDATA>\x.log cwd <HOME>\Games roam <APPDATA>\y by <USER>"
        );
        // Case-sensitive elsewhere; short usernames are left alone.
        let unix = vec![("HOME", "/home/bob".to_string()), ("USER", "bo".to_string())];
        assert_eq!(redact_with("/home/bob/x /HOME/BOB bo", &unix, false), "<HOME>/x /HOME/BOB bo");
    }

    #[test]
    fn desktop_exec_quotes_spaces_and_specials() {
        assert_eq!(desktop_exec_quote("/home/a b/L.AppImage"), "\"/home/a b/L.AppImage\"");
        // `$` gets one escaping backslash, then that backslash is doubled.
        assert_eq!(desktop_exec_quote("/x/$y%"), "\"/x/\\\\$y%%\"");
    }

    #[test]
    fn whoami_high_integrity_means_elevated() {
        assert!(whoami_groups_elevated(
            "Mandatory Label\\High Mandatory Level Label S-1-16-12288"
        ));
        assert!(!whoami_groups_elevated(
            "Mandatory Label\\Medium Mandatory Level Label S-1-16-8192"
        ));
    }

    #[test]
    fn details_match_by_published_file_id_not_position() {
        let d = details_by_id(vec![
            Some(json!({ "publishedFileId": "222", "title": "B" })),
            None,
            Some(json!({ "publishedFileId": "111", "title": "A" })),
        ]);
        assert_eq!(d.get(&111).and_then(|v| v["title"].as_str()), Some("A"));
        assert_eq!(d.get(&222).and_then(|v| v["title"].as_str()), Some("B"));
        assert_eq!(d.len(), 2);
    }

    #[test]
    fn header_names_cannot_add_curl_directives() {
        assert!(header_allowed("Authorization"));
        assert!(header_allowed("X-Request-Id"));
        assert!(!header_allowed("x\"\nurl = \"file:///etc/passwd"));
        assert!(!header_allowed("Host"));
        assert!(!header_allowed("Proxy-Authorization"));
        assert!(!header_allowed(""));
    }

    /// Real curl, real config file, in a directory whose name contains a
    /// backslash: the Linux stand-in for every Windows path. Unescaped, curl
    /// read `a\b` as `ab`, lost the body and dumped the headers elsewhere.
    #[test]
    fn curl_reads_the_body_and_dumps_headers_where_the_config_says() {
        let dir = std::env::temp_dir().join(format!("dzbl-curl-\\cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let body_path = dir.join("body");
        std::fs::write(&body_path, "{\"code\":\"FRIEND7\"}").unwrap();
        let headers_path = dir.join("headers");

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // Bounded accept: a curl that cannot read its config never connects.
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            let mut sock = loop {
                match listener.accept() {
                    Ok((sock, _)) => break sock,
                    Err(_) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
                    Err(_) => return String::new(),
                }
            };
            sock.set_nonblocking(false).unwrap();
            let mut buf = vec![0u8; 4096];
            let mut got = Vec::new();
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            while let Ok(n) = sock.read(&mut buf) {
                if n == 0 { break; }
                got.extend_from_slice(&buf[..n]);
                if String::from_utf8_lossy(&got).contains("FRIEND7") { break; }
            }
            sock.write_all(b"HTTP/1.1 200 OK\r\nETag: \"v1\"\r\nContent-Length: 2\r\n\r\n{}").unwrap();
            String::from_utf8_lossy(&got).into_owned()
        });

        let mut headers = std::collections::HashMap::new();
        headers.insert("Content-Type".to_string(), "application/json".to_string());
        let cfg = curl_proxy_config(Some(&headers), Some(&body_path), &headers_path);
        let cfg_path = dir.join("config");
        std::fs::write(&cfg_path, cfg).unwrap();
        let out = std::process::Command::new("curl")
            .args(["-sS", "--max-time", "10", "-X", "POST", "-K"])
            .arg(&cfg_path)
            .arg(format!("http://127.0.0.1:{port}/api/x"))
            .output()
            .unwrap();
        let request = server.join().unwrap();
        assert!(out.status.success(), "curl failed: {}", String::from_utf8_lossy(&out.stderr));
        assert!(request.contains("FRIEND7"), "the body reached the server: {request}");
        let dump = std::fs::read_to_string(&headers_path).expect("header dump written where the config said");
        assert_eq!(parse_last_header_block(dump.as_bytes()).get("etag").map(String::as_str), Some("\"v1\""));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
