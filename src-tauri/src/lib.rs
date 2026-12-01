//! Tauri backend for DayZ Beans Launcher — the port of `src/electron/`'s IPC
//! surface. Command names mirror the Electron channels with `-` → `_`, so the
//! renderer bridge translates them mechanically.
//!
//! Layout: `launcher-core` holds the pure logic (A2S, store, VDF, profiles,
//! reminders, update policy…); the modules here hold the app-side runtime
//! (Steam FFI, Discord IPC, mod downloads/junctions, discovery, joins, tray).

mod appmods;
mod discord;
#[cfg(debug_assertions)]
mod e2e;
mod electron_storage;
mod handlers;
mod join;
mod lifecycle;
mod queries;
mod steam;

use launcher_core::process::NoWindow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use launcher_core::{deepsleep, dzsa, identity, snapshot, store::JsonStore};
use serde_json::{json, Value};
use tauri::menu::{CheckMenuItem, CheckMenuItemBuilder, MenuBuilder, MenuItemBuilder};
use tauri::tray::{MouseButton, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Listener, Manager, RunEvent, State, Window};
use tauri_plugin_notification::NotificationExt;

pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The end-to-end harness is driving this process (debug builds only).
pub fn e2e_active() -> bool {
    #[cfg(debug_assertions)]
    {
        e2e::active()
    }
    #[cfg(not(debug_assertions))]
    {
        false
    }
}

/// app-debug.log path, known once setup() has run — the panic hook needs it.
static LOG_PATH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

// ---------------------------------------------------------------------------
// Shared state
// ---------------------------------------------------------------------------

pub struct AppState {
    /// Same file semantics as electron-store's config.json under userData.
    pub store: JsonStore,
    /// config.json's path — reminder threads re-open the store with it.
    pub store_path: PathBuf,
    /// Directory holding server-snapshot.json (Electron used userData).
    pub data_dir: PathBuf,
    /// Documents dir — the DZSA settings live under it.
    pub documents_dir: PathBuf,
    /// API base the updater and anonymous stats hit.
    pub api_url: &'static str,
    pub steam: steam::SteamService,
    pub mods: appmods::ModState,
    pub discovery: queries::DiscoveryState,
    pub updates: handlers::UpdateState,
    pub suspension: handlers::Suspension,
    /// Steam startup phase as Electron tracks it: pending → ready|unavailable.
    pub steam_phase: Mutex<&'static str>,
    pub close_to_tray: AtomicBool,
    pub minimize_to_tray: AtomicBool,
    /// join phase bookkeeping for the deep-sleep check.
    pub join_active: AtomicBool,
    /// app-debug.log — same file Electron's logger wrote under userData.
    pub log_path: PathBuf,
}

impl AppState {
    fn snapshot_path(&self) -> PathBuf {
        self.data_dir.join(snapshot::SNAPSHOT_FILENAME)
    }

    pub fn anonymous_id(&self) -> Option<String> {
        Some(identity::get_anonymous_id(&self.store, None))
    }
}

type CmdResult<T> = Result<T, String>;

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// True unless the player turned notifications off.
///
/// Read from the store rather than passed in, so there is one answer for every
/// caller. Missing (a config written before the option existed, or before the
/// state is managed) means on, which is the default the UI shows.
fn notifications_enabled(app: &AppHandle) -> bool {
    app.try_state::<AppState>()
        .and_then(|state| state.store.get("settings.enableNotifications"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

/// Send an OS notification (port of `Notification` usage in event-reminders).
///
/// The one place every OS notification the app shows goes through — the
/// `show_notification` command the renderer calls through the bridge, and
/// `notify_reminder` inside the backend — so the "Enable notifications" setting
/// is honoured here and a new caller cannot forget it. (NotificationService's
/// `new Notification` fallback is only reached with no bridge, i.e. `ng serve`
/// in a plain browser, never in the packaged app.) The setting used to be
/// stored and read by nothing at all, in this build and in Electron's: the box
/// could be unticked and every notification still arrived.
///
/// Deliberately global, including event reminders: the option carries no
/// qualifier, so a player who turns it off is told nothing until they turn it
/// back on. Exempting reminders, which are opted into one event at a time, is
/// the reasonable alternative and would be an early return in `notify_reminder`
/// instead of here.
pub fn send_notification(app: &AppHandle, title: &str, body: &str) {
    use tauri_plugin_notification::NotificationExt;
    if !notifications_enabled(app) {
        return;
    }
    let _ = app.notification().builder().title(title).body(body).show();
}

/// `shell.open` on a filesystem path — xdg-open / explorer / open.
pub fn open_in_file_manager(path: &Path) -> Result<(), String> {
    // Folders only: handed a file, explorer / xdg-open would run or open it.
    if !path.is_dir() {
        return Err("not a folder".into());
    }
    #[cfg(target_os = "linux")]
    let r = std::process::Command::new("xdg-open").arg(path).spawn();
    #[cfg(windows)]
    let r = std::process::Command::new("explorer").arg(path).spawn();
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg(path).spawn();
    r.map(|_| ()).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Window controls (window-* channels)
// ---------------------------------------------------------------------------

#[tauri::command]
fn window_minimize(window: Window) -> CmdResult<()> {
    window.minimize().map_err(err)
}

#[tauri::command]
fn window_maximize(window: Window) -> CmdResult<()> {
    if window.is_maximized().map_err(err)? {
        window.unmaximize().map_err(err)
    } else {
        window.maximize().map_err(err)
    }
}

#[tauri::command]
fn window_close(window: Window) -> CmdResult<()> {
    window.close().map_err(err)
}

#[tauri::command]
fn window_is_maximized(window: Window) -> CmdResult<bool> {
    window.is_maximized().map_err(err)
}

#[tauri::command]
fn window_toggle_fullscreen(window: Window) -> CmdResult<()> {
    window
        .set_fullscreen(!window.is_fullscreen().map_err(err)?)
        .map_err(err)
}

#[tauri::command]
fn window_is_fullscreen(window: Window) -> CmdResult<bool> {
    window.is_fullscreen().map_err(err)
}

#[tauri::command]
fn force_quit(app: AppHandle) {
    app.exit(0);
}

/// `request_restart`, not `restart`: a sync command runs on the main thread,
/// where `restart()` relaunches at once and skips RunEvent::Exit — no Steam
/// shutdown, no saved bounds, and the single-instance lock still held, so the
/// new process could find it taken and quit. The request goes through Exit.
#[tauri::command]
fn restart_app(app: AppHandle) {
    app.request_restart();
}

// ---------------------------------------------------------------------------
// Config store (setStoreData/getStoreData/deleteStoreData/save-settings)
// ---------------------------------------------------------------------------

#[tauri::command]
fn get_store_data(state: State<'_, AppState>, key: String) -> CmdResult<Value> {
    Ok(state.store.get(&key).unwrap_or(Value::Null))
}

/// Drop the Electron handoff once the renderer has put it back into localStorage.
///
/// Its own command rather than widening `renderer_may_write`: that list guards keys
/// the renderer may *set*, and this only ever removes one. The snapshot has to
/// survive until it is applied — the renderer can read it before setup has written
/// it — so clearing is the renderer's to call, not something setup can assume.
#[tauri::command]
fn clear_renderer_handoff(state: State<'_, AppState>) -> CmdResult<bool> {
    if state.store.get(electron_storage::HANDOFF_STORE_KEY).is_none() {
        return Ok(false);
    }
    state
        .store
        .set(electron_storage::HANDOFF_STORE_KEY, None)
        .map_err(err)?;
    if let Some(path) = LOG_PATH.get() {
        handlers::write_log_line(path, "Electron handoff: applied by the renderer, cleared");
    }
    Ok(true)
}

/// Keys the renderer may write through setStoreData/deleteStoreData. Electron
/// let it write any key, which made `settings.dayzPath` (the folder whose
/// DayZ_BE.exe a join spawns) renderer-writable around save-settings' checks.
/// Every renderer caller is in app.component.ts (changelog + rating prompt).
const RENDERER_STORE_KEYS: &[&str] = &["lastSeenVersion", "launchCount", "ratingPromptDone"];

fn renderer_may_write(key: &str) -> bool {
    RENDERER_STORE_KEYS.contains(&key)
}

#[tauri::command]
fn set_store_data(state: State<'_, AppState>, key: String, value: Value) -> Value {
    if !renderer_may_write(&key) {
        return json!({ "success": false, "error": format!("store key '{key}' is not writable") });
    }
    match state.store.set(&key, Some(value)) {
        Ok(()) => json!({ "success": true }),
        Err(e) => json!({ "success": false, "error": e.to_string() }),
    }
}

#[tauri::command]
fn delete_store_data(state: State<'_, AppState>, key: String) -> Value {
    if !renderer_may_write(&key) {
        return json!({ "success": false, "error": format!("store key '{key}' is not writable") });
    }
    match state.store.set(&key, None) {
        Ok(()) => json!({ "success": true }),
        Err(e) => json!({ "success": false, "error": e.to_string() }),
    }
}

/// save-settings: the Electron handler selectively whitelists which settings
/// may reach the store — keep the same list rather than dumping the payload.
#[tauri::command]
fn save_settings(app: AppHandle, state: State<'_, AppState>, settings: Value) -> CmdResult<bool> {
    let Some(map) = settings.as_object() else {
        return Ok(false);
    };
    let store = &state.store;
    let put = |k: &str| -> CmdResult<()> {
        if let Some(v) = map.get(k) {
            store.set(&format!("settings.{k}"), Some(v.clone())).map_err(err)?;
        }
        Ok(())
    };

    // An empty path never overwrites a saved one — the renderer syncs '' before
    // detection reports back. Clearing is its own flag (see electron version).
    match map.get("clearDayzPath").and_then(Value::as_bool) {
        Some(true) => {
            store.set("settings.dayzPath", None).map_err(err)?;
        }
        _ => {
            if let Some(p) = map.get("dayzPath").and_then(Value::as_str) {
                if !p.trim().is_empty() {
                    store.set("settings.dayzPath", Some(json!(p))).map_err(err)?;
                }
            }
        }
    }
    if let Some(p) = map.get("dayzExpPath").and_then(Value::as_str) {
        if !p.trim().is_empty() {
            store.set("settings.dayzExpPath", Some(json!(p))).map_err(err)?;
        }
    }
    for k in [
        "launchParameters",
        "musicIntro",
        "musicVolume",
        "musicMuted",
        "profileName",
        "windowMode",
        "noPause",
        "profilesPath",
        "autoLaunch",
        "minimizeToTray",
        "startMinimized",
        "closeToTray",
        "enableNotifications",
        "autoUpdate",
        "checkForUpdatesOnStartup",
        "hideDiscordServerDetails",
        "crashReporting",
    ] {
        put(k)?;
    }
    // Tray flags also drive the window-event policy.
    if let Some(v) = map.get("closeToTray").and_then(Value::as_bool) {
        state.close_to_tray.store(v, Ordering::SeqCst);
    }
    if let Some(v) = map.get("minimizeToTray").and_then(Value::as_bool) {
        state.minimize_to_tray.store(v, Ordering::SeqCst);
    }
    // The tray's "Mute music" tick is only set when the tray is built.
    if let Some(v) = map.get("musicMuted").and_then(Value::as_bool) {
        set_tray_muted(&app, v);
    }
    Ok(true)
}

// ---------------------------------------------------------------------------
// Identity + app info
// ---------------------------------------------------------------------------

#[tauri::command]
fn get_anonymous_id(state: State<'_, AppState>, legacy_id: Option<String>) -> String {
    identity::get_anonymous_id(&state.store, legacy_id.as_deref())
}

#[tauri::command]
fn get_app_version(app: AppHandle) -> String {
    app.package_info().version.to_string()
}

#[tauri::command]
fn get_api_urls(state: State<'_, AppState>) -> Value {
    json!({ "apiUrl": state.api_url })
}

// ---------------------------------------------------------------------------
// Snapshot (snapshot-* channels)
// ---------------------------------------------------------------------------

#[tauri::command]
fn snapshot_write(state: State<'_, AppState>, envelope: Value) -> CmdResult<Value> {
    if envelope.get("payload").and_then(Value::as_str).map(str::len).unwrap_or(0)
        > launcher_core::limits::SNAPSHOT_MAX_BYTES
    {
        return Err("snapshot payload too large".into());
    }
    let env: snapshot::SnapshotEnvelope = serde_json::from_value(envelope).map_err(err)?;
    serde_json::to_value(snapshot::write_snapshot(&state.snapshot_path(), &env)).map_err(err)
}

#[tauri::command]
fn snapshot_read(state: State<'_, AppState>) -> CmdResult<Value> {
    match snapshot::read_snapshot(&state.snapshot_path()) {
        Some(env) => serde_json::to_value(env).map_err(err),
        None => Ok(Value::Null),
    }
}

#[tauri::command]
fn snapshot_clear(state: State<'_, AppState>) -> Value {
    json!({ "success": snapshot::clear_snapshot(&state.snapshot_path()) })
}

#[tauri::command]
fn snapshot_stat(state: State<'_, AppState>) -> CmdResult<Value> {
    serde_json::to_value(snapshot::stat_snapshot(&state.snapshot_path())).map_err(err)
}

// ---------------------------------------------------------------------------
// DZSA import (dzsa-import-*)
// ---------------------------------------------------------------------------

#[tauri::command]
fn dzsa_import_detect(state: State<'_, AppState>) -> CmdResult<Value> {
    serde_json::to_value(dzsa::detect_dzsa_import(&state.documents_dir)).map_err(err)
}

#[tauri::command]
fn dzsa_import_read(state: State<'_, AppState>) -> CmdResult<Value> {
    match dzsa::read_dzsa_import(&state.documents_dir) {
        Some(s) => serde_json::to_value(s).map_err(err),
        None => Ok(Value::Null),
    }
}

// ---------------------------------------------------------------------------
// Filesystem / shell (open-*, showOpenDialog)
// ---------------------------------------------------------------------------

/// Open `url` in the system handler if the external allowlist accepts it — the
/// one path for `open_external` and for links the webview is not allowed to follow.
fn open_allowed_external(app: &AppHandle, url: &str) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    // Same allowlist as Electron's isAllowedExternalUrl — http/https/mailto +
    // steam://url/(CommunityFilePage|SteamWorkshopPage)/<digits> only.
    if !launcher_core::external_url::is_allowed_external_url(url) {
        return Err("URL not allowed".into());
    }
    app.opener().open_url(url, None::<&str>).map_err(err)
}

#[tauri::command]
async fn open_external(app: AppHandle, url: String) -> CmdResult<Value> {
    match open_allowed_external(&app, &url) {
        Ok(()) => Ok(json!({ "success": true })),
        Err(e) => Ok(json!({ "success": false, "error": e })),
    }
}

#[tauri::command]
async fn open_log_folder(app: AppHandle) -> Value {
    use tauri_plugin_opener::OpenerExt;
    // Electron's shape: { success, path } / { success: false, error }.
    let dir = match app.path().app_log_dir() {
        Ok(d) => d,
        Err(e) => return json!({ "success": false, "error": e.to_string() }),
    };
    let _ = std::fs::create_dir_all(&dir);
    match app.opener().open_path(dir.to_string_lossy().into_owned(), None::<&str>) {
        Ok(()) => json!({ "success": true, "path": dir.to_string_lossy() }),
        Err(e) => json!({ "success": false, "error": e.to_string() }),
    }
}

#[tauri::command]
async fn open_mod_folder(state: State<'_, AppState>, workshop_id: String) -> CmdResult<Value> {
    Ok(handlers::open_mod_folder(&state, workshop_id))
}

#[tauri::command]
async fn show_open_dialog(app: AppHandle, options: Value) -> CmdResult<Value> {
    use tauri_plugin_dialog::DialogExt;
    // Electron's OpenDialogOptions subset the renderer uses: title,
    // defaultPath, filters, properties (openDirectory / multiSelections).
    let mut dialog = app.dialog().file();
    if let Some(title) = options.get("title").and_then(Value::as_str) {
        dialog = dialog.set_title(title);
    }
    if let Some(default) = options.get("defaultPath").and_then(Value::as_str).filter(|p| !p.is_empty()) {
        let p = Path::new(default);
        dialog = if p.is_dir() {
            dialog.set_directory(p)
        } else {
            if let Some(parent) = p.parent().filter(|d| d.is_dir()) {
                dialog = dialog.set_directory(parent);
            }
            match p.file_name().and_then(|n| n.to_str()) {
                Some(name) => dialog.set_file_name(name),
                None => dialog,
            }
        };
    }
    for f in options.get("filters").and_then(Value::as_array).into_iter().flatten() {
        let name = f.get("name").and_then(Value::as_str).unwrap_or("");
        let exts: Vec<&str> = f
            .get("extensions")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if !exts.is_empty() {
            dialog = dialog.add_filter(name, &exts);
        }
    }
    if let Some(w) = app.get_webview_window("main") {
        dialog = dialog.set_parent(&w);
    }
    let has = |prop: &str| {
        options
            .get("properties")
            .and_then(Value::as_array)
            .map(|p| p.iter().any(|v| v == prop))
            .unwrap_or(false)
    };
    let paths: Vec<String> = match (has("openDirectory"), has("multiSelections")) {
        (true, true) => dialog.blocking_pick_folders().unwrap_or_default().iter().map(|p| p.to_string()).collect(),
        (true, false) => dialog.blocking_pick_folder().map(|p| vec![p.to_string()]).unwrap_or_default(),
        (false, true) => dialog.blocking_pick_files().unwrap_or_default().iter().map(|p| p.to_string()).collect(),
        (false, false) => dialog.blocking_pick_file().map(|p| vec![p.to_string()]).unwrap_or_default(),
    };
    Ok(json!({ "canceled": paths.is_empty(), "filePaths": paths }))
}

#[tauri::command]
fn show_notification(app: AppHandle, options: Value) -> CmdResult<()> {
    let title = options
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("DayZ Beans Launcher");
    let body = options.get("body").and_then(Value::as_str).unwrap_or("");
    send_notification(&app, title, body);
    Ok(())
}

// ---------------------------------------------------------------------------
// Process controls
// ---------------------------------------------------------------------------

#[tauri::command]
async fn is_dayz_running(app: AppHandle) -> CmdResult<Value> {
    Ok(spawn_state(&app, handlers::is_dayz_running).await)
}

#[tauri::command]
async fn kill_dayz_processes(app: AppHandle) -> CmdResult<Value> {
    Ok(spawn_state(&app, handlers::kill_dayz_processes).await)
}

// ---------------------------------------------------------------------------
// Join flow — long-running, so it runs on a blocking thread
// ---------------------------------------------------------------------------

#[tauri::command]
async fn join_server(app: AppHandle, server_data: Value) -> CmdResult<Value> {
    Ok(tauri::async_runtime::spawn_blocking(move || {
        // join_active is join.rs's JoinGuard's to set and clear.
        let state = app.state::<AppState>();
        handlers::join_server(&app, &state, server_data)
    })
    .await
    .unwrap_or_else(|e| json!({ "success": false, "error": e.to_string() })))
}

#[tauri::command]
fn cancel_join_process(
    app: AppHandle,
    state: State<'_, AppState>,
    discord: State<'_, discord::DiscordService>,
) -> Value {
    handlers::cancel_join_process(&app, &state, &discord)
}

// ---------------------------------------------------------------------------
// Steam / Workshop
// ---------------------------------------------------------------------------

#[tauri::command]
fn steam_is_initialized(state: State<'_, AppState>) -> bool {
    handlers::steam_is_initialized(&state)
}

#[tauri::command]
async fn steam_ensure_initialized(app: AppHandle) -> CmdResult<bool> {
    Ok(spawn_state_or(&app, false, handlers::steam_ensure_initialized).await)
}

#[tauri::command]
async fn steam_is_running(app: AppHandle) -> CmdResult<bool> {
    Ok(spawn_state_or(&app, false, handlers::steam_is_running).await)
}

#[tauri::command]
async fn steam_get_diagnostics(app: AppHandle) -> CmdResult<Value> {
    Ok(spawn_state(&app, handlers::steam_get_diagnostics).await)
}

#[tauri::command]
async fn steam_detect_installation(app: AppHandle) -> CmdResult<Value> {
    Ok(spawn_state(&app, handlers::steam_detect_installation).await)
}

#[tauri::command]
async fn steam_get_user_info(app: AppHandle) -> CmdResult<Value> {
    Ok(spawn_state(&app, handlers::steam_get_user_info).await)
}

#[tauri::command]
async fn steam_get_friends_playing(app: AppHandle) -> CmdResult<Value> {
    Ok(spawn_state(&app, handlers::steam_get_friends_playing).await)
}

#[tauri::command]
async fn steam_get_friend_avatar(app: AppHandle, steam_id: String) -> CmdResult<Value> {
    Ok(spawn_state(&app, move |s| handlers::steam_get_friend_avatar(s, &steam_id)).await)
}

#[tauri::command]
async fn steam_get_subscribed_items(app: AppHandle) -> CmdResult<Value> {
    Ok(spawn_state(&app, move |s| handlers::steam_get_subscribed_items(s, false)).await)
}

#[tauri::command]
async fn steam_get_subscribed_items_fast(app: AppHandle) -> CmdResult<Value> {
    Ok(spawn_state(&app, move |s| handlers::steam_get_subscribed_items(s, true)).await)
}

#[tauri::command]
async fn steam_subscribe_item(app: AppHandle, published_file_id: String) -> CmdResult<Value> {
    Ok(spawn_state(&app, move |s| {
        handlers::steam_subscribe_item(s, published_file_id)
    })
    .await)
}

#[tauri::command]
async fn steam_unsubscribe_item(app: AppHandle, published_file_id: String) -> CmdResult<Value> {
    Ok(spawn_state(&app, move |s| {
        handlers::steam_unsubscribe_item(s, published_file_id)
    })
    .await)
}

#[tauri::command]
async fn steam_get_item_download_info(app: AppHandle, published_file_id: String) -> CmdResult<Value> {
    Ok(spawn_state(&app, move |s| {
        handlers::steam_get_item_download_info(s, published_file_id)
    })
    .await)
}

#[tauri::command]
async fn steam_get_item_install_info(app: AppHandle, published_file_id: String) -> CmdResult<Value> {
    Ok(spawn_state(&app, move |s| {
        handlers::steam_get_item_install_info(s, published_file_id)
    })
    .await)
}

#[tauri::command]
async fn steam_get_workshop_item_details(app: AppHandle, published_file_id: String) -> CmdResult<Value> {
    Ok(spawn_state(&app, move |s| {
        handlers::steam_get_workshop_item_details(s, published_file_id)
    })
    .await)
}

#[tauri::command]
async fn steam_get_workshop_items_batch(app: AppHandle, published_file_ids: Vec<String>) -> CmdResult<Value> {
    if published_file_ids.len() > launcher_core::limits::MAX_WORKSHOP_BATCH {
        return Err(format!("at most {} ids per call", launcher_core::limits::MAX_WORKSHOP_BATCH));
    }
    Ok(spawn_state(&app, move |s| {
        handlers::steam_get_workshop_items_batch(s, published_file_ids)
    })
    .await)
}

#[tauri::command]
async fn is_mod_installed(app: AppHandle, published_file_id: String) -> CmdResult<Value> {
    Ok(spawn_state(&app, move |s| handlers::is_mod_installed(s, published_file_id)).await)
}

#[tauri::command]
async fn is_mod_installed_on_disk(app: AppHandle, workshop_id: String) -> CmdResult<Value> {
    Ok(spawn_state(&app, move |s| handlers::is_mod_installed_on_disk(s, workshop_id)).await)
}

#[tauri::command]
async fn get_installed_mods_from_disk(app: AppHandle) -> CmdResult<Value> {
    Ok(spawn_state(&app, handlers::get_installed_mods_from_disk).await)
}

#[tauri::command]
async fn steam_force_download(app: AppHandle, published_file_id: String) -> CmdResult<Value> {
    Ok(spawn_state(&app, move |s| handlers::steam_force_download(s, published_file_id)).await)
}

#[tauri::command]
async fn steam_get_mod_update_status(
    app: AppHandle,
    published_file_id: String,
    query_workshop: Option<bool>,
) -> CmdResult<Value> {
    Ok(spawn_state(&app, move |s| {
        handlers::steam_get_mod_update_status(s, published_file_id, query_workshop)
    })
    .await)
}

#[tauri::command]
async fn steam_get_mod_update_statuses(app: AppHandle, published_file_ids: Vec<String>) -> CmdResult<Value> {
    // Same cap as the sibling batch commands: without it a caller can force
    // one 30 s Workshop round-trip per 50 ids against the Steam thread.
    if published_file_ids.len() > launcher_core::limits::MAX_WORKSHOP_BATCH {
        return Err(format!("at most {} ids per call", launcher_core::limits::MAX_WORKSHOP_BATCH));
    }
    Ok(spawn_state(&app, move |s| {
        handlers::steam_get_mod_update_statuses(s, published_file_ids)
    })
    .await)
}

#[tauri::command]
async fn steam_get_mod_sizes(app: AppHandle, workshop_ids: Vec<String>) -> CmdResult<Value> {
    if workshop_ids.len() > launcher_core::limits::MAX_WORKSHOP_BATCH {
        return Err(format!("at most {} ids per call", launcher_core::limits::MAX_WORKSHOP_BATCH));
    }
    Ok(spawn_state(&app, move |s| handlers::steam_get_mod_sizes(s, workshop_ids)).await)
}

#[tauri::command]
async fn mods_sweep_updates(app: AppHandle) -> CmdResult<Value> {
    Ok(tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        handlers::mods_sweep_updates(&app, &state)
    })
    .await
    .unwrap_or_else(|e| json!({ "success": false, "error": e.to_string() })))
}

// ---------------------------------------------------------------------------
// DayZ install & profiles
// ---------------------------------------------------------------------------

#[tauri::command]
async fn verify_dayz_installation(app: AppHandle) -> CmdResult<Value> {
    Ok(spawn_state(&app, handlers::verify_dayz_installation).await)
}

#[tauri::command]
async fn find_dayz_edition(app: AppHandle, edition: String) -> CmdResult<Value> {
    Ok(spawn_state(&app, move |s| handlers::find_dayz_edition(s, edition)).await)
}

#[tauri::command]
async fn get_dayz_game_version(app: AppHandle, edition: String) -> CmdResult<Value> {
    Ok(spawn_state(&app, move |s| handlers::get_dayz_game_version(s, edition)).await)
}

#[tauri::command]
async fn verify_dayz_path(app: AppHandle, dayz_path: String) -> CmdResult<Value> {
    Ok(spawn_state(&app, move |s| handlers::verify_dayz_path(s, dayz_path)).await)
}

#[tauri::command]
async fn list_dayz_profiles(app: AppHandle) -> CmdResult<Value> {
    Ok(spawn_state(&app, handlers::list_dayz_profiles).await)
}

#[tauri::command]
async fn clone_dayz_profile(app: AppHandle, payload: Value) -> CmdResult<Value> {
    Ok(spawn_state(&app, move |s| handlers::clone_dayz_profile(s, payload)).await)
}

#[tauri::command]
async fn check_dayz_profile_drift(app: AppHandle) -> CmdResult<Value> {
    Ok(spawn_state(&app, handlers::check_dayz_profile_drift).await)
}

#[tauri::command]
async fn resolve_profiles_folder(app: AppHandle) -> CmdResult<Value> {
    Ok(spawn_state(&app, handlers::resolve_profiles_folder).await)
}

#[tauri::command]
async fn open_profiles_folder(app: AppHandle) -> CmdResult<Value> {
    Ok(spawn_state(&app, handlers::open_profiles_folder).await)
}

// ---------------------------------------------------------------------------
// Queries & discovery
// ---------------------------------------------------------------------------

#[tauri::command]
async fn ping_server(app: AppHandle, host: String) -> CmdResult<Value> {
    Ok(spawn_state(&app, move |_| handlers::ping_server(host)).await)
}

#[tauri::command]
async fn ping_server_gamedig(
    app: AppHandle,
    ip: String,
    query_port: u16,
    timeout: Option<u64>,
) -> CmdResult<Value> {
    Ok(spawn_state(&app, move |s| {
        handlers::ping_server_gamedig(s, ip, query_port, timeout)
    })
    .await)
}

#[tauri::command]
async fn ping_servers_gamedig(
    app: AppHandle,
    servers: Vec<Value>,
    concurrency: Option<u32>,
    timeout: Option<u64>,
) -> CmdResult<Value> {
    if servers.len() > launcher_core::limits::MAX_PING_BATCH {
        return Err(format!("at most {} servers per call", launcher_core::limits::MAX_PING_BATCH));
    }
    Ok(spawn_state(&app, move |s| {
        handlers::ping_servers_gamedig(s, servers, concurrency, timeout)
    })
    .await)
}

#[tauri::command]
async fn get_server_info_gamedig(
    app: AppHandle,
    ip: String,
    query_port: u16,
    timeout: Option<u64>,
) -> CmdResult<Value> {
    Ok(spawn_state(&app, move |_| {
        handlers::get_server_info_gamedig(ip, query_port, timeout)
    })
    .await)
}

#[tauri::command]
async fn discover_local_servers(app: AppHandle, options: Value) -> CmdResult<Value> {
    Ok(tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        handlers::discover_local_servers(&state, options)
    })
    .await
    .unwrap_or_else(|e| json!({ "servers": [], "scannedPorts": [], "lanScanned": false, "tookMs": 0, "error": e.to_string() })))
}

#[tauri::command]
async fn query_dayz_server(app: AppHandle, target: Value) -> CmdResult<Value> {
    Ok(tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        handlers::query_dayz_server(&state, target)
    })
    .await
    .unwrap_or_else(|e| json!({ "ok": false, "reason": "timeout", "triedPorts": [], "error": e.to_string() })))
}

#[tauri::command]
fn clear_ping_cache(state: State<'_, AppState>) -> Value {
    state
        .discovery
        .ping_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    json!({ "success": true })
}

/// `api_request` — generic proxy for renderer HttpClient calls that would
/// otherwise die on the backend's CORS allowlist (Origin: tauri://localhost).
#[tauri::command]
async fn api_request(
    app: AppHandle,
    method: String,
    url: String,
    headers: Option<std::collections::HashMap<String, String>>,
    body: Option<String>,
    binary: Option<bool>,
) -> CmdResult<Value> {
    Ok(spawn_state(&app, move |s| {
        handlers::api_request(s, method, url, headers, body, binary.unwrap_or(false))
    })
    .await)
}

#[tauri::command]
fn get_spotlight_server_id(state: State<'_, AppState>) -> Value {
    handlers::get_spotlight_server_id(&state)
}

/// Splash "PLAY THIS SERVER" click — loading.html forwards it over raw IPC
/// (`__TAURI_INTERNALS__.invoke`) before the page is replaced by the app;
/// Angular picks the flag up via get_spotlight_server_id.
#[tauri::command]
fn spotlight_join_requested(state: State<'_, AppState>) -> CmdResult<()> {
    state
        .store
        .set("spotlightJoinRequested", Some(json!(true)))
        .map_err(err)
}

#[tauri::command]
fn get_steam_status(state: State<'_, AppState>) -> Value {
    handlers::get_steam_status(&state)
}

// ---------------------------------------------------------------------------
// Discord
// ---------------------------------------------------------------------------

#[tauri::command]
fn discord_update_presence(app: AppHandle, data: Value) -> Value {
    let discord = app.state::<discord::DiscordService>();
    let state = app.state::<AppState>();
    handlers::discord_update_presence(&state, &discord, data)
}

#[tauri::command]
fn discord_set_browsing(app: AppHandle) -> Value {
    handlers::discord_set_browsing(&app.state(), &app.state::<discord::DiscordService>())
}

#[tauri::command]
fn discord_set_viewing_server(
    app: AppHandle,
    server_name: String,
    server_ip: Option<String>,
    server_port: Option<u16>,
    player_count: Option<u32>,
    max_players: Option<u32>,
    is_premium_server: Option<bool>,
) -> Value {
    handlers::discord_set_viewing_server(
        &app.state(),
        &app.state::<discord::DiscordService>(),
        Some(server_name),
        server_ip,
        server_port,
        player_count,
        max_players,
        is_premium_server,
    )
}

#[tauri::command]
fn discord_set_connecting(
    app: AppHandle,
    server_name: Option<String>,
    server_ip: Option<String>,
    server_port: Option<u16>,
    is_premium_server: Option<bool>,
) -> Value {
    handlers::discord_set_connecting(
        &app.state(),
        &app.state::<discord::DiscordService>(),
        server_name,
        server_ip,
        server_port,
        is_premium_server,
    )
}

#[tauri::command]
fn discord_set_downloading(
    app: AppHandle,
    mod_count: Option<u32>,
    download_progress: Option<u32>,
    server_name: Option<String>,
    server_ip: Option<String>,
    server_port: Option<u16>,
    is_premium_server: Option<bool>,
) -> Value {
    handlers::discord_set_downloading(
        &app.state(),
        &app.state::<discord::DiscordService>(),
        mod_count,
        download_progress,
        server_name,
        server_ip,
        server_port,
        is_premium_server,
    )
}

#[tauri::command]
fn discord_set_playing(
    app: AppHandle,
    server_name: Option<String>,
    server_ip: Option<String>,
    server_port: Option<u16>,
    is_premium_server: Option<bool>,
    player_count: Option<u32>,
    max_players: Option<u32>,
) -> Value {
    handlers::discord_set_playing(
        &app.state(),
        &app.state::<discord::DiscordService>(),
        server_name,
        server_ip,
        server_port,
        is_premium_server,
        player_count,
        max_players,
    )
}

#[tauri::command]
fn discord_set_managing_mods(app: AppHandle, mod_count: Option<u32>) -> Value {
    handlers::discord_set_managing_mods(&app.state(), &app.state::<discord::DiscordService>(), mod_count)
}

#[tauri::command]
fn discord_clear_presence(app: AppHandle) -> Value {
    handlers::discord_clear_presence(&app.state::<discord::DiscordService>())
}

#[tauri::command]
fn discord_is_connected(app: AppHandle) -> bool {
    app.state::<discord::DiscordService>().is_connected()
}

// ---------------------------------------------------------------------------
// Event reminders
// ---------------------------------------------------------------------------

#[tauri::command]
fn event_reminder_list(state: State<'_, AppState>) -> Vec<String> {
    handlers::event_reminder_list(&state)
}

#[tauri::command]
fn event_reminder_set(app: AppHandle, reminder: Value) -> Vec<String> {
    let state = app.state::<AppState>();
    handlers::event_reminder_set(&app, &state, reminder)
}

#[tauri::command]
fn event_reminder_remove(state: State<'_, AppState>, event_id: String) -> Vec<String> {
    handlers::event_reminder_remove(&state, event_id)
}

#[tauri::command]
fn event_reminder_reconcile(app: AppHandle, input: Value) -> Vec<String> {
    let state = app.state::<AppState>();
    handlers::event_reminder_reconcile(&app, &state, input)
}

// ---------------------------------------------------------------------------
// Updater
// ---------------------------------------------------------------------------

#[tauri::command]
async fn check_for_updates(app: AppHandle) -> CmdResult<Value> {
    let app2 = app.clone();
    Ok(tauri::async_runtime::spawn_blocking(move || {
        let state = app2.state::<AppState>();
        handlers::check_for_updates(&app2, &state)
    })
    .await
    .unwrap_or_else(|e| json!({ "success": false, "error": e.to_string() })))
}

#[tauri::command]
async fn download_and_install_update(app: AppHandle, update_info: Value) -> CmdResult<Value> {
    Ok(tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        handlers::download_and_install_update(&app, &state, Some(update_info))
    })
    .await
    .unwrap_or_else(|e| json!({ "success": false, "error": e.to_string() })))
}

#[tauri::command]
async fn download_update(app: AppHandle) -> CmdResult<Value> {
    Ok(tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        handlers::download_update(&app, &state)
    })
    .await
    .unwrap_or_else(|e| json!({ "success": false, "error": e.to_string() })))
}

#[tauri::command]
async fn install_update(app: AppHandle) -> CmdResult<Value> {
    Ok(tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        handlers::install_update(&app, &state)
    })
    .await
    .unwrap_or_else(|e| json!({ "success": false, "error": e.to_string() })))
}

/// Async + blocking pool: the native dialog blocks until answered, and must
/// not do so on the main thread that has to paint it.
#[tauri::command]
async fn show_update_dialog(app: AppHandle, update_info: Value) -> CmdResult<Value> {
    Ok(tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        handlers::show_update_dialog(&app, &state, update_info)
    })
    .await
    .unwrap_or(json!(false)))
}

#[tauri::command]
fn set_auto_download(state: State<'_, AppState>, enabled: bool) -> Value {
    handlers::set_auto_download(&state, enabled)
}

#[tauri::command]
fn set_auto_install(state: State<'_, AppState>, enabled: bool) -> Value {
    handlers::set_auto_install(&state, enabled)
}

#[tauri::command]
fn get_download_status(state: State<'_, AppState>) -> Value {
    handlers::get_download_status(&state)
}

// ---------------------------------------------------------------------------
// System integration
// ---------------------------------------------------------------------------

#[tauri::command]
fn set_close_to_tray(state: State<'_, AppState>, enabled: bool) -> Value {
    handlers::set_close_to_tray(&state, enabled)
}

#[tauri::command]
fn set_minimize_to_tray(state: State<'_, AppState>, enabled: bool) -> Value {
    handlers::set_minimize_to_tray(&state, enabled)
}

#[tauri::command]
async fn set_auto_start(app: AppHandle, enabled: bool) -> CmdResult<Value> {
    Ok(spawn_state(&app, move |s| handlers::set_auto_start(s, enabled)).await)
}

#[tauri::command]
async fn get_auto_start(app: AppHandle) -> CmdResult<bool> {
    Ok(spawn_state_or(&app, false, handlers::get_auto_start).await)
}

#[tauri::command]
fn start_minimized(app: AppHandle) -> Value {
    handlers::start_minimized(&app)
}

#[tauri::command]
fn get_suspension_state(state: State<'_, AppState>) -> Value {
    handlers::get_suspension_state(&state)
}

/// The bridge calls this right after it starts listening on a buffered
/// channel: from now on events go to the page live, and it gets what it missed.
#[tauri::command]
fn take_pending_events(pending: State<'_, lifecycle::PendingEvents>, channel: String) -> CmdResult<Vec<Value>> {
    if !lifecycle::BUFFERED_CHANNELS.contains(&channel.as_str()) {
        return Err(format!("not a buffered channel: {channel}"));
    }
    Ok(pending.subscribe(&channel))
}

// ---------------------------------------------------------------------------
// Dev self-test: the webview reports DOM + bridge state back over real IPC.
// Debug builds only, like e2e: release never registers these commands, so no
// env var can make a shipped build write the fixed /tmp paths or the log.
// ---------------------------------------------------------------------------

#[cfg(debug_assertions)]
#[tauri::command]
fn self_test(report: String) {
    if std::env::var_os("DZL_SELF_TEST").is_none() {
        return;
    }
    let _ = std::fs::write("/tmp/dayz-beans-launcher-selftest.json", &report);
    eprintln!("self-test: {report}");
}

#[cfg(debug_assertions)]
static START_INSTANT: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

#[cfg(debug_assertions)]
static RENDER_PROBED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// DEBUG (temporary): receives the style-diag JSON from the webview — async
/// fetch results can't be returned through evaluate_script, so the JS calls
/// this instead. Logged to the app log file like the rest of the diag.
#[cfg(debug_assertions)]
#[tauri::command]
fn style_diag(app: AppHandle, report: String) {
    // Same gate as self_test: a shipped build never lets the page write the log.
    if std::env::var_os("DZL_SELF_TEST").is_none() {
        return;
    }
    let report: String = report.chars().take(64 * 1024).collect();
    let log_path = app.state::<AppState>().log_path.clone();
    handlers::write_log_line(&log_path, &format!("style-diag: {report}"));
    eprintln!("style-diag: {report}");
}

#[cfg(debug_assertions)]
#[tauri::command]
fn render_probe(ms: u64) {
    if std::env::var_os("DZL_SELF_TEST").is_none()
        || RENDER_PROBED.swap(true, std::sync::atomic::Ordering::SeqCst)
    {
        return;
    }
    let elapsed = START_INSTANT
        .get()
        .map(|i| i.elapsed().as_millis() as u64)
        .unwrap_or(ms);
    let _ = std::fs::write(
        "/tmp/dayz-beans-launcher-render.json",
        format!("{{\"timeToRenderMs\": {elapsed}, \"domMs\": {ms}}}"),
    );
    eprintln!("render-probe: {elapsed}ms (dom {ms}ms)");
}

#[cfg(debug_assertions)]
fn schedule_self_test(app: &AppHandle) {
    if std::env::var_os("DZL_SELF_TEST").is_none() {
        return;
    }
    let Some(window) = app.get_webview_window("main") else {
        eprintln!("self-test: main webview window not found");
        return;
    };
    // Render-time probe: poll the DOM from ~0.4s until the Angular root grows
    // past 50KB, then report elapsed ms — comparable to Electron's
    // "Angular app bootstrap complete" marker.
    // Re-inject every second: the splash page is replaced by index.html, which
    // kills any poller already running — each fresh page needs its own.
    let render_win = window.clone();
    std::thread::spawn(move || {
        let poll_js = r#"(function() {
                 if (window.__dzlRenderPoll) return;
                 window.__dzlRenderPoll = true;
                 var t0 = Date.now();
                 var iv = window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke;
                 var poll = function() {
                   var el = document.querySelector('app-root');
                   var len = el && el.innerHTML ? el.innerHTML.length : 0;
                   if (len > 50000) { iv && iv('render_probe', { ms: Date.now() - t0 }); return; }
                   if (Date.now() - t0 > 30000) return;
                   setTimeout(poll, 250);
                 };
                 poll();
               })();"#;
        for _ in 0..45 {
            if RENDER_PROBED.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(400));
            let _ = render_win.eval(poll_js);
            std::thread::sleep(Duration::from_millis(600));
        }
    });
    eprintln!("self-test: scheduled probe on {:?}", window.url());
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(12));
        eprintln!("self-test: evaluating probe");
        if let Err(e) = window.eval("") {
            eprintln!("self-test: eval failed: {e}");
            return;
        }
        let _ = window.eval(
            r#"var report = {
                 title: document.title,
                 href: location.href,
                 readyState: document.readyState,
                 hasInternals: typeof window.__TAURI_INTERNALS__,
                 hasElectronAPI: typeof window.electronAPI,
                 bodyChildren: document.body.children.length,
                 appRootHtmlLength: document.querySelector('app-root')?.innerHTML?.length ?? -1,
                 innerW: window.innerWidth,
                 innerH: window.innerHeight,
                 dpr: window.devicePixelRatio,
                 docW: document.documentElement.clientWidth,
                 docH: document.documentElement.clientHeight,
                 screenW: screen.width,
                 screenH: screen.height,
                 vv: window.visualViewport ? { w: Math.round(window.visualViewport.width), scale: window.visualViewport.scale } : null,
                 modalW: (document.querySelector('app-steam-disclaimer-modal .modal-container') || document.querySelector('.modal-container'))?.offsetWidth ?? null,
                 overlayRect: (document.querySelector('.modal-overlay')?.getBoundingClientRect() ? (() => { var r = document.querySelector('.modal-overlay').getBoundingClientRect(); return { x: Math.round(r.x), y: Math.round(r.y), w: Math.round(r.width), h: Math.round(r.height) }; })() : null),
               };
               var iv = window.__TAURI_INTERNALS__.invoke;
               Promise.resolve()
                 .then(() => iv('get_app_version'))
                 .then(v => report.version = v)
                 .then(() => iv('steam_is_initialized')).then(v => report.steamInit = v)
                 .then(() => iv('get_api_urls')).then(v => report.apiUrls = v)
                 .then(() => iv('get_suspension_state')).then(v => report.suspension = v)
                 .then(() => iv('get_steam_status')).then(v => report.steamStatus = v)
                 .then(() => iv('dzsa_import_detect')).then(v => report.dzsa = v)
                 .then(() => iv('event_reminder_list')).then(v => report.reminders = v)
                 .then(() => iv('get_store_data', { key: 'anonymousId' })).then(v => report.anonId = typeof v === 'string' ? v.slice(0,8) + '...' : v)
                 .then(() => iv('discord_is_connected')).then(v => report.discord = v)
                 .then(() => iv('window_is_maximized')).then(v => report.maximized = v)
                 .then(() => iv('steam_get_user_info')).then(v => report.steamUser = v).catch(e => report.steamUserErr = String(e))
                 .then(() => iv('api_request', { method: 'GET', url: report.apiUrls.apiUrl + '/servers?page=0&size=1', headers: { 'Accept': 'application/json' }, body: null, binary: false }))
                   .then(v => { report.apiProxyStatus = v.status; try { const d = JSON.parse(v.body); report.apiProxyServers = d.content ? d.content.length : (Array.isArray(d) ? d.length : -1); var s = (d.content||d)[0]; if (s) report.firstServer = { ip: s.ipAddress || s.ip, port: s.queryPort || s.port }; } catch(e) { report.apiProxyParse = String(e).slice(0,80); } })
                   .catch(e => report.apiProxyErr = String(e))
                 .then(() => iv('steam_is_running')).then(v => report.steamRunning = v).catch(e => report.steamRunningErr = String(e))
                 .then(() => window.electronAPI.getSteamSubscribedItems())
                   .then(v => { report.subscribed = Array.isArray(v) ? v.length : (v && v.items ? v.items.length : JSON.stringify(v).slice(0,120)); report.subscribedFirst = Array.isArray(v) && v[0] ? { id: v[0].publishedFileId || v[0].id || v[0] } : null; })
                   .catch(e => report.subscribedErr = String(e))
                 .then(() => window.electronAPI.getSteamSubscribedItemsFast())
                   .then(v => report.subscribedFast = Array.isArray(v) ? v.length : JSON.stringify(v).slice(0,120))
                   .catch(e => report.subscribedFastErr = String(e))
                 .then(() => window.electronAPI.getInstalledModsFromDisk())
                   .then(v => { report.diskMods = Array.isArray(v) ? v.length : JSON.stringify(v).slice(0,120); if (Array.isArray(v) && v[0]) report.diskModFirst = JSON.stringify(v[0]).slice(0,160); })
                   .catch(e => report.diskModsErr = String(e))
                 .then(() => {
                    var fid = report.subscribedFirst && report.subscribedFirst.id;
                    if (!fid) { report.itemProbe = 'no-subscribed-item'; return; }
                    return window.electronAPI.getSteamItemInstallInfo(String(fid))
                      .then(v => report.itemInstallInfo = v).catch(e => report.itemInstallErr = String(e))
                      .then(() => window.electronAPI.isModInstalled(String(fid)))
                      .then(v => report.itemInstalled = v).catch(e => report.itemInstalledErr = String(e))
                      .then(() => window.electronAPI.getModUpdateStatus(String(fid), false))
                      .then(v => report.itemUpdate = v).catch(e => report.itemUpdateErr = String(e));
                  })
                 .then(() => window.electronAPI.verifyDayZInstallation()).then(v => report.verifyDayz = v).catch(e => report.verifyDayzErr = String(e))
                 .then(() => window.electronAPI.findDayZEdition('stable')).then(v => report.findDayz = v).catch(e => report.findDayzErr = String(e))
                 .then(() => window.electronAPI.listDayZProfiles()).then(v => report.profiles = Array.isArray(v) ? v.length : v).catch(e => report.profilesErr = String(e))
                 .then(() => {
                    if (!report.firstServer || !report.firstServer.ip) return;
                    return window.electronAPI.pingServerGameDig(String(report.firstServer.ip), Number(report.firstServer.port) || 27016)
                      .then(v => report.gamedig = v).catch(e => report.gamedigErr = String(e));
                  })
                 .then(() => setTimeout(() => {
                    var late = { phase: 'late-recheck' };
                    window.electronAPI.getSteamSubscribedItems()
                      .then(v => { late.subscribed = Array.isArray(v) ? v.length : JSON.stringify(v).slice(0,150); })
                      .catch(e => late.subErr = String(e))
                      .then(() => window.electronAPI.getSteamSubscribedItemsFast())
                      .then(v => { late.subscribedFast = Array.isArray(v) ? v.length : (v && v.items ? v.items.length : JSON.stringify(v).slice(0,150)); })
                      .catch(e => late.fastErr = String(e))
                      .then(() => iv('self_test', { report: JSON.stringify(late) }));
                  }, 15000))
                 .then(() => iv('self_test', { report: JSON.stringify(report) }))
                 .catch(e => iv('self_test', { report: JSON.stringify({ ...report, error: String(e) }) })
                   .catch(() => {}));"#,
        );
    });
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Run a state-bound closure on the blocking pool and report panics as JSON.
///
/// Anything that can block goes through here (or `spawn_state_or`): a sync
/// `#[tauri::command] fn` runs on the main thread, and a Steam call, a spawned
/// process or a disk scan there freezes the whole window until it returns.
async fn spawn_state<F>(app: &AppHandle, f: F) -> Value
where
    F: FnOnce(&AppState) -> Value + Send + 'static,
{
    let app2 = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app2.state::<AppState>();
        f(&state)
    })
    .await
    .unwrap_or_else(|e| json!({ "success": false, "error": e.to_string() }))
}

/// `spawn_state` for commands that answer with a plain value rather than a JSON
/// object: a panicked handler reports `fallback` (an error object would be truthy).
async fn spawn_state_or<T, F>(app: &AppHandle, fallback: T, f: F) -> T
where
    T: Send + 'static,
    F: FnOnce(&AppState) -> T + Send + 'static,
{
    let app2 = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app2.state::<AppState>();
        f(&state)
    })
    .await
    .unwrap_or(fallback)
}

/// Electron's BUILD_ENV (scripts/set-build-env.js): `DZBL_BUILD_ENV=staging`
/// at compile time makes a staging release; a debug build is development.
pub fn build_env() -> &'static str {
    match option_env!("DZBL_BUILD_ENV") {
        Some("staging") => "staging",
        _ if cfg!(debug_assertions) => "development",
        _ => "production",
    }
}

/// Selected at compile time from build_env(): production builds hit prod,
/// staging and dev builds the staging host (environments/environment*.ts).
fn api_url() -> &'static str {
    if build_env() == "production" {
        "https://api.dayzbeanslauncher.com/api"
    } else {
        "https://staging-api.dayzbeanslauncher.com/api"
    }
}

/// GET {apiUrl}/public/promotions/spotlight with a 3 s budget — the Rust twin
/// of Electron's fetchSpotlight: null on 204, non-2xx, timeout or parse error.
fn fetch_spotlight() -> Option<Value> {
    let url = format!(
        "{}/public/promotions/spotlight",
        api_url().trim_end_matches('/')
    );
    let out = std::process::Command::new("curl").no_window()
        .args([
            "-sS",
            "--max-time",
            "3",
            "--compressed",
            "-w",
            "\n%{http_code}",
            &url,
        ])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let (body, status) = text.rsplit_once('\n')?;
    if status.trim() != "200" {
        return None;
    }
    serde_json::from_str::<Value>(body).ok().filter(|v| !v.is_null())
}

/// `dayzbeans://…` from argv (first-instance Linux/deep-link delivery).
fn emit_protocol_args(app: &AppHandle) {
    emit_protocol_args_from(app, std::env::args().skip(1).collect());
}

fn emit_protocol_args_from(app: &AppHandle, args: Vec<String>) {
    for arg in args {
        if let Some(action) = launcher_core::protocol::parse_protocol_url(&arg) {
            let state = app.state::<AppState>();
            handlers::log_to_file(
                &state,
                &format!("Protocol action: {} {}", action.action, action.params.join("/")),
            );
            lifecycle::emit_buffered(app, "protocol-action", serde_json::to_value(&action).unwrap_or(Value::Null));
        }
    }
}

/// One-shot import of the Electron build's files on first run: electron-store
/// kept config.json under its own userData dir — without this every existing
/// user boots Tauri with factory settings (dayzPath, anonymousId, profile
/// name, reminder list, acknowledged workshop versions all reset).
fn migrate_legacy_electron_data(app: &AppHandle, data_dir: &Path) {
    let Ok(config_dir) = app.path().config_dir() else {
        return;
    };
    // Electron's userData: <config>/<package.json "name"> on every desktop OS
    // ("dayz-bean-launcher", checked on a real install). The productName
    // spelling is a fallback for builds that resolved userData after
    // `app.name` was set.
    let Some(legacy) = ["dayz-bean-launcher", "Day(Z) Beans Launcher"]
        .iter()
        .map(|n| config_dir.join(n))
        .find(|d| d.join("config.json").is_file())
    else {
        return;
    };
    for name in ["config.json", snapshot::SNAPSHOT_FILENAME] {
        let dst = data_dir.join(name);
        let src = legacy.join(name);
        if !dst.exists() && src.is_file() {
            match std::fs::copy(&src, &dst) {
                Ok(_) => {
                    // The Electron build may still be running and mid-write:
                    // a torn config.json copy parses as nothing, JsonStore
                    // would read it as empty, and the player's settings
                    // (dayzPath, anonymousId, profile name…) get clobbered
                    // on the first write. Delete the torn copy and let the
                    // next start retry. The snapshot needs no such check —
                    // read_snapshot already deletes a corrupt file. No
                    // cross-process lock: the Electron writer does not take
                    // ours, and the single-instance plugin already rules out
                    // a second Tauri process.
                    let torn = name == "config.json"
                        && std::fs::read_to_string(&dst)
                            .ok()
                            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                            .is_none_or(|v| !v.is_object());
                    if torn {
                        let _ = std::fs::remove_file(&dst);
                        eprintln!("legacy {name} copied torn (Electron mid-write); deleted, retrying next start");
                    } else {
                        eprintln!("migrated legacy Electron {name}");
                    }
                }
                Err(e) => eprintln!("legacy {name} migration failed: {e}"),
            }
        }
    }
}

/// Fill the renderer handoff from the Electron build's own localStorage.
///
/// `renderer-storage-handoff.ts` carries favourites, history, notes, language and
/// filters across by having the Electron build copy them into `config.json`, which
/// the renderer reads back here on first start. That export shipped after v1.6.1,
/// so every player on a released Electron build has no such copy — and `config.json`
/// alone leaves them with the first-launch wizard and no favourites. Chromium's
/// LevelDB is still on disk (electron-builder does not clear %APPDATA% on uninstall),
/// so it is read directly and the renderer's existing import path does the rest.
///
/// Only when the key is absent: a snapshot written by a build that did export it is
/// the better copy, being the one the player left off with. Nothing here is fatal —
/// a player whose old profile cannot be read still gets a launcher that starts.
fn migrate_legacy_renderer_storage(app: &AppHandle, store: &JsonStore, log_path: &Path) {
    import_legacy_renderer_storage(app.path().config_dir().ok().as_deref(), store, log_path);
}

/// Set once the Electron profile has been dealt with, so it is read at most once.
///
/// The handoff key alone cannot say so: the renderer deletes it once applied, and
/// without this every later start read the old profile again and the renderer put
/// back favourites and filters the player had since cleared.
const LEGACY_IMPORTED_KEY: &str = "legacyLocalStorageImported";

/// `migrate_legacy_renderer_storage` with the config dir resolved (tests pass their own).
fn import_legacy_renderer_storage(config_dir: Option<&Path>, store: &JsonStore, log_path: &Path) {
    // Every outcome is logged, the uninteresting ones included: when a player
    // reports losing their favourites across the move, the first question is
    // whether this ran at all, and silence answers nothing.
    let say = |msg: &str| handlers::write_log_line(log_path, &format!("Electron handoff: {msg}"));
    let mark_done = || {
        if let Err(e) = store.set(LEGACY_IMPORTED_KEY, Some(json!(true))) {
            say(&format!("failed to record the import: {e}"));
        }
    };

    if store.get(LEGACY_IMPORTED_KEY).and_then(|v| v.as_bool()) == Some(true) {
        return;
    }
    if store.get(electron_storage::HANDOFF_STORE_KEY).is_some() {
        // Ours from an earlier start, or exported by an Electron build: either
        // way the LevelDB copy is older, and must not come back once applied.
        say("already present, keeping it");
        mark_done();
        return;
    }
    let Some(config_dir) = config_dir else {
        say("no config dir to look in");
        return;
    };
    // Not marked: nothing was attempted, and a later start costs one stat.
    let Some(db) = electron_storage::leveldb_dir(config_dir) else {
        say("no Electron profile found");
        return;
    };
    let entries = electron_storage::read_handoff(&db, &std::env::temp_dir());
    if entries.is_empty() {
        // Marked all the same: the profile is a leftover the Electron build no
        // longer writes, so a read that failed now fails the same way next time.
        say(&format!("nothing readable in {}", db.display()));
        mark_done();
        return;
    }
    let names = entries.keys().cloned().collect::<Vec<_>>().join(", ");
    let value = Value::Object(
        entries
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect(),
    );
    match store.set(electron_storage::HANDOFF_STORE_KEY, Some(value)) {
        Ok(()) => {
            say(&format!("recovered {names}"));
            mark_done();
        }
        // Not marked: what was read never reached the renderer, so try again.
        Err(e) => say(&format!("failed to store what was read: {e}")),
    }
}

/// What the main webview does with a navigation or a new-window request.
#[derive(Debug, PartialEq)]
enum NavPolicy {
    /// The app's own pages, the deep-sleep park on about:blank, embedded players.
    Stay,
    /// A link out (markdown, news, `target="_blank"`): the system browser opens
    /// it and the window stays on the app — it has no title bar to come back with.
    External,
    /// Neither: dropped.
    Block,
}

/// Frames the app embeds itself (trailers, streams; the CSP's frame-src).
/// WebKitGTK asks about iframe navigations as well, WebView2 does not, so on
/// Linux these come through `on_navigation` and must load in place.
fn is_embedded_player(url: &tauri::Url) -> bool {
    match url.host_str() {
        Some("www.youtube-nocookie.com" | "youtube-nocookie.com" | "player.twitch.tv") => true,
        Some("www.youtube.com" | "youtube.com") => url.path().starts_with("/embed/"),
        _ => false,
    }
}

/// Frames those players open inside themselves (ads, cookie rotation). Dropped
/// quietly: on Linux they reach the handler too, and must not become browser tabs.
const PLAYER_SUBFRAME_HOSTS: &[&str] = &[
    "doubleclick.net",
    "googlesyndication.com",
    "googleadservices.com",
    "imasdk.googleapis.com",
    "accounts.google.com",
    "amazon-adsystem.com",
];

/// `dev_url` is the devUrl a debug build serves the app from (None in release).
fn navigation_policy(url: &tauri::Url, dev_url: Option<&tauri::Url>) -> NavPolicy {
    let host = url.host_str().unwrap_or("");
    // tauri://localhost on Linux/macOS, http(s)://tauri.localhost on Windows.
    let own = match url.scheme() {
        "tauri" => host == "localhost",
        "http" | "https" => host == "tauri.localhost",
        "about" => true,
        _ => false,
    } || dev_url.is_some_and(|d| d.origin() == url.origin());
    if own || is_embedded_player(url) {
        NavPolicy::Stay
    } else if PLAYER_SUBFRAME_HOSTS
        .iter()
        .any(|h| host == *h || host.strip_suffix(h).is_some_and(|rest| rest.ends_with('.')))
    {
        NavPolicy::Block
    } else if launcher_core::external_url::is_allowed_external_url(url.as_str()) {
        NavPolicy::External
    } else {
        NavPolicy::Block
    }
}

/// The main window, built here rather than by Tauri from the config (`create:
/// false`) so it can carry navigation handlers; every other property comes from
/// tauri.conf.json unchanged. Without them a plain link in server-owner markdown
/// replaced the whole app (phishing included), and every `target="_blank"` link
/// or `window.open` did nothing — wry swallows new windows nobody handles.
fn build_main_window(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    let config = app
        .config()
        .app
        .windows
        .iter()
        .find(|w| w.label == "main")
        .cloned()
        .ok_or("no \"main\" window in tauri.conf.json")?;
    #[cfg(debug_assertions)]
    let dev_url = app.config().build.dev_url.clone();
    #[cfg(not(debug_assertions))]
    let dev_url: Option<tauri::Url> = None;
    let nav_app = app.clone();
    let popup_app = app.clone();
    tauri::WebviewWindowBuilder::from_config(app, &config)?
        .on_navigation(move |url| match navigation_policy(url, dev_url.as_ref()) {
            NavPolicy::Stay => true,
            NavPolicy::External => {
                let _ = open_allowed_external(&nav_app, url.as_str());
                false
            }
            NavPolicy::Block => false,
        })
        // Never a second webview: links out go to the browser, the rest nowhere.
        .on_new_window(move |url, _features| {
            if navigation_policy(&url, None) == NavPolicy::External {
                let _ = open_allowed_external(&popup_app, url.as_str());
            }
            tauri::webview::NewWindowResponse::Deny
        })
        .build()?;
    Ok(())
}

/// Show + focus the main window, and clear the suspended flag — the same
/// "restore" the Electron tray menu performs.
fn show_main_window(app: &AppHandle) {
    resume_app(app);
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
    *app.state::<FocusState>().hidden_since.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn read_music_muted(state: &AppState) -> bool {
    state
        .store
        .get("settings.musicMuted")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// The tray icon exists. Close/minimize to tray are ignored without it: hiding
/// the window would leave the player no way back short of killing the process.
static TRAY_READY: AtomicBool = AtomicBool::new(false);

fn tray_ready() -> bool {
    TRAY_READY.load(Ordering::SeqCst)
}

/// The tray's "Mute music" item, kept so the tick can follow the setting.
struct TrayMuteItem(CheckMenuItem<tauri::Wry>);

/// Set the tray's mute tick (no-op when the tray failed to build).
fn set_tray_muted(app: &AppHandle, muted: bool) {
    if let Some(item) = app.try_state::<TrayMuteItem>() {
        let _ = item.0.set_checked(muted);
    }
}

/// Tray icon with the same menu the Electron main builds: Show / Mute music /
/// Exit. The mute checkbox mirrors `settings.musicMuted` and pushes
/// `music-mute-changed` to the renderer when flipped from here (source=main).
fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let state = app.state::<AppState>();
    let muted = read_music_muted(&state);
    let show_item = MenuItemBuilder::with_id("tray-show", "Show DayZ Beans Launcher").build(app)?;
    let mute_item = CheckMenuItemBuilder::with_id("tray-mute", "Mute music")
        .checked(muted)
        .build(app)?;
    let quit_item = MenuItemBuilder::with_id("tray-quit", "Exit").build(app)?;
    let menu = MenuBuilder::new(app)
        .item(&show_item)
        .item(&mute_item)
        .separator()
        .item(&quit_item)
        .build()?;

    let mut builder = TrayIconBuilder::with_id("main")
        .menu(&menu)
        .tooltip("DayZ Beans Launcher")
        .show_menu_on_left_click(false);
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } = event
            {
                show_main_window(&tray.app_handle());
            }
        })
        .on_menu_event(|app, event| {
            let state = app.state::<AppState>();
            match event.id().as_ref() {
                "tray-show" => show_main_window(app),
                "tray-quit" => {
                    app.exit(0);
                }
                "tray-mute" => {
                    // Check items auto-toggle their tick; sync the store + renderer.
                    let muted = !read_music_muted(&state);
                    let _ = state
                        .store
                        .set("settings.musicMuted", Some(json!(muted)));
                    set_tray_muted(app, muted);
                    let _ = app.emit("music-mute-changed", muted);
                }
                _ => {}
            }
        })
        .build(app)?;
    app.manage(TrayMuteItem(mute_item));
    TRAY_READY.store(true, Ordering::SeqCst);
    Ok(())
}

/// Electron shows a silent notification the first time the window retreats to
/// the tray on close — keep the hint so users find the icon, once per session.
fn notify_hidden_to_tray(app: &AppHandle) {
    static SHOWN: AtomicBool = AtomicBool::new(false);
    if SHOWN.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = app
        .notification()
        .builder()
        .title("Day(Z) Beans Launcher")
        .body("Application minimized to system tray. Click tray icon to restore.")
        .silent()
        .show();
}

// ---------------------------------------------------------------------------
// App setup: state, steam init thread, tray, suspension, deep sleep, sweeps
// ---------------------------------------------------------------------------

/// Window focus/visibility bookkeeping for the deep-sleep policy.
struct FocusState {
    focused: AtomicBool,
    hidden_since: Mutex<Option<std::time::Instant>>,
    /// Where the webview was before a deep-sleep parked it on about:blank —
    /// the URL to navigate back to on wake (carries ?wake=1).
    wake_url: Mutex<Option<String>>,
    /// Window bounds not yet written to the store (moves/resizes are many).
    bounds_dirty: AtomicBool,
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
/// Say so, rather than vanish, when the WebView2 runtime is missing.
///
/// Tauri draws the whole interface in WebView2. Without it no window can be
/// created, so the process exits before anything the player can read exists —
/// which is what "it just never starts" looks like from their side. Windows 11
/// ships the runtime and an up-to-date Windows 10 has it through Edge, but the
/// debloated images that circulate in this community strip both, and the portable
/// build on GitHub carries no installer to put it back (the NSIS and MSI ones
/// fetch it themselves, see `webviewInstallMode`).
///
/// A plain Win32 message box: the dialog plugin needs a running app, which is the
/// thing that cannot start here.
#[cfg(windows)]
fn webview2_missing() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MB_TOPMOST,
    };

    if tauri::webview_version().is_ok() {
        return false;
    }
    let text: Vec<u16> = "Day(Z) Beans Launcher needs the Microsoft Edge WebView2 runtime, \
         which is not installed on this PC.\n\n\
         Install it from:\n\
         https://developer.microsoft.com/microsoft-edge/webview2/\n\n\
         The installer version of the launcher sets it up for you."
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let caption: Vec<u16> = "Day(Z) Beans Launcher"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: both strings are NUL-terminated UTF-16 and outlive the call, and a
    // null owner window is what MessageBoxW expects when there is no window yet.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            MB_OK | MB_ICONERROR | MB_TOPMOST | MB_SETFOREGROUND,
        );
    }
    true
}

/// Which WebKitGTK workarounds an NVIDIA machine needs.
///
/// On Linux the interface is drawn by WebKitGTK, whose DMABUF renderer asks the
/// driver for buffer formats NVIDIA's proprietary one does not provide. The
/// result is a window that paints nothing — a white or black rectangle, no
/// error — or, on Wayland, an outright crash in the Wayland dispatch. Upstream:
/// tauri-apps/tauri#9394, and <https://v2.tauri.app/develop/debug/linux-graphics/>.
///
/// Disabling the DMABUF renderer costs the fast rendering path, so it is applied
/// only where it is needed: nouveau does not want it, and neither does anything
/// Intel or AMD. On Wayland, NVIDIA's explicit sync is the second half of the
/// same problem and is turned off alongside it.
///
/// Kept free of `cfg` and of any I/O so the choice itself is unit-testable on
/// every platform; the detection and the `set_var` live in the caller.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn linux_graphics_quirks(nvidia: bool, wayland: bool) -> &'static [(&'static str, &'static str)] {
    const DMABUF: (&str, &str) = ("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
    const EXPLICIT_SYNC: (&str, &str) = ("__NV_DISABLE_EXPLICIT_SYNC", "1");
    match (nvidia, wayland) {
        (false, _) => &[],
        (true, false) => &[DMABUF],
        (true, true) => &[DMABUF, EXPLICIT_SYNC],
    }
}

/// Apply [`linux_graphics_quirks`] to this process, before anything draws.
///
/// Must run before the webview exists and while this is still the only thread —
/// WebKitGTK reads these once, at init, and `set_var` is not safe to race.
///
/// A value the player already set is never overwritten: someone who exports
/// `WEBKIT_DISABLE_DMABUF_RENDERER=0` to get the fast path back on a card that
/// copes, or who sets it to 1 on a non-NVIDIA machine that still misbehaves, has
/// made a choice this should not undo.
/// The quirk variables [`apply_linux_graphics_quirks`] set itself (never one the
/// player exported). They are for this webview only: [`scrub_graphics_quirks`]
/// takes them off the commands that start Steam or the game.
static APPLIED_GRAPHICS_QUIRKS: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();

/// Removes the launcher's own WebKitGTK/NVIDIA quirks from a child's environment,
/// so Steam (and DayZ, which inherits Steam's when this call starts it) does not run
/// with `__NV_DISABLE_EXPLICIT_SYNC` or `WEBKIT_DISABLE_DMABUF_RENDERER`.
pub(crate) fn scrub_graphics_quirks(cmd: &mut std::process::Command) {
    for key in APPLIED_GRAPHICS_QUIRKS.get().map(Vec::as_slice).unwrap_or_default() {
        cmd.env_remove(key);
    }
}

#[cfg(target_os = "linux")]
fn apply_linux_graphics_quirks() {
    // The proprietary module, loaded. nouveau registers as `nouveau`, so it does
    // not match -- which is what we want.
    let nvidia = std::path::Path::new("/sys/module/nvidia").exists();
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_SESSION_TYPE")
            .map(|v| v.eq_ignore_ascii_case("wayland"))
            .unwrap_or(false);

    let mut applied = Vec::new();
    for (key, value) in linux_graphics_quirks(nvidia, wayland) {
        if std::env::var_os(key).is_some() {
            eprintln!("linux graphics: {key} already set, leaving it alone");
            continue;
        }
        std::env::set_var(key, value);
        applied.push(*key);
        eprintln!("linux graphics: {key}={value} (NVIDIA detected)");
    }
    let _ = APPLIED_GRAPHICS_QUIRKS.set(applied);
}

pub fn run() {
    // Before the webview, and before any thread spawns.
    #[cfg(target_os = "linux")]
    apply_linux_graphics_quirks();
    #[cfg(windows)]
    if webview2_missing() {
        return;
    }
    #[cfg(debug_assertions)]
    let _ = START_INSTANT.set(std::time::Instant::now());
    // Panics on background threads must not vanish silently — same idea as
    // Electron's logger catching fatal paths into app-debug.log.
    // SteamAppId for libsteam_api, while this is still the only thread.
    steam::set_process_app_id();
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        eprintln!("PANIC: {info}");
        if let Some(path) = LOG_PATH.get() {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(f, "PANIC: {info}");
            }
            // Queued for GlitchTip (lifecycle::upload_pending_crashes).
            let message = info
                .payload()
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| info.payload().downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "panic".into());
            let location = info.location().map(|l| l.to_string()).unwrap_or_default();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            if let Some(dir) = path.parent() {
                let envelope = lifecycle::panic_envelope(
                    &message,
                    &location,
                    &format!("dayz-beans-launcher@{APP_VERSION}"),
                    build_env(),
                    now,
                );
                lifecycle::record_panic(&lifecycle::crash_dir(dir), &envelope, now);
            }
        }
        default_hook(info);
    }));
    #[allow(unused_mut)]
    let mut builder = tauri::Builder::default();
    // e2e: the test's page setup (seeded settings) runs before the app's own
    // scripts on every page — what Playwright's addInitScript did for Electron.
    #[cfg(debug_assertions)]
    if let Some(script) = e2e::hooks().and_then(|h| h.init_script.clone()) {
        builder = builder.plugin(tauri::plugin::Builder::<tauri::Wry>::new("e2e-init").js_init_script(script).build());
    }
    // Parallel e2e instances are separate players on one machine: the
    // single-instance lock (a D-Bus name on Linux) would merge them.
    if !e2e_active() {
        // Second launch → focus the running window and forward deep links.
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            resume_app(app);
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.show();
                let _ = w.unminimize();
                let _ = w.set_focus();
            }
            emit_protocol_args_from(app, argv.into_iter().skip(1).collect());
        }));
    }
    let app = builder
        // Any navigation (splash → app, deep-sleep park, wake reload) leaves
        // no listener behind until the new page subscribes again.
        .on_page_load(|webview, payload| {
            match payload.event() {
                tauri::webview::PageLoadEvent::Started => {
                    webview.app_handle().state::<lifecycle::PendingEvents>().page_unloaded();
                }
                tauri::webview::PageLoadEvent::Finished => lifecycle::note_page_loaded(payload.url().as_str()),
            }
        })
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_store::Builder::new().build())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_os::init())
        .setup(|app| {
            // Register `dayzbeans://` with the OS — the plugin covers packaged
            // installs (desktop file/registry); explicit register() covers dev
            // and AppImage where no installer ran. Failure is non-fatal.
            #[cfg(desktop)]
            {
                use tauri_plugin_deep_link::DeepLinkExt;
                if e2e_active() {
                    // Tests never touch the machine's URL handlers.
                } else if let Err(e) = app.deep_link().register("dayzbeans") {
                    eprintln!("deep-link registration failed: {e}");
                }
                // macOS delivers deep links as Apple Events, not argv — the
                // plugin re-emits them as `deep-link://new-url`. (Windows and
                // Linux come through argv/single-instance instead.)
                let h = app.handle().clone();
                app.listen("deep-link://new-url", move |event| {
                    if let Ok(urls) = serde_json::from_str::<Vec<String>>(event.payload()) {
                        emit_protocol_args_from(&h, urls);
                    }
                });
            }

            #[allow(unused_mut)]
            let mut data_dir = app.path().app_data_dir()?.join("launcher");
            #[cfg(debug_assertions)]
            if let Some(dir) = e2e::hooks().and_then(|h| h.user_data.clone()) {
                data_dir = dir;
            }
            std::fs::create_dir_all(&data_dir)?;
            let documents_dir = app
                .path()
                .document_dir()
                .unwrap_or_else(|_| PathBuf::from("."));
            if !e2e_active() {
                migrate_legacy_electron_data(app.handle(), &data_dir);
            }
            let store_path = data_dir.join("config.json");
            let store = JsonStore::open(&store_path)?;

            let log_path = if e2e_active() {
                data_dir.join("app-debug.log")
            } else {
                app.path()
                    .app_log_dir()
                    .unwrap_or_else(|_| data_dir.clone())
                    .join("app-debug.log")
            };
            let _ = LOG_PATH.set(log_path.clone());

            // After the log path, not before: this is the one migration whose
            // outcome someone will want to check afterwards, and `eprintln!` goes
            // nowhere in a windowed Windows build. Nothing between here and the
            // renderer's import depends on it.
            if !e2e_active() {
                migrate_legacy_renderer_storage(app.handle(), &store, &log_path);
            }
            // set-auto-download/-install persist "autoDownload"/"autoInstall"
            // at the store root; load them back so a stored "off" survives a
            // restart (the atomics used to start true unconditionally, so the
            // persisted setting silently reverted every launch).
            let auto_download = store.get("autoDownload").and_then(|v| v.as_bool()).unwrap_or(true);
            let auto_install = store.get("autoInstall").and_then(|v| v.as_bool()).unwrap_or(true);
            let state = AppState {
                close_to_tray: AtomicBool::new(
                    store.get("closeToTray").and_then(|v| v.as_bool()).unwrap_or(false),
                ),
                minimize_to_tray: AtomicBool::new(
                    store.get("minimizeToTray").and_then(|v| v.as_bool()).unwrap_or(false),
                ),
                store,
                store_path: store_path.clone(),
                data_dir: data_dir.clone(),
                documents_dir,
                api_url: api_url(),
                steam: steam::SteamService::new(data_dir.clone(), app.path().resource_dir().ok()),
                mods: appmods::ModState::default(),
                discovery: queries::DiscoveryState {
                    last_run: Mutex::new(None),
                    lookup_times: Mutex::new(Vec::new()),
                    ping_cache: std::sync::Arc::new(Mutex::new(std::collections::HashMap::new())),
                },
                updates: handlers::UpdateState {
                    last_check: Mutex::new(None),
                    downloaded: Mutex::new(None),
                    downloading: AtomicBool::new(false),
                    progress: Mutex::new(0),
                    auto_download: AtomicBool::new(auto_download),
                    auto_install: AtomicBool::new(auto_install),
                },
                suspension: handlers::Suspension {
                    is_suspended: AtomicBool::new(false),
                    suspended_at: Mutex::new(0),
                    reason: Mutex::new(None),
                },
                steam_phase: Mutex::new("pending"),
                join_active: AtomicBool::new(false),
                log_path: log_path.clone(),
            };
            handlers::log_to_file(
                &state,
                &format!(
                    "Launcher started: v{} platform={} store={}",
                    APP_VERSION,
                    handlers::platform_os(),
                    store_path.display()
                ),
            );
            #[cfg(debug_assertions)]
            if let Some(ms) = e2e::timing().metadata_only_grace_ms {
                state.steam.tracker.set_metadata_only_grace_ms(ms);
            }
            app.manage(state);
            app.manage(discord::DiscordService::new());
            {
                let h = app.handle().clone();
                std::thread::spawn(move || {
                    let state = h.state::<AppState>();
                    h.state::<discord::DiscordService>()
                        .connect_on_startup(|| join::hide_server(&state.store));
                });
            }
            app.manage(FocusState {
                focused: AtomicBool::new(true),
                hidden_since: Mutex::new(None),
                wake_url: Mutex::new(None),
                bounds_dirty: AtomicBool::new(false),
            });
            app.manage(lifecycle::PendingEvents::default());
            app.manage(lifecycle::ReminderOpen::default());
            // After the state its page-load hook and window events read.
            build_main_window(app.handle())?;

            // Steam init off the UI thread — libsteam_api can block for a
            // while when Steam is starting up.
            let app_handle = app.handle().clone();
            std::thread::spawn(move || {
                let handle2 = app_handle.clone();
                let init = tauri::async_runtime::spawn_blocking(move || {
                    let state = handle2.state::<AppState>();
                    state.steam.initialize();
                    state.steam.is_initialized()
                });
                let _ = tauri::async_runtime::block_on(init);
                let state = app_handle.state::<AppState>();
                // Electron sends { ready, phase } with phase
                // 'pending' | 'ready' | 'unavailable'.
                let ready = state.steam.is_initialized();
                handlers::log_to_file(&state, &format!("Steam init: {}", if ready { "ready" } else { "unavailable" }));
                *state.steam_phase.lock().unwrap_or_else(|e| e.into_inner()) =
                    if ready { "ready" } else { "unavailable" };
                let _ = app_handle.emit(
                    "steam-init-status",
                    json!({
                        "ready": ready,
                        "phase": if ready { "ready" } else { "unavailable" },
                    }),
                );
                // Startup housekeeping like the Electron main: orphans, then a
                // prewarm of the mod links, then the first update sweep.
                if let Some(exe) =
                    launcher_core::dayz::find_dayz_executable(&state.store, launcher_core::vdf::Edition::Stable)
                {
                    appmods::cleanup_orphaned_links(&exe);
                    if state.steam.is_initialized() {
                        appmods::prewarm_junctions(&state.steam, &state.mods, &exe);
                    }
                }
                // Last: the longest task and the only networked one. Linux
                // quits two seconds after a join, so a sweep that waits for the
                // 10-minute timer would almost never run there.
                // It reports on `mod-update-sweep` ("Mods Updated"): give the
                // page time to boot and subscribe, as Electron's 3 s delay did.
                lifecycle::wait_for_app_page(Duration::from_secs(60));
                std::thread::sleep(Duration::from_secs(3));
                if state.steam.is_initialized() && state.mods.join_count.load(Ordering::SeqCst) == 0 {
                    let r = appmods::sweep_mod_updates(&app_handle, &state.steam, &state.store, &state.mods);
                    handlers::log_to_file(&state, &format!("Mod update sweep: {r}"));
                    *state.mods.last_sweep.lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
                }
            });

            // Protocol args (dayzbeans://… at launch).
            emit_protocol_args(&app.handle());

            // Re-plan stored reminders.
            {
                let h = app.handle().clone();
                std::thread::spawn(move || {
                    let state = h.state::<AppState>();
                    handlers::reminders_replan_all(&h, &state);
                });
            }

            // Suspension wiring: mirror the Electron minimize/hide policy.
            if let Some(win) = app.get_webview_window("main") {
                let h = app.handle().clone();
                win.on_window_event(move |event| {
                    use tauri::WindowEvent as E;
                    let state = h.state::<AppState>();
                    match event {
                        E::Focused(false) => {
                            h.state::<FocusState>().focused.store(false, Ordering::SeqCst);
                        }
                        E::Focused(true) => {
                            h.state::<FocusState>().focused.store(true, Ordering::SeqCst);
                            *h.state::<FocusState>().hidden_since.lock().unwrap_or_else(|e| e.into_inner()) = None;
                            resume_app(&h);
                            // A reminder fired while the player was away: coming
                            // back is the closest thing to Electron's notification
                            // click that the desktop notification API gives us.
                            if let Some(req) = h.state::<lifecycle::ReminderOpen>().take_recent() {
                                lifecycle::emit_buffered(&h, "event-reminder-open", req);
                            }
                        }
                        E::Moved(_) | E::Resized(_) => {
                            h.state::<FocusState>().bounds_dirty.store(true, Ordering::SeqCst);
                        }
                        E::CloseRequested { api, .. }
                            if state.close_to_tray.load(Ordering::SeqCst) && tray_ready() =>
                        {
                            save_window_bounds(&h);
                            api.prevent_close();
                            if let Some(w) = h.get_webview_window("main") {
                                let _ = w.hide();
                            }
                            *h.state::<FocusState>().hidden_since.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(std::time::Instant::now());
                            suspend_app(&h, "hidden");
                            notify_hidden_to_tray(&h);
                        }
                        E::CloseRequested { .. } => save_window_bounds(&h),
                        _ => {}
                    }
                });
            }

            // Moves and resizes come in bursts: write the bounds at most every 2 s.
            {
                let h = app.handle().clone();
                std::thread::spawn(move || loop {
                    std::thread::sleep(Duration::from_secs(2));
                    if h.state::<FocusState>().bounds_dirty.load(Ordering::SeqCst) {
                        save_window_bounds(&h);
                    }
                });
            }

            // Crash envelopes a previous run (or this one) left behind.
            {
                let h = app.handle().clone();
                std::thread::spawn(move || loop {
                    if e2e_active() {
                        return;
                    }
                    let state = h.state::<AppState>();
                    if let Some(dir) = state.log_path.parent() {
                        let enabled = state
                            .store
                            .get("settings.crashReporting")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(true);
                        lifecycle::upload_pending_crashes(
                            &lifecycle::crash_dir(dir),
                            enabled,
                            build_env() == "production",
                        );
                    }
                    std::thread::sleep(Duration::from_secs(60));
                });
            }

            // Deep-sleep loop: poll every 30 s. (The post-launch Linux quit
            // runs on its own 2 s thread in join::join_server.)
            {
                let h = app.handle().clone();
                std::thread::spawn(move || {
                    let mut game_running_checks = 0u32;
                    let mut last_wall = std::time::SystemTime::now();
                    loop {
                        std::thread::sleep(Duration::from_millis(deepsleep::DEEP_SLEEP_CHECK_MS));
                        let state = h.state::<AppState>();
                        let focus = h.state::<FocusState>();
                        // The monotonic sleep above does not count OS suspend;
                        // the wall clock does. A big gap means the machine slept:
                        // re-plan reminders like Electron's powerMonitor 'resume'.
                        let now_wall = std::time::SystemTime::now();
                        let gap = now_wall.duration_since(last_wall).unwrap_or_default();
                        last_wall = now_wall;
                        if gap > Duration::from_millis(deepsleep::DEEP_SLEEP_CHECK_MS) + Duration::from_secs(60) {
                            handlers::log_to_file(&state, &format!("System resumed after {} s asleep", gap.as_secs()));
                            handlers::reminders_replan_all(&h, &state);
                        }
                        game_running_checks = if launcher_core::platform::is_dayz_running() {
                            game_running_checks.saturating_add(1)
                        } else {
                            0
                        };
                        let hidden_ms = focus
                            .hidden_since
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .map(|t| t.elapsed().as_millis() as u64)
                            .unwrap_or(0);
                        if deepsleep::should_deep_sleep(deepsleep::DeepSleepInputs {
                            focused: focus.focused.load(Ordering::SeqCst),
                            hidden_to_tray: state.suspension.is_suspended.load(Ordering::SeqCst),
                            away_ms: hidden_ms,
                            game_running_checks,
                            join_active: state.join_active.load(Ordering::SeqCst),
                        }) {
                            suspend_app(&h, "deep-sleep");
                        }
                    }
                });
            }

            // The background mod-update sweep on a slow timer — it yields to
            // joins itself (join_count/sweep_wake in ModState), and a sweep a
            // join interrupted starts over once the join is done.
            {
                let h = app.handle().clone();
                std::thread::spawn(move || {
                    let mut last_run = std::time::Instant::now();
                    loop {
                        std::thread::sleep(Duration::from_secs(5));
                        let state = h.state::<AppState>();
                        let resume = state.mods.sweep_yielded.load(Ordering::SeqCst);
                        if !resume && last_run.elapsed() < Duration::from_secs(10 * 60) {
                            continue;
                        }
                        if state.steam.is_initialized()
                            && state.mods.join_count.load(Ordering::SeqCst) == 0
                            && !state.suspension.is_suspended.load(Ordering::SeqCst)
                        {
                            let wake = *state.mods.sweep_wake.lock().unwrap_or_else(|e| e.into_inner());
                            if wake.elapsed().as_millis() as u64 >= appmods::SWEEP_RESUME_DELAY_MS {
                                last_run = std::time::Instant::now();
                                let r = appmods::sweep_mod_updates(&h, &state.steam, &state.store, &state.mods);
                                *state.mods.last_sweep.lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
                            }
                        }
                    }
                });
            }

            // System tray (Electron's tray with Show/Mute/Exit menu).
            if let Err(e) = build_tray(&app.handle()) {
                eprintln!("tray: build failed: {e}");
            }

            // Splash → app handoff, mirroring Electron's loading.html flow: the
            // window starts on loading.html (config `url`), is shown as soon as
            // the splash has painted, an optional promoted-server spotlight is
            // fetched and injected, then the page navigates to the Angular app
            // once the splash's minimum display time has elapsed (5 s, or 6 s
            // when a spotlight booking is live).
            {
                let h = app.handle().clone();
                // Autostart entries (set_auto_start) pass --minimized.
                let start_minimized = std::env::args().any(|a| a == "--minimized")
                    || h
                        .state::<AppState>()
                        .store
                        .get("settings.startMinimized")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                let self_test = std::env::var_os("DZL_SELF_TEST").is_some();
                std::thread::spawn(move || {
                    // The splash is a local page and starts on an opaque veil —
                    // once it has loaded, showing can only ever reveal its intro
                    // fade. Before that the window is bare backgroundColor.
                    lifecycle::wait_for_splash(Duration::from_secs(8));
                    // One frame for the loaded page to reach the screen.
                    std::thread::sleep(Duration::from_millis(50));
                    if let Some(w) = h.get_webview_window("main") {
                        let saved = h.state::<AppState>().store.get(lifecycle::WINDOW_BOUNDS_KEY);
                        lifecycle::restore_window_bounds(&w, saved);
                        if start_minimized {
                            // Shown first: the window starts hidden (config
                            // `visible: false`), and minimizing one never mapped
                            // leaves it with no taskbar entry on Linux.
                            let _ = w.show();
                            let _ = w.minimize();
                        } else {
                            let _ = w.show();
                            let _ = w.set_focus();
                        }
                    }
                    // The splash's countdown starts when the page has loaded, not
                    // when this thread did: on a cold WebKitGTK start that is
                    // seconds later, and counting from here cut the countdown short.
                    let t0 = std::time::Instant::now();

                    // Spotlight booking — extra screen time and the server id is
                    // stashed for Angular to highlight once the app is up.
                    #[allow(unused_mut)]
                    let mut splash_min_ms = 5000u64;
                    #[cfg(debug_assertions)]
                    if let Some(ms) = e2e::timing().splash_ms {
                        splash_min_ms = ms;
                    }
                    // e2e: no spotlight fetch against the real backend.
                    match if e2e_active() { None } else { fetch_spotlight() } {
                        Some(sp)
                            if sp.get("bannerUrl").and_then(Value::as_str).is_some() =>
                        {
                            eprintln!(
                                "spotlight active: {}",
                                sp.get("serverName").and_then(Value::as_str).unwrap_or("?")
                            );
                            let st = h.state::<AppState>();
                            if let Some(id) = sp.get("serverId").cloned() {
                                let _ = st.store.set("lastSpotlightServerId", Some(id));
                            }
                            let _ = st.store.set("spotlightJoinRequested", None);
                            if let Some(w) = h.get_webview_window("main") {
                                let arg = serde_json::to_string(&sp).unwrap_or_default();
                                let _ = w.eval(&format!(
                                    "window.activateSpotlight && window.activateSpotlight({arg})"
                                ));
                            }
                            // Its 6 s countdown starts now, after the fetch.
                            let since_show = t0.elapsed().as_millis() as u64;
                            splash_min_ms = splash_min_ms.max(since_show + 6000);
                        }
                        _ => {
                            let st = h.state::<AppState>();
                            let _ = st.store.set("lastSpotlightServerId", None);
                            let _ = st.store.set("spotlightJoinRequested", None);
                        }
                    }
                    // Self-test runs measure time-to-render; keep the splash
                    // (it is part of startup) but do not pad it further.
                    let _ = self_test;

                    let elapsed = t0.elapsed().as_millis() as u64;
                    if elapsed < splash_min_ms {
                        std::thread::sleep(Duration::from_millis(splash_min_ms - elapsed));
                    }
                    if let Some(w) = h.get_webview_window("main") {
                        // fadeOutIntro returns the wait time; it is always 750ms.
                        let _ = w.eval("window.fadeOutIntro ? window.fadeOutIntro() : 0");
                    }
                    std::thread::sleep(Duration::from_millis(750));
                    // A native navigation, not `location.href` through eval: an eval
                    // sent before the splash has finished loading is dropped, and
                    // the window would stay on the splash for good.
                    if let Some(w) = h.get_webview_window("main") {
                        match w.url().and_then(|u| u.join("index.html").map_err(|e| tauri::Error::Anyhow(e.into()))) {
                            Ok(index) => {
                                let _ = w.navigate(index);
                            }
                            Err(_) => {
                                let _ = w.eval("window.location.href = 'index.html'");
                            }
                        }
                    }
                    // Electron: did-finish-load + 1 s bootstrap + 600 ms fade.
                    std::thread::sleep(Duration::from_millis(1600));
                    let _ = h.emit("app-ready", ());
                });
            }

            // Minimize-to-tray: Tauri has no minimize event, poll instead.
            {
                let h = app.handle().clone();
                std::thread::spawn(move || loop {
                    std::thread::sleep(Duration::from_millis(500));
                    let state = h.state::<AppState>();
                    if !state.minimize_to_tray.load(Ordering::SeqCst) || !tray_ready() {
                        continue;
                    }
                    if let Some(w) = h.get_webview_window("main") {
                        if w.is_minimized().unwrap_or(false) && w.is_visible().unwrap_or(false) {
                            let _ = w.hide();
                            *h.state::<FocusState>()
                                .hidden_since
                                .lock()
                                .unwrap_or_else(|e| e.into_inner()) =
                                Some(std::time::Instant::now());
                        }
                    }
                });
            }

            // Startup update check — Electron's checkForUpdatesOnStartup:
            // packaged only, 3 s delay, then auto-download when enabled.
            {
                let h = app.handle().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(3));
                    let state = h.state::<AppState>();
                    // Same key + default Electron used (main.ts):
                    // store.get('checkForUpdatesOnStartup', true).
                    let enabled = state
                        .store
                        .get("settings.checkForUpdatesOnStartup")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true);
                    if !enabled || cfg!(debug_assertions) {
                        return;
                    }
                    let result = handlers::check_for_updates(&h, &state);
                    let available = result
                        .get("updateAvailable")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if available && state.updates.auto_download.load(Ordering::SeqCst) {
                        handlers::download_and_install_update(&h, &state, Some(result));
                    }
                });
            }

            #[cfg(debug_assertions)]
            schedule_self_test(&app.handle());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            window_minimize,
            window_maximize,
            window_close,
            window_is_maximized,
            window_toggle_fullscreen,
            window_is_fullscreen,
            force_quit,
            restart_app,
            get_store_data,
            clear_renderer_handoff,
            set_store_data,
            delete_store_data,
            save_settings,
            get_anonymous_id,
            get_app_version,
            get_api_urls,
            snapshot_write,
            snapshot_read,
            snapshot_clear,
            snapshot_stat,
            dzsa_import_detect,
            dzsa_import_read,
            open_external,
            open_log_folder,
            open_mod_folder,
            show_open_dialog,
            show_notification,
            is_dayz_running,
            kill_dayz_processes,
            join_server,
            cancel_join_process,
            steam_is_initialized,
            steam_ensure_initialized,
            steam_is_running,
            steam_detect_installation,
            steam_get_diagnostics,
            steam_get_user_info,
            steam_get_friends_playing,
            steam_get_friend_avatar,
            steam_get_subscribed_items,
            steam_get_subscribed_items_fast,
            steam_subscribe_item,
            steam_unsubscribe_item,
            steam_get_item_download_info,
            steam_get_item_install_info,
            steam_get_workshop_item_details,
            steam_get_workshop_items_batch,
            is_mod_installed,
            is_mod_installed_on_disk,
            get_installed_mods_from_disk,
            steam_force_download,
            steam_get_mod_update_status,
            steam_get_mod_update_statuses,
            steam_get_mod_sizes,
            mods_sweep_updates,
            verify_dayz_installation,
            find_dayz_edition,
            get_dayz_game_version,
            verify_dayz_path,
            list_dayz_profiles,
            clone_dayz_profile,
            check_dayz_profile_drift,
            resolve_profiles_folder,
            open_profiles_folder,
            ping_server,
            ping_server_gamedig,
            ping_servers_gamedig,
            get_server_info_gamedig,
            discover_local_servers,
            query_dayz_server,
            clear_ping_cache,
            api_request,
            get_spotlight_server_id,
            spotlight_join_requested,
            get_steam_status,
            discord_update_presence,
            discord_set_browsing,
            discord_set_viewing_server,
            discord_set_connecting,
            discord_set_downloading,
            discord_set_playing,
            discord_set_managing_mods,
            discord_clear_presence,
            discord_is_connected,
            event_reminder_list,
            event_reminder_set,
            event_reminder_remove,
            event_reminder_reconcile,
            check_for_updates,
            download_and_install_update,
            download_update,
            install_update,
            show_update_dialog,
            set_auto_download,
            set_auto_install,
            get_download_status,
            set_close_to_tray,
            set_minimize_to_tray,
            set_auto_start,
            get_auto_start,
            start_minimized,
            get_suspension_state,
            take_pending_events,
            #[cfg(debug_assertions)]
            self_test,
            #[cfg(debug_assertions)]
            render_probe,
            #[cfg(debug_assertions)]
            style_diag,
        ])
        .build(tauri::generate_context!())
        .expect("error while building DayZ Beans Launcher");
    app.run(|app, event| {
        if let RunEvent::Exit = event {
            save_window_bounds(app);
            if let Some(state) = app.try_state::<AppState>() {
                state.steam.shutdown();
            }
        }
    });
}

/// Write the window's bounds to the store (Electron's saveWindowBounds).
fn save_window_bounds(app: &AppHandle) {
    let (Some(state), Some(w)) = (app.try_state::<AppState>(), app.get_webview_window("main")) else {
        return;
    };
    let previous = state.store.get(lifecycle::WINDOW_BOUNDS_KEY);
    if let Some(b) = lifecycle::current_window_bounds(&w, previous) {
        let _ = state.store.set(lifecycle::WINDOW_BOUNDS_KEY, Some(b.to_json()));
    }
    if let Some(focus) = app.try_state::<FocusState>() {
        focus.bounds_dirty.store(false, Ordering::SeqCst);
    }
}

fn set_suspended(app: &AppHandle, suspended: bool, reason: Option<&str>) {
    let state = app.state::<AppState>();
    state.suspension.is_suspended.store(suspended, Ordering::SeqCst);
    *state.suspension.reason.lock().unwrap_or_else(|e| e.into_inner()) =
        reason.map(String::from);
    *state.suspension.suspended_at.lock().unwrap_or_else(|e| e.into_inner()) = if suspended {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    } else {
        0
    };
}

/// Suspend the renderer the way Electron did: flag it, emit
/// `app-suspended {reason}`, and for a real deep-sleep park the webview on
/// about:blank (the renderer's RAM is the actual savings). The current URL is
/// stashed first so `resume_app` can reload it flagged `?wake=1`.
fn suspend_app(app: &AppHandle, reason: &str) {
    let state = app.state::<AppState>();
    let was = state.suspension.is_suspended.swap(true, Ordering::SeqCst);
    if !was {
        set_suspended(app, true, Some(reason));
        handlers::log_to_file(&state, &format!("App suspended ({reason})"));
        let _ = app.emit("app-suspended", json!({ "reason": reason }));
    }
    if reason == "deep-sleep" {
        let focus = app.state::<FocusState>();
        let mut wake = focus.wake_url.lock().unwrap_or_else(|e| e.into_inner());
        if wake.is_none() {
            if let Some(w) = app.get_webview_window("main") {
                if let Ok(current) = w.url() {
                    let cur = current.to_string();
                    let base = cur.split('#').next().unwrap_or(cur.as_str());
                    *wake = Some(deepsleep::wake_url(base, &cur));
                    let _ = w.navigate(tauri::Url::parse("about:blank").unwrap());
                }
            }
        }
    }
}

/// Resume from a suspend — emit `app-resumed {suspendedDuration}` and reload
/// the stashed URL when the webview was parked on about:blank.
fn resume_app(app: &AppHandle) {
    let state = app.state::<AppState>();
    if !state.suspension.is_suspended.swap(false, Ordering::SeqCst) {
        return;
    }
    let suspended_at = *state.suspension.suspended_at.lock().unwrap_or_else(|e| e.into_inner());
    *state.suspension.reason.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *state.suspension.suspended_at.lock().unwrap_or_else(|e| e.into_inner()) = 0;
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let duration = now_ms.saturating_sub(suspended_at);
    handlers::log_to_file(&state, &format!("App resumed after {duration} ms"));
    // Seconds, like Electron's app-suspension.ts — the renderer reloads the
    // server list when `suspendedDuration > 300`.
    let duration_secs = duration / 1000;

    let focus = app.state::<FocusState>();
    let wake = focus.wake_url.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let (Some(w), Some(url)) = (app.get_webview_window("main"), wake) {
        if let Ok(parsed) = tauri::Url::parse(&url) {
            let _ = w.navigate(parsed);
        }
    }
    let _ = app.emit("app-resumed", json!({ "suspendedDuration": duration_secs }));
}

#[cfg(test)]
mod linux_graphics_tests {
    use super::linux_graphics_quirks;

    fn keys(nvidia: bool, wayland: bool) -> Vec<&'static str> {
        linux_graphics_quirks(nvidia, wayland)
            .iter()
            .map(|(k, _)| *k)
            .collect()
    }

    /// The expensive case. Disabling the DMABUF renderer gives up the fast path,
    /// so an Intel or AMD player must not pay for a bug they do not have.
    #[test]
    fn non_nvidia_machines_are_left_untouched() {
        assert!(keys(false, false).is_empty());
        assert!(keys(false, true).is_empty());
    }

    /// X11 on NVIDIA: the blank window. Explicit sync is Wayland-only and must
    /// not be set here.
    #[test]
    fn nvidia_on_x11_disables_only_the_dmabuf_renderer() {
        assert_eq!(keys(true, false), ["WEBKIT_DISABLE_DMABUF_RENDERER"]);
    }

    /// Wayland on NVIDIA: the blank window plus the Error 71 dispatch crash.
    #[test]
    fn nvidia_on_wayland_also_disables_explicit_sync() {
        assert_eq!(
            keys(true, true),
            ["WEBKIT_DISABLE_DMABUF_RENDERER", "__NV_DISABLE_EXPLICIT_SYNC"]
        );
    }

    /// WebKitGTK and the driver read these as "1"; a typo'd or empty value would
    /// silently leave the bug in place.
    #[test]
    fn every_quirk_is_enabled_not_merely_present() {
        for (key, value) in linux_graphics_quirks(true, true) {
            assert_eq!(*value, "1", "{key} should be set to 1");
        }
    }
}

#[cfg(all(test, windows))]
mod webview_preflight_tests {
    /// The guard must never fire on a PC that has the runtime: a false positive
    /// here stops the launcher for everyone rather than for the few it is meant
    /// to help. Any machine that can build this has WebView2, so the assertion
    /// holds wherever the suite runs on Windows.
    #[test]
    fn the_runtime_is_detected_where_it_exists() {
        let version = tauri::webview_version();
        assert!(
            version.is_ok(),
            "webview_version() failed on a machine that has WebView2: {version:?}"
        );
        eprintln!("WebView2 {}", version.unwrap());
    }
}

#[cfg(test)]
mod navigation_tests {
    use super::{navigation_policy, NavPolicy};

    fn policy(url: &str) -> NavPolicy {
        navigation_policy(&tauri::Url::parse(url).unwrap(), None)
    }

    #[test]
    fn the_app_and_its_players_stay_in_the_window() {
        assert_eq!(policy("tauri://localhost/index.html"), NavPolicy::Stay);
        assert_eq!(policy("http://tauri.localhost/index.html?wake=1"), NavPolicy::Stay);
        assert_eq!(policy("https://tauri.localhost/loading.html"), NavPolicy::Stay);
        assert_eq!(policy("about:blank"), NavPolicy::Stay);
        assert_eq!(policy("https://www.youtube-nocookie.com/embed/abc"), NavPolicy::Stay);
        assert_eq!(policy("https://www.youtube.com/embed/abc"), NavPolicy::Stay);
        assert_eq!(policy("https://player.twitch.tv/?channel=x"), NavPolicy::Stay);
    }

    #[test]
    fn links_out_go_to_the_browser() {
        assert_eq!(policy("https://discord.gg/abc"), NavPolicy::External);
        assert_eq!(policy("https://www.youtube.com/watch?v=abc"), NavPolicy::External);
        assert_eq!(policy("http://example.com/"), NavPolicy::External);
        // Look-alikes of the app origin are someone else's site.
        assert_eq!(policy("https://tauri.localhost.evil.com/"), NavPolicy::External);
        assert_eq!(policy("http://localhost/"), NavPolicy::External);
    }

    #[test]
    fn the_rest_is_dropped() {
        assert_eq!(policy("https://googleads.g.doubleclick.net/pagead/x"), NavPolicy::Block);
        assert_eq!(policy("https://imasdk.googleapis.com/js/core/bridge.html"), NavPolicy::Block);
        assert_eq!(policy("file:///etc/passwd"), NavPolicy::Block);
        assert_eq!(policy("data:text/html,hi"), NavPolicy::Block);
        // A suffix match is a label match, not a substring one.
        assert_eq!(policy("https://notdoubleclick.net/"), NavPolicy::External);
    }

    #[test]
    fn the_dev_server_is_the_app_in_debug() {
        let dev = tauri::Url::parse("http://127.0.0.1:4210").unwrap();
        let url = tauri::Url::parse("http://127.0.0.1:4210/index.html").unwrap();
        assert_eq!(navigation_policy(&url, Some(&dev)), NavPolicy::Stay);
        let other = tauri::Url::parse("http://127.0.0.1:9999/").unwrap();
        assert_eq!(navigation_policy(&other, Some(&dev)), NavPolicy::External);
    }
}

#[cfg(test)]
mod legacy_storage_tests {
    use super::{electron_storage, import_legacy_renderer_storage, LEGACY_IMPORTED_KEY};
    use launcher_core::store::JsonStore;
    use serde_json::json;
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dzbl-legacy-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// An Electron profile whose LevelDB cannot be read (a CURRENT file only).
    fn unreadable_profile(config: &std::path::Path) {
        let db = config.join("dayz-bean-launcher").join("Local Storage").join("leveldb");
        std::fs::create_dir_all(&db).unwrap();
        std::fs::write(db.join("CURRENT"), "MANIFEST-000001\n").unwrap();
    }

    #[test]
    fn a_found_profile_is_read_once() {
        let dir = scratch("once");
        let store = JsonStore::open(dir.join("config.json")).unwrap();
        let config = dir.join("config");
        unreadable_profile(&config);
        import_legacy_renderer_storage(Some(&config), &store, &dir.join("log"));
        assert_eq!(store.get(LEGACY_IMPORTED_KEY), Some(json!(true)));
    }

    #[test]
    fn no_profile_leaves_it_unmarked() {
        let dir = scratch("none");
        let store = JsonStore::open(dir.join("config.json")).unwrap();
        import_legacy_renderer_storage(Some(&dir.join("config")), &store, &dir.join("log"));
        assert_eq!(store.get(LEGACY_IMPORTED_KEY), None);
    }

    #[test]
    fn an_applied_handoff_does_not_come_back() {
        let dir = scratch("handoff");
        let store = JsonStore::open(dir.join("config.json")).unwrap();
        let config = dir.join("config");
        unreadable_profile(&config);
        // Exported by an Electron build: kept, and the profile never read after it.
        store
            .set(electron_storage::HANDOFF_STORE_KEY, Some(json!({ "k": "v" })))
            .unwrap();
        import_legacy_renderer_storage(Some(&config), &store, &dir.join("log"));
        assert_eq!(store.get(electron_storage::HANDOFF_STORE_KEY), Some(json!({ "k": "v" })));
        assert_eq!(store.get(LEGACY_IMPORTED_KEY), Some(json!(true)));

        // The renderer applies and clears it; the next start leaves it cleared.
        store.set(electron_storage::HANDOFF_STORE_KEY, None).unwrap();
        import_legacy_renderer_storage(Some(&config), &store, &dir.join("log"));
        assert_eq!(store.get(electron_storage::HANDOFF_STORE_KEY), None);
    }
}
