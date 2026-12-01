//! Port of `src/electron/mod-management.ts`: the download/verify wait loop,
//! link creation (Linux @id symlinks, Windows !dzbl junctions), the pre-launch
//! gate, orphan cleanup, pre-warming and the background update sweep.
//!
//! Long-running pieces emit the same renderer events as the Electron version:
//! `mod-download-status`, `mod-download-progress`, `mod-update-sweep`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tauri::{AppHandle, Emitter};

use launcher_core::mods::{self, item_state};
use launcher_core::platform;
use launcher_core::vdf;

use crate::steam::SteamService;

/// How long we wait for one mod before giving up.
const MOD_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// The join's download wait; the e2e harness shortens it (DZBL_TIMING).
fn mod_download_timeout() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = crate::e2e::timing().mod_download_timeout_ms {
        return Duration::from_millis(ms);
    }
    MOD_DOWNLOAD_TIMEOUT
}

/// Poll interval of the update sweep's download wait.
fn sweep_poll() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = crate::e2e::timing().sweep_poll_ms {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(5)
}
/// Poll cadence of the freshness wait.
const TICK: Duration = Duration::from_secs(1);
/// Workshop query every Nth tick — a network round trip shouldn't run each tick.
const REVALIDATE_EVERY: u32 = 5;
/// Pause between the last join ending and the sweep restarting.
pub const SWEEP_RESUME_DELAY_MS: u64 = 5000;

// ---------------------------------------------------------------------------
// Shared mod-join state
// ---------------------------------------------------------------------------

pub struct ModState {
    /// The user-facing cancel flag (`cancel-join-process`).
    pub cancelled: AtomicBool,
    /// Join phases holding the download queue (the sweep defers to them).
    pub join_count: AtomicU32,
    /// Sweep guards.
    pub sweep_running: AtomicBool,
    pub prewarm_running: AtomicBool,
    /// Junction cache: link path -> (target, validated-at).
    pub junction_cache: Mutex<HashMap<String, (String, u64)>>,
    /// Download sessions tracked by launcher-core.
    pub sessions: mods::DownloadSessions,
    /// Latest sweep result for diagnostics.
    pub last_sweep: Mutex<Option<Value>>,
    /// localServerKey -> registry entry (a server on this PC's local folders).
    /// A key only ever hands folders to a join of that same server.
    pub local_server_keys: Mutex<HashMap<String, LocalServerEntry>>,
    /// When the sweep last saw a join end — it waits SWEEP_RESUME_DELAY_MS past it.
    pub sweep_wake: Mutex<Instant>,
    /// A join interrupted the last sweep: run it again once no join holds the
    /// queue (Electron's runWhenNoJoinActive in sweepModUpdates' finally).
    pub sweep_yielded: AtomicBool,
}

/// What the discovery registry stores per key — mirrors `RegistryEntry`.
#[derive(Debug, Clone)]
pub struct LocalServerEntry {
    pub pid: u32,
    pub game_port: u16,
    pub folders: Vec<LocalModFolder>,
    pub seen_at: u64,
}

/// `resolveLocalServerMods` — key names this machine's server on `port` (the
/// game port); any of this host's addresses count as "this machine".
pub fn resolve_local_server_mods(
    state: &ModState,
    key: &str,
    ip: &str,
    port: u16,
) -> Result<Vec<LocalModFolder>, String> {
    let gone = "The local server is no longer known. Refresh Direct Connect and try again.";
    let folders = {
        let map = state.local_server_keys.lock().unwrap_or_else(|e| e.into_inner());
        match map.get(key) {
            Some(e) if e.game_port == port && crate::queries::is_this_machine(ip) => {
                e.folders.clone()
            }
            _ => return Err(gone.into()),
        }
    };
    // Re-check on disk: a vanished folder fails the join with a readable error.
    for f in &folders {
        if !f.path.is_dir() {
            return Err(format!(
                "The server's mod folder \"{}\" is gone. Refresh Direct Connect and try again.",
                f.link_name
            ));
        }
    }
    Ok(folders)
}

#[derive(Debug, Clone)]
pub struct LocalModFolder {
    /// Human-readable label shown in Direct Connect ("unpublished mods").
    pub label: String,
    pub link_name: String,
    pub path: PathBuf,
}

impl Default for ModState {
    fn default() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            join_count: AtomicU32::new(0),
            sweep_running: AtomicBool::new(false),
            prewarm_running: AtomicBool::new(false),
            junction_cache: Mutex::new(HashMap::new()),
            sessions: mods::DownloadSessions::new(),
            last_sweep: Mutex::new(None),
            local_server_keys: Mutex::new(HashMap::new()),
            sweep_wake: Mutex::new(Instant::now()),
            sweep_yielded: AtomicBool::new(false),
        }
    }
}

const JUNCTION_CACHE_TTL_MS: u64 = 5 * 60 * 1000;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// A path in the form Windows itself would compare: either separator, any
/// case. Steam's `GetItemInstallInfo` hands back forward slashes (the same
/// reason `read_windows_steam_registry` and `vdf::dayz_folders_under` convert
/// them), while a junction's target comes back from `read_link` with
/// backslashes and the installed casing. Comparing those two verbatim never
/// matched, so `create_link` judged every correct link wrong and tore it down
/// to rebuild it on every pass — which is what left a join's gate checking
/// links that were briefly gone. Electron resolved separators through
/// `path.resolve`, so only this port was affected; Linux has one separator and
/// a case-sensitive filesystem, so it is left exactly as it was.
fn normalize_path(p: &Path) -> String {
    let s = platform::strip_verbatim_prefix(&p.to_string_lossy());
    let s = s.trim_end_matches(['/', '\\']).to_string();
    if platform::is_windows() {
        return s.replace('/', "\\").to_lowercase();
    }
    s
}

// ---------------------------------------------------------------------------
// Freshness verdict — the getModUpdateStatus port
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ModStatus {
    pub success: bool,
    pub workshop_id: String,
    pub item_state: u32,
    pub is_installed: bool,
    pub needs_update: bool,
    pub is_downloading: bool,
    pub is_up_to_date: bool,
    pub folder: Option<String>,
    pub local_timestamp: u64,
    pub workshop_timestamp: u64,
    pub acknowledged_timestamp: u64,
    pub reason: &'static str,
    pub error: Option<String>,
}

impl ModStatus {
    fn unavailable(workshop_id: &str, error: &str) -> Self {
        Self {
            success: false,
            workshop_id: workshop_id.to_string(),
            item_state: 0,
            is_installed: false,
            needs_update: false,
            is_downloading: false,
            is_up_to_date: false,
            folder: None,
            local_timestamp: 0,
            workshop_timestamp: 0,
            acknowledged_timestamp: 0,
            reason: "steam-unavailable",
            error: Some(error.to_string()),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "success": self.success,
            "workshopId": self.workshop_id,
            "itemState": self.item_state,
            "isInstalled": self.is_installed,
            "needsUpdate": self.needs_update,
            "isDownloading": self.is_downloading,
            "isUpToDate": self.is_up_to_date,
            "folder": self.folder,
            "localTimestamp": self.local_timestamp,
            "workshopTimestamp": self.workshop_timestamp,
            "acknowledgedTimestamp": self.acknowledged_timestamp,
            "reason": self.reason,
        });
        if let Some(e) = &self.error {
            v["error"] = json!(e);
        }
        v
    }
}

/// `getModUpdateStatus` — flags + timestamps folded the same way as the
/// Electron original (see mods.rs::assess_freshness for the shared verdict).
pub fn mod_update_status(
    service: &SteamService,
    store: &launcher_core::store::JsonStore,
    workshop_id: &str,
    query_workshop: bool,
    workshop_item: Option<&launcher_core::workshop::WorkshopItemSummary>,
) -> ModStatus {
    let id: u64 = match workshop_id.parse() {
        Ok(v) => v,
        Err(_) => return ModStatus::unavailable(workshop_id, "invalid workshop id"),
    };
    let Some((state, install)) = service.with_client(|c| (c.item_state(id), c.install_info(id))) else {
        return ModStatus::unavailable(workshop_id, "Steam not initialized");
    };

    let is_downloading =
        state & (item_state::DOWNLOADING | item_state::DOWNLOAD_PENDING) != 0;
    let state_installed = state & item_state::INSTALLED != 0;

    let mut folder = None;
    let mut local_ts = 0u64;
    if state_installed {
        if let Some((_size, dir, ts)) = install {
            if !dir.is_empty() {
                folder = Some(dir);
                local_ts = ts as u64;
            }
        }
    }
    let folder_exists = folder.as_ref().map(|f| Path::new(f).exists()).unwrap_or(false);
    let is_installed = state_installed && folder_exists;

    if !is_installed {
        return ModStatus {
            success: true,
            workshop_id: workshop_id.to_string(),
            item_state: state,
            is_installed: false,
            needs_update: false,
            is_downloading,
            is_up_to_date: false,
            folder,
            local_timestamp: local_ts,
            workshop_timestamp: 0,
            acknowledged_timestamp: 0,
            reason: if state_installed { "folder-missing" } else { "not-installed" },
            error: None,
        };
    }

    let mut needs_update = state & item_state::NEEDS_UPDATE != 0;
    let mut reason: &'static str = if needs_update { "steam-flag" } else { "up-to-date" };
    let mut workshop_ts = 0u64;

    // Metadata-only edit detection via the tracker.
    let metadata_only = service.tracker.observe_state(
        workshop_id,
        launcher_core::tracker::ObservedState {
            is_installed,
            is_downloading,
            needs_update_flag: needs_update,
        },
        now_ms(),
    );
    if metadata_only {
        let edit = service.tracker.last_workshop_timestamp(workshop_id);
        service.tracker.acknowledge_timestamp(workshop_id, edit, store);
        reason = "metadata-only";
    }
    let mut acknowledged = service.tracker.acknowledged_timestamp(workshop_id, store);

    if !needs_update && query_workshop {
        // One UGC query per item — or reuse the batched answer.
        let details = match workshop_item {
            Some(s) => Some(launcher_core::workshop::WorkshopItemSummary {
                title: s.title.clone(),
                time_updated: s.time_updated,
            }),
            None => service
                .with_client(|c| {
                    c.get_item(id, Duration::from_secs(30))
                        .ok()
                        .flatten()
                        .map(|v| launcher_core::workshop::WorkshopItemSummary {
                            title: v.get("title").and_then(Value::as_str).unwrap_or("").to_string(),
                            time_updated: v.get("timeUpdated").and_then(Value::as_u64).unwrap_or(0),
                        })
                })
                .flatten(),
        };
        if let Some(d) = details {
            workshop_ts = d.time_updated;
            service.tracker.note_workshop_timestamp(workshop_id, workshop_ts);
            if metadata_only && workshop_ts > acknowledged {
                service.tracker.acknowledge_timestamp(workshop_id, workshop_ts, store);
                acknowledged = workshop_ts;
            }
            let installed_version = local_ts.max(acknowledged);
            if workshop_ts > 0 && local_ts > 0 && workshop_ts > installed_version {
                needs_update = true;
                reason = "timestamp";
            }
        }
    }

    if !needs_update && is_downloading {
        reason = "downloading";
    }

    ModStatus {
        success: true,
        workshop_id: workshop_id.to_string(),
        item_state: state,
        is_installed,
        needs_update,
        is_downloading,
        is_up_to_date: !needs_update && !is_downloading,
        folder,
        local_timestamp: local_ts,
        workshop_timestamp: workshop_ts,
        acknowledged_timestamp: acknowledged,
        reason,
        error: None,
    }
}

/// `getModUpdateStatuses` — batched workshop query, per-item verdicts.
/// `query_workshop: false` judges on Steam's local flags alone (the pre-launch
/// gate: no network round-trip between "ready" and the game starting).
pub fn mod_update_statuses(
    service: &SteamService,
    store: &launcher_core::store::JsonStore,
    workshop_ids: &[String],
    query_workshop: bool,
) -> Vec<ModStatus> {
    if !query_workshop {
        return workshop_ids
            .iter()
            .map(|id| mod_update_status(service, store, id, false, None))
            .collect();
    }
    let items = service.with_client(|c| {
        launcher_core::workshop::query_workshop_items(
            |page: &[u64]| {
                c.get_items(page, Duration::from_secs(30)).map(|items| {
                    items
                        .into_iter()
                        .map(|opt| {
                            opt.map(|v| {
                                (
                                    v.get("publishedFileId")
                                        .and_then(Value::as_str)
                                        .and_then(|s| s.parse::<u64>().ok())
                                        .unwrap_or(0),
                                    v.get("title").and_then(Value::as_str).unwrap_or("").to_string(),
                                    v.get("timeUpdated").and_then(Value::as_u64).unwrap_or(0),
                                )
                            })
                        })
                        .collect::<Vec<_>>()
                })
            },
            workshop_ids,
        )
    });
    let items = items.unwrap_or_default();

    workshop_ids
        .iter()
        .map(|id| mod_update_status(service, store, id, true, items.get(id)))
        .collect()
}

// ---------------------------------------------------------------------------
// The download wait loop
// ---------------------------------------------------------------------------

/// What "finished" means for one mod we wait on.
#[derive(Debug, Clone, Copy)]
struct FreshnessTarget {
    /// Workshop version to reach, or 0 when flags alone are decisive.
    required_ts: u64,
    /// Install timestamp before the download — anything newer counts.
    initial_local_ts: u64,
}

fn freshness_target_for(status: &ModStatus) -> FreshnessTarget {
    FreshnessTarget {
        required_ts: if status.reason == "timestamp" { status.workshop_timestamp } else { 0 },
        initial_local_ts: status.local_timestamp,
    }
}

fn is_freshness_settled(candidate: &ModStatus, target: FreshnessTarget) -> bool {
    if !candidate.is_up_to_date {
        return false;
    }
    if target.required_ts == 0 {
        return true;
    }
    if candidate.local_timestamp.max(candidate.acknowledged_timestamp) >= target.required_ts {
        return true;
    }
    candidate.local_timestamp > target.initial_local_ts
}

/// Wait until the mod is installed AND current. Ports `waitForModUpToDate`.
fn wait_for_mod_up_to_date(
    app: &AppHandle,
    service: &SteamService,
    store: &launcher_core::store::JsonStore,
    state: &ModState,
    workshop_id: u64,
    name: &str,
    initial: ModStatus,
) -> Result<ModStatus, String> {
    let started = Instant::now();
    let target = freshness_target_for(&initial);
    let mut tick: u32 = 0;
    let mut status = initial;

    while !is_freshness_settled(&status, target) {
        if state.cancelled.load(Ordering::Relaxed) {
            return Err("Download cancelled by user".into());
        }
        if started.elapsed() > mod_download_timeout() {
            return Err(format!(
                "Download timeout for {name} after {} minutes",
                mod_download_timeout().as_secs() / 60
            ));
        }

        // Byte progress for the UI. Both key sets are sent: Electron emitted
        // {modId, progress, current, total} while the renderer's interface
        // expects {workshopId, percentage, bytesDownloaded, bytesTotal} — the
        // declared shape was never populated under Electron, so progress was
        // dead UI. Superset fixes it without breaking either reader.
        if let Some(Some((cur, total))) = service.with_client(|c| c.download_info(workshop_id)) {
            if total > 0 {
                let _ = app.emit(
                    "mod-download-progress",
                    json!({
                        "modId": workshop_id.to_string(),
                        "progress": cur as f64 / total as f64 * 100.0,
                        "current": cur,
                        "total": total,
                        "workshopId": workshop_id.to_string(),
                        "percentage": cur as f64 / total as f64 * 100.0,
                        "bytesDownloaded": cur,
                        "bytesTotal": total,
                    }),
                );
            }
        }

        std::thread::sleep(TICK);
        tick += 1;
        status = mod_update_status(
            service,
            store,
            &workshop_id.to_string(),
            tick % REVALIDATE_EVERY == 0,
            None,
        );

        // Re-trigger a stalled queue entry every 10 ticks.
        if !status.is_downloading && !is_freshness_settled(&status, target) && tick % 10 == 0 {
            service.tracker.note_download_requested(&workshop_id.to_string(), now_ms());
            let _ = service.with_client(|c| c.download(workshop_id, true));
        }
    }
    Ok(status)
}

// ---------------------------------------------------------------------------
// downloadAndVerifyMods
// ---------------------------------------------------------------------------

pub struct ServerMod {
    pub workshop_id: u64,
    pub name: String,
}

pub struct ModVerification {
    pub workshop_root: PathBuf,
    /// workshop id -> absolute install folder from Steam.
    pub folders: HashMap<String, String>,
    /// Mods we could not subscribe to, by name.
    pub skipped: Vec<String>,
}

/// `downloadAndVerifyMods` — subscribe missing, download stale/missing, wait.
pub fn download_and_verify_mods(
    app: &AppHandle,
    service: &SteamService,
    store: &launcher_core::store::JsonStore,
    state: &ModState,
    mods_list: &[ServerMod],
) -> Result<ModVerification, String> {
    // No reset here: join.rs clears the flag once when the join starts, so a
    // cancel that lands while Steam is still initializing is honoured.
    let mut workshop_root: Option<PathBuf> = None;
    let mut folders = HashMap::new();
    let mut skipped = Vec::new();

    for (i, m) in mods_list.iter().enumerate() {
        if state.cancelled.load(Ordering::Relaxed) {
            return Err("Download cancelled by user".into());
        }
        if m.workshop_id == 0 {
            return Err(format!(
                "Mod \"{}\" is missing workshop ID. Check server mod data format.",
                m.name
            ));
        }
        let _ = app.emit(
            "mod-download-status",
            json!({ "status": format!("Checking mod {}/{}: {}", i + 1, mods_list.len(), m.name) }),
        );

        let id = m.workshop_id;
        let mut item_state_v = service
            .with_client(|c| c.item_state(id))
            .ok_or("Steam not initialized")?;

        // Subscribe when needed.
        if item_state_v & item_state::SUBSCRIBED == 0 {
            let _ = app.emit(
                "mod-download-status",
                json!({ "status": format!("Subscribing to {}...", m.name) }),
            );
            let cancel = &state.cancelled;
            match service
                .with_client(|c| c.subscribe_cancellable(id, Duration::from_secs(60), cancel))
            {
                _ if state.cancelled.load(Ordering::Relaxed) => {
                    return Err("Download cancelled by user".into());
                }
                Some(Ok(true)) => {
                    std::thread::sleep(Duration::from_secs(1));
                    item_state_v = service.with_client(|c| c.item_state(id)).unwrap_or(0);
                    if item_state_v & item_state::SUBSCRIBED == 0 {
                        skipped.push(m.name.clone());
                        let _ = app.emit(
                            "mod-download-status",
                            json!({ "status": format!("Skipping {} - Steam turned the subscription down", m.name) }),
                        );
                        continue;
                    }
                }
                _ => {
                    skipped.push(m.name.clone());
                    let _ = app.emit(
                        "mod-download-status",
                        json!({ "status": format!("Skipping {} - Steam turned the subscription down", m.name) }),
                    );
                    continue;
                }
            }
        }

        if state.cancelled.load(Ordering::Relaxed) {
            return Err("Download cancelled by user".into());
        }
        // Freshness verdict — including the timestamp comparison.
        let mut status = mod_update_status(service, store, &id.to_string(), true, None);
        if !status.is_up_to_date {
            if status.is_downloading {
                let _ = app.emit(
                    "mod-download-status",
                    json!({ "status": format!("Waiting for {} download to complete...", m.name) }),
                );
            } else {
                let verb = if status.needs_update { "Updating" } else { "Downloading" };
                let _ = app.emit(
                    "mod-download-status",
                    json!({ "status": format!("{verb} {}...", m.name) }),
                );
                service.tracker.note_download_requested(&id.to_string(), now_ms());
                let _ = service.with_client(|c| c.download(id, true));
            }
            status = wait_for_mod_up_to_date(app, service, store, state, id, &m.name, status)?;
        }

        let Some(folder) = status.folder.clone() else {
            return Err(format!(
                "Mod path not found for {}. Install info returned no folder. Final state: {}",
                m.name, status.item_state
            ));
        };
        if !Path::new(&folder).exists() {
            return Err(format!("Mod path not found for {}. Path does not exist: {}", m.name, folder));
        }
        folders.insert(id.to_string(), folder.clone());
        if workshop_root.is_none() {
            workshop_root = Path::new(&folder).parent().map(Path::to_path_buf);
        }
    }

    let Some(root) = workshop_root else {
        return Err("Failed to determine workshop root path".into());
    };

    let ok_count = mods_list.len() - skipped.len();
    let mut msg = format!("{}/{} mods verified successfully!", ok_count, mods_list.len());
    if !skipped.is_empty() {
        msg += &format!(" ({} skipped: {})", skipped.len(), skipped.join(", "));
    }
    let _ = app.emit("mod-download-status", json!({ "status": msg }));

    Ok(ModVerification { workshop_root: root, folders, skipped })
}

// ---------------------------------------------------------------------------
// Links — junctions on Windows, @id symlinks on Linux
// ---------------------------------------------------------------------------

/// `readExistingModLinks`: workshop-id -> link-name index of a link dir.
fn read_existing_mod_links(junction_dir: &Path) -> HashMap<String, String> {
    let mut by_id = HashMap::new();
    if let Ok(entries) = std::fs::read_dir(junction_dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !name.starts_with('@') {
                continue;
            }
            if let Some(id) = platform::parse_workshop_id_from_link_name(&name) {
                // Two names can carry one workshop id after a mod is renamed.
                // A plain insert kept whichever `read_dir` happened to yield
                // last, so two passes over the same directory could disagree —
                // and the `-mod=` list and the launch gate are two such passes.
                // Prefer a link that resolves, then the lower name, so every
                // pass picks the same one.
                let keep = match by_id.get(&id) {
                    None => true,
                    Some(current) => {
                        let incoming_ok = e.path().exists();
                        let current_ok = junction_dir.join(current).exists();
                        if incoming_ok != current_ok {
                            incoming_ok
                        } else {
                            name < *current
                        }
                    }
                };
                if keep {
                    by_id.insert(id, name);
                }
            }
        }
    }
    by_id
}

/// `resolveModLinkName` — reuse the on-disk name for this id, else build one.
fn resolve_mod_link_name(
    m: &ServerMod,
    existing: &HashMap<String, String>,
    fallback_name: Option<&str>,
) -> String {
    let id = m.workshop_id.to_string();
    existing
        .get(&id)
        .cloned()
        .unwrap_or_else(|| platform::build_mod_link_name(fallback_name.unwrap_or(&m.name), &id))
}

/// `getWindowsModLinkNames` — workshop id -> link name for every join mod.
pub fn windows_mod_link_names(
    mods_list: &[ServerMod],
    dayz_exe: &Path,
) -> HashMap<String, String> {
    let junction_dir = dayz_exe.parent().unwrap_or(Path::new("")).join("!dzbl");
    let existing = read_existing_mod_links(&junction_dir);
    mods_list
        .iter()
        .map(|m| (m.workshop_id.to_string(), resolve_mod_link_name(m, &existing, None)))
        .collect()
}

fn junction_cached(state: &ModState, link: &Path, target: &Path) -> bool {
    let cache = state.junction_cache.lock().unwrap_or_else(|e| e.into_inner());
    let Some((cached, at)) = cache.get(&normalize_path(link)) else {
        return false;
    };
    if now_ms().saturating_sub(*at) > JUNCTION_CACHE_TTL_MS {
        drop(cache);
        state.junction_cache.lock().unwrap_or_else(|e| e.into_inner()).remove(&normalize_path(link));
        return false;
    }
    if normalize_path(Path::new(cached)) != normalize_path(target) {
        return false;
    }
    drop(cache);
    // A hit says the link pointed at the right place when we cached it, not
    // that it is still on disk. Prewarm renames links by deleting and
    // recreating them, so a hit on a name that is gone would let the caller
    // skip creating it and report success — the launch gate then fails on a
    // link nobody made.
    if link.exists() {
        return true;
    }
    state.junction_cache.lock().unwrap_or_else(|e| e.into_inner()).remove(&normalize_path(link));
    false
}

fn cache_junction(state: &ModState, link: &Path, target: &Path) {
    state
        .junction_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(normalize_path(link), (normalize_path(target), now_ms()));
}

/// Held around every check-then-(re)create of a mod link: prewarm runs on its
/// own thread and a join can start mid-pass, and both may rebuild the same
/// link — one deleting what the other just made.
static LINK_LOCK: Mutex<()> = Mutex::new(());

fn link_lock() -> std::sync::MutexGuard<'static, ()> {
    LINK_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// A real directory at a link path is someone's files (a manually installed
/// mod), not a link of ours: `create_directory_link` would delete it
/// recursively to make room. Junctions count as links (`is_symlink` is true
/// for every name-surrogate reparse point on Windows).
fn refuse_real_dir(link: &Path, mod_name: &str) -> Result<(), String> {
    match std::fs::symlink_metadata(link) {
        Ok(meta) if !meta.file_type().is_symlink() => Err(format!(
            "Cannot link {mod_name}: {} is a real folder, not a launcher link. \
             Move or rename it and try again.",
            link.display()
        )),
        _ => Ok(()),
    }
}

/// `createJunction` — link already correct → cache; else (re)create.
fn create_link(
    state: &ModState,
    source: &Path,
    link: &Path,
    mod_name: &str,
) -> Result<(), String> {
    let _link_guard = link_lock();
    if junction_cached(state, link, source) {
        return Ok(());
    }
    if !source.exists() {
        return Err(format!("Source mod path does not exist: {}", source.display()));
    }
    refuse_real_dir(link, mod_name)?;
    if platform::exists_or_link(link) {
        if let Ok(meta) = std::fs::symlink_metadata(link) {
            if meta.file_type().is_symlink() {
                if let Ok(target) = std::fs::read_link(link) {
                    if normalize_path(&target) == normalize_path(source) {
                        cache_junction(state, link, source);
                        return Ok(());
                    }
                }
            }
        }
    }
    platform::create_directory_link(source, link)
        .map_err(|e| format!("Failed to create link for {mod_name}: {e}"))?;
    cache_junction(state, link, source);
    Ok(())
}

/// A link the creation pass could not make, with the reason `create_link`
/// gave. Collected rather than dropped: the reason is the only thing that
/// separates "Steam never put this mod on disk" from "the junction call
/// failed", and the gate used to blame every mod in the list for whichever it
/// was.
#[derive(Debug, Clone)]
pub struct ModLinkFailure {
    pub workshop_id: String,
    pub name: String,
    pub error: String,
}

/// `createModJunctions` — Windows !dzbl junctions; Linux is a no-op (the
/// launcher creates @id symlinks itself). Returns the link dir and whatever
/// could not be linked, for the gate to report.
pub fn create_mod_junctions(
    state: &ModState,
    verification: &ModVerification,
    mods_list: &[ServerMod],
    dayz_exe: &Path,
) -> Result<(PathBuf, Vec<ModLinkFailure>), String> {
    if state.cancelled.load(Ordering::Relaxed) {
        return Err("Join process cancelled".into());
    }
    let junction_dir = dayz_exe.parent().unwrap_or(Path::new("")).join("!dzbl");
    if platform::is_linux() {
        // Linux launch names @<id> links in the DayZ root — not !dzbl.
        return Ok((junction_dir, Vec::new()));
    }
    std::fs::create_dir_all(&junction_dir).map_err(err_s)?;

    let existing = read_existing_mod_links(&junction_dir);
    let mut claimed = HashSet::new();
    let mut failures = Vec::new();
    for m in mods_list {
        let source = verification
            .folders
            .get(&m.workshop_id.to_string())
            .map(PathBuf::from)
            .unwrap_or_else(|| verification.workshop_root.join(m.workshop_id.to_string()));
        let name = resolve_mod_link_name(m, &existing, None);
        let link = junction_dir.join(&name);
        if !claimed.insert(link.clone()) {
            continue;
        }
        if junction_cached(state, &link, &source) {
            continue;
        }
        if let Err(error) = create_link(state, &source, &link, &name) {
            failures.push(ModLinkFailure {
                workshop_id: m.workshop_id.to_string(),
                name: m.name.clone(),
                error,
            });
        }
    }
    Ok((junction_dir, failures))
}

/// The folder a mod link must point at, most trustworthy first.
fn resolve_mod_source(
    service: &SteamService,
    workshop_id: &str,
    verification_folders: Option<&HashMap<String, String>>,
    workshop_root: &Path,
) -> Option<PathBuf> {
    if let Some(f) = verification_folders.and_then(|m| m.get(workshop_id)) {
        let p = PathBuf::from(f);
        if p.exists() {
            return Some(p);
        }
    }
    if let Ok(id) = workshop_id.parse::<u64>() {
        if let Some(Some((_size, folder, _ts))) = service.with_client(|c| c.install_info(id)) {
            let p = PathBuf::from(&folder);
            if !folder.is_empty() && p.exists() {
                return Some(p);
            }
        }
    }
    if let Some(root) =
        platform::resolve_workshop_root_for_mod(platform::detect_steam_installation().kind, workshop_id)
    {
        let p = root.join(workshop_id);
        if p.exists() {
            return Some(p);
        }
    }
    let fallback = workshop_root.join(workshop_id);
    fallback.exists().then_some(fallback)
}

/// `createWorkshopIdSymlinks` — Linux: `@<id>` in the DayZ root. Resolves the
/// source BEFORE touching the existing link; a real directory is left alone.
pub fn create_workshop_id_symlinks(
    service: &SteamService,
    workshop_root: &Path,
    mods_list: &[ServerMod],
    dayz_exe: &Path,
    verification_folders: Option<&HashMap<String, String>>,
) -> (Vec<String>, Vec<String>) {
    let dayz_root = dayz_exe.parent().unwrap_or(Path::new("")).to_path_buf();
    let mut linked = Vec::new();
    let mut failed = Vec::new();

    for m in mods_list {
        let id = m.workshop_id.to_string();
        let link = dayz_root.join(format!("@{id}"));

        let Some(source) = resolve_mod_source(service, &id, verification_folders, workshop_root)
        else {
            failed.push(id);
            continue;
        };

        let _link_guard = link_lock();
        if platform::exists_or_link(&link) {
            if let Ok(meta) = std::fs::symlink_metadata(&link) {
                if meta.file_type().is_symlink() {
                    if let Ok(target) = std::fs::read_link(&link) {
                        if normalize_path(&target) == normalize_path(&source) {
                            linked.push(id);
                            continue;
                        }
                    }
                    let _ = platform::remove_directory_link(&link);
                } else {
                    // A real directory = manually installed mod. Respect it.
                    linked.push(id);
                    continue;
                }
            }
        }
        match platform::create_directory_link(&source, &link) {
            Ok(()) => linked.push(id),
            Err(_) => failed.push(id),
        }
    }
    (linked, failed)
}

/// `verifyModLinks` — every mod's link must resolve to a directory.
/// `names` is the map the `-mod=` list was built from, not a fresh scan: the
/// gate has to check the very folders the engine is about to be handed, and a
/// second scan can resolve a different name for the same id if anything
/// touches the link dir in between. Linux ignores it and uses `@<id>`.
pub fn verify_mod_links(
    mods_list: &[ServerMod],
    dayz_exe: &Path,
    names: &HashMap<String, String>,
) -> (bool, Vec<Value>) {
    let dayz_root = dayz_exe.parent().unwrap_or(Path::new(""));
    let mut broken = Vec::new();
    for m in mods_list {
        let id = m.workshop_id.to_string();
        let link = if platform::is_linux() {
            dayz_root.join(format!("@{id}"))
        } else {
            dayz_root
                .join("!dzbl")
                .join(names.get(&id).cloned().unwrap_or_else(|| platform::build_mod_link_name(&m.name, &id)))
        };
        // pathExists — we want the link to RESOLVE, not merely own the name.
        if !link.exists() {
            broken.push(json!({
                "workshopId": id,
                "name": m.name,
                "linkPath": link.to_string_lossy(),
            }));
        }
    }
    (broken.is_empty(), broken)
}

/// True when Steam has this mod's files on disk. A link can never resolve
/// without them, and "download it" is a different fix from "retry".
fn mod_is_on_disk(service: &SteamService, workshop_id: &str) -> bool {
    workshop_id
        .parse::<u64>()
        .ok()
        .and_then(|id| service.with_client(|c| c.install_info(id)).flatten())
        .is_some_and(|(_size, folder, _ts)| !folder.is_empty() && Path::new(&folder).exists())
}

/// `assertModsReadyToLaunch` — the gate right before spawn. `link_failures`
/// are what the creation pass reported, so a mod that failed for its own
/// reason is named with that reason instead of the generic one.
pub fn assert_mods_ready_to_launch(
    service: &SteamService,
    store: &launcher_core::store::JsonStore,
    mods_list: &[ServerMod],
    dayz_exe: &Path,
    skipped: &[String],
    link_failures: &[ModLinkFailure],
    link_names: &HashMap<String, String>,
) -> Result<(), String> {
    if !skipped.is_empty() {
        return Err(format!(
            "Steam did not subscribe to {} required mod(s): {}. \
             Subscribe on the Steam Workshop and try again. A mod removed from the Workshop \
             or made private blocks this server until it changes its mod list.",
            skipped.len(),
            skipped.join(", ")
        ));
    }
    let (ok, broken) = verify_mod_links(mods_list, dayz_exe, link_names);
    if !ok {
        // Three different problems used to share one sentence, so every mod in
        // the list looked equally at fault. Split them by what the player has
        // to do about each.
        let mut missing_files: Vec<String> = Vec::new();
        let mut link_errors: Vec<String> = Vec::new();
        for b in &broken {
            let id = b.get("workshopId").and_then(Value::as_str).unwrap_or_default();
            let name = b
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(id);
            match link_failures.iter().find(|f| f.workshop_id == id) {
                Some(f) => link_errors.push(format!("{name}: {}", f.error)),
                None if !mod_is_on_disk(service, id) => missing_files.push(name.to_string()),
                // Created without complaint, yet the name does not resolve:
                // something removed the link after we made it.
                None => link_errors.push(format!(
                    "{name}: link missing at {}",
                    b.get("linkPath").and_then(Value::as_str).unwrap_or("?")
                )),
            }
        }
        let mut parts: Vec<String> = Vec::new();
        if !missing_files.is_empty() {
            parts.push(format!(
                "{} mod(s) are not downloaded: {}. Subscribe on the Steam Workshop and let \
                 Steam finish downloading them, then try again.",
                missing_files.len(),
                missing_files.join(", ")
            ));
        }
        if !link_errors.is_empty() {
            parts.push(format!(
                "{} mod link(s) could not be created:\n{}",
                link_errors.len(),
                link_errors.join("\n")
            ));
        }
        return Err(parts.join("\n\n"));
    }
    // Flags only, like Electron's last check (`queryWorkshop: false`).
    let statuses = mod_update_statuses(
        service,
        store,
        &mods_list.iter().map(|m| m.workshop_id.to_string()).collect::<Vec<_>>(),
        false,
    );
    let stale: Vec<&ModStatus> = statuses.iter().filter(|s| s.success && !s.is_up_to_date).collect();
    if !stale.is_empty() {
        let names: Vec<String> = stale
            .iter()
            .map(|s| {
                mods_list
                    .iter()
                    .find(|m| m.workshop_id.to_string() == s.workshop_id)
                    .map(|m| m.name.clone())
                    .unwrap_or_else(|| s.workshop_id.clone())
            })
            .collect();
        return Err(format!(
            "{} mod(s) are still downloading or out of date: {}. \
             Wait for Steam to finish and try again.",
            stale.len(),
            names.join(", ")
        ));
    }
    Ok(())
}

/// `linkLocalServerMods` — link non-Workshop folders of a local server.
pub fn link_local_server_mods(
    state: &ModState,
    folders: &[LocalModFolder],
    dayz_exe: &Path,
) -> Result<Vec<String>, String> {
    let dayz_root = dayz_exe.parent().unwrap_or(Path::new("")).to_path_buf();
    let link_dir = if platform::is_linux() {
        dayz_root.clone()
    } else {
        let d = dayz_root.join("!dzbl-local");
        std::fs::create_dir_all(&d).map_err(err_s)?;
        d
    };
    let mut entries = Vec::new();
    for f in folders {
        create_link(state, &f.path, &link_dir.join(&f.link_name), &f.link_name)?;
        entries.push(if platform::is_linux() {
            f.link_name.clone()
        } else {
            format!("!dzbl-local\\{}", f.link_name)
        });
    }
    Ok(entries)
}

// ---------------------------------------------------------------------------
// Startup housekeeping: orphan cleanup + prewarm
// ---------------------------------------------------------------------------

/// `cleanupOrphanedLinks` — remove launcher links whose target is gone.
pub fn cleanup_orphaned_links(dayz_exe: &Path) {
    let dayz_root = dayz_exe.parent().unwrap_or(Path::new(""));
    for link in mods::find_orphans(dayz_root) {
        let _ = platform::remove_directory_link(&link);
    }
    if platform::is_windows() {
        // Retire legacy title-only junctions (no workshop id in the name).
        let junction_dir = dayz_root.join("!dzbl");
        if let Ok(entries) = std::fs::read_dir(&junction_dir) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if !name.starts_with('@') || platform::parse_workshop_id_from_link_name(&name).is_some() {
                    continue;
                }
                if let Ok(meta) = e.path().symlink_metadata() {
                    if meta.file_type().is_symlink() {
                        let _ = platform::remove_directory_link(&e.path());
                    }
                }
            }
        }
    }
}

/// `preWarmJunctions` — assert links for every installed subscribed mod.
pub fn prewarm_junctions(
    service: &SteamService,
    state: &ModState,
    dayz_exe: &Path,
) {
    if state.prewarm_running.swap(true, Ordering::SeqCst) {
        return;
    }
    let _guard = scopeguard_prewarm(state);

    // A join owns the link dir while it runs: it creates the links its server
    // needs, then verifies them. Prewarm renames links by deleting and
    // recreating them, so the two together leave the join's gate checking
    // names that are briefly absent. The update sweep already stands aside
    // this way; prewarm only ever guarded against itself.
    if state.join_count.load(Ordering::Relaxed) > 0 {
        return;
    }

    state.junction_cache.lock().unwrap_or_else(|e| e.into_inner()).clear();

    let Some(items) = service.with_client(|c| c.subscribed_items().ok()).flatten() else {
        return;
    };
    let dayz_root = dayz_exe.parent().unwrap_or(Path::new("")).to_path_buf();
    let junction_dir = dayz_root.join("!dzbl");
    let existing =
        if platform::is_linux() { HashMap::new() } else { read_existing_mod_links(&junction_dir) };
    // Windows: installed mods whose link is created after the title pass.
    let mut to_link: Vec<(u64, PathBuf)> = Vec::new();

    for id in items {
        // Checked per mod, not just up front: a join can start at any point in
        // a pass that takes a Steam round trip per subscribed mod.
        if state.join_count.load(Ordering::Relaxed) > 0 {
            return;
        }
        let installed = service
            .with_client(|c| (c.item_state(id), c.install_info(id)))
            .map(|(s, i)| (s & item_state::INSTALLED != 0, i));
        let Some((is_installed, install)) = installed else { continue };
        if !is_installed {
            continue;
        }
        let Some((_size, folder, _ts)) = install else { continue };
        let folder = PathBuf::from(&folder);
        if folder.as_os_str().is_empty() || !folder.exists() {
            continue;
        }
        if platform::is_linux() {
            let link = dayz_root.join(format!("@{id}"));
            let _link_guard = link_lock();
            if platform::exists_or_link(&link) {
                if let Ok(meta) = link.symlink_metadata() {
                    if meta.file_type().is_symlink() {
                        if let Ok(t) = std::fs::read_link(&link) {
                            if normalize_path(&t) == normalize_path(&folder) {
                                continue;
                            }
                        }
                        let _ = platform::remove_directory_link(&link);
                    } else {
                        continue; // real dir: not ours
                    }
                }
            }
            let _ = platform::create_directory_link(&folder, &link);
        } else {
            to_link.push((id, folder));
        }
    }

    // A mod that already has a link keeps its name, so only the new ones need
    // a title — fetched in batched queries, not one 30 s round trip per mod.
    let needs_title: Vec<u64> = to_link
        .iter()
        .map(|(id, _)| *id)
        .filter(|id| !existing.contains_key(&id.to_string()))
        .collect();
    let mut titles: HashMap<u64, String> = HashMap::new();
    for page in needs_title.chunks(50) {
        if state.join_count.load(Ordering::Relaxed) > 0 {
            return;
        }
        let items = service
            .with_client(|c| c.get_items(page, Duration::from_secs(30)).ok())
            .flatten()
            .unwrap_or_default();
        for v in items.into_iter().flatten() {
            let id = v.get("publishedFileId").and_then(Value::as_str).and_then(|s| s.parse().ok());
            let title = v.get("title").and_then(Value::as_str).filter(|t| !t.is_empty());
            if let (Some(id), Some(title)) = (id, title) {
                titles.insert(id, title.to_string());
            }
        }
    }

    for (id, folder) in to_link {
        if state.join_count.load(Ordering::Relaxed) > 0 {
            return;
        }
        let details_title = titles.remove(&id).unwrap_or_else(|| format!("Mod {id}"));
        let m = ServerMod { workshop_id: id, name: details_title.clone() };
        let name = resolve_mod_link_name(&m, &existing, Some(&details_title));
        let link = junction_dir.join(&name);
        let _ = create_link(state, &folder, &link, &name);
    }
}

fn scopeguard_prewarm(state: &ModState) -> impl Drop + '_ {
    struct Guard<'a>(&'a ModState);
    impl Drop for Guard<'_> {
        fn drop(&mut self) {
            self.0.prewarm_running.store(false, Ordering::SeqCst);
        }
    }
    Guard(state)
}

// ---------------------------------------------------------------------------
// The background update sweep
// ---------------------------------------------------------------------------

/// `sweepModUpdates` — check every subscribed mod for staleness and see the
/// updates through. Reports on `mod-update-sweep`.
pub fn sweep_mod_updates(
    app: &AppHandle,
    service: &SteamService,
    store: &launcher_core::store::JsonStore,
    state: &ModState,
) -> Value {
    if state.sweep_running.swap(true, Ordering::SeqCst) {
        return json!({ "ran": false, "checked": 0, "stale": 0, "completed": 0, "stillPending": 0, "reason": "already-running" });
    }
    let result = sweep_inner(app, service, store, state);
    let yielded = result.get("reason").and_then(Value::as_str) == Some("join-active")
        || (state.join_count.load(Ordering::SeqCst) > 0
            && result.get("stillPending").and_then(Value::as_u64).unwrap_or(0) > 0);
    state.sweep_yielded.store(yielded, Ordering::SeqCst);
    state.sweep_running.store(false, Ordering::SeqCst);
    result
}

fn sweep_inner(
    app: &AppHandle,
    service: &SteamService,
    store: &launcher_core::store::JsonStore,
    state: &ModState,
) -> Value {
    let emit = |p: Value| {
        let _ = app.emit("mod-update-sweep", p);
    };
    if !service.is_initialized() {
        emit(json!({ "phase": "skipped", "error": "Steam not initialized" }));
        return json!({ "ran": false, "checked": 0, "stale": 0, "completed": 0, "stillPending": 0, "reason": "steam-unavailable" });
    }
    let Some(items) = service.with_client(|c| c.subscribed_items().ok()).flatten() else {
        emit(json!({ "phase": "skipped", "error": "Steam not initialized" }));
        return json!({ "ran": false, "checked": 0, "stale": 0, "completed": 0, "stillPending": 0, "reason": "steam-unavailable" });
    };
    if items.is_empty() {
        emit(json!({ "phase": "done", "checked": 0, "total": 0, "stale": 0, "completed": 0 }));
        return json!({ "ran": true, "checked": 0, "stale": 0, "completed": 0, "stillPending": 0 });
    }

    emit(json!({ "phase": "checking", "checked": 0, "total": items.len() }));
    let mut stale: Vec<(u64, String, FreshnessTarget)> = Vec::new();
    let mut checked = 0usize;

    for chunk in items.chunks(10) {
        if state.join_count.load(Ordering::Relaxed) > 0 {
            emit(json!({ "phase": "skipped", "error": "Paused for server join" }));
            return json!({ "ran": true, "checked": checked, "stale": stale.len(), "completed": 0, "stillPending": stale.len(), "reason": "join-active" });
        }
        let ids: Vec<String> = chunk.iter().map(u64::to_string).collect();
        let workshop_items = service.with_client(|c| {
            launcher_core::workshop::query_workshop_items(
                |page: &[u64]| {
                    c.get_items(page, Duration::from_secs(30)).map(|items| {
                        items
                            .into_iter()
                            .map(|opt| {
                                opt.map(|v| {
                                    (
                                        v.get("publishedFileId").and_then(Value::as_str).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0),
                                        v.get("title").and_then(Value::as_str).unwrap_or("").to_string(),
                                        v.get("timeUpdated").and_then(Value::as_u64).unwrap_or(0),
                                    )
                                })
                            })
                            .collect::<Vec<_>>()
                    })
                },
                &ids,
            )
        }).unwrap_or_default();

        for status in ids
            .iter()
            .map(|id| mod_update_status(service, store, id, true, workshop_items.get(id)))
        {
            checked += 1;
            if status.is_installed && status.needs_update {
                let id = status.workshop_id.clone();
                let name = workshop_items
                    .get(&id)
                    .map(|s| s.title.clone())
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| format!("Mod {id}"));
                stale.push((id.parse().unwrap_or(0), name, freshness_target_for(&status)));
            }
        }
        emit(json!({ "phase": "checking", "checked": checked, "total": items.len(), "stale": stale.len() }));
    }

    if stale.is_empty() {
        emit(json!({ "phase": "done", "checked": checked, "total": items.len(), "stale": 0, "completed": 0 }));
        return json!({ "ran": true, "checked": checked, "stale": 0, "completed": 0, "stillPending": 0 });
    }

    emit(json!({
        "phase": "updating",
        "checked": checked,
        "total": items.len(),
        "stale": stale.len(),
        "completed": 0,
        "names": stale.iter().map(|(_, n, _)| n.clone()).collect::<Vec<_>>(),
    }));
    for (id, _name, _t) in &stale {
        service.tracker.note_download_requested(&id.to_string(), now_ms());
        let _ = service.with_client(|c| c.download(*id, false));
    }

    // Poll flags only (no workshop query per tick) until settled or deadline.
    let deadline = Instant::now() + Duration::from_secs(30 * 60);
    let mut pending: HashMap<String, (u64, String, FreshnessTarget)> = stale
        .iter()
        .map(|(id, n, t)| (id.to_string(), (*id, n.clone(), *t)))
        .collect();
    let mut completed = 0usize;
    let mut poll = 0u32;

    while !pending.is_empty() && Instant::now() < deadline {
        if state.join_count.load(Ordering::Relaxed) > 0 {
            break; // join took over the queue
        }
        std::thread::sleep(sweep_poll());
        poll += 1;
        let keys: Vec<String> = pending.keys().cloned().collect();
        for id in keys {
            let status = mod_update_status(service, store, &id, false, None);
            let (_, _name, target) = pending[&id].clone();
            if is_freshness_settled(&status, target) {
                pending.remove(&id);
                completed += 1;
                emit(json!({ "phase": "updating", "checked": checked, "total": items.len(), "stale": stale.len(), "completed": completed }));
            } else if !status.is_downloading && poll % 2 == 0 {
                service.tracker.note_download_requested(&id, now_ms());
                if let Ok(uid) = id.parse::<u64>() {
                    let _ = service.with_client(|c| c.download(uid, false));
                }
            }
        }
    }

    // Steam can relocate an updated item to another library — re-assert links.
    if completed > 0 {
        if let Some(exe) = launcher_core::dayz::find_dayz_executable(store, vdf::Edition::Stable) {
            prewarm_junctions(service, state, &exe);
        }
    }

    emit(json!({
        "phase": "done",
        "checked": checked,
        "total": items.len(),
        "stale": stale.len(),
        "completed": completed,
        "names": pending.values().map(|(_, n, _)| n.clone()).collect::<Vec<_>>(),
    }));
    json!({
        "ran": true,
        "checked": checked,
        "stale": stale.len(),
        "completed": completed,
        "stillPending": pending.len(),
    })
}

fn err_s(e: std::io::Error) -> String {
    e.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Its own directory per test, like the policy tests.
    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dzbl-appmods-{tag}-{}", now_ms()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_cached_link_that_was_removed_is_created_again() {
        let root = temp_dir("cache");
        let source = root.join("source");
        std::fs::create_dir_all(&source).unwrap();
        let link = root.join("@Mod_1");
        let state = ModState::default();

        create_link(&state, &source, &link, "@Mod_1").unwrap();
        assert!(junction_cached(&state, &link, &source), "a link just made is cached");

        // What prewarm does to rename a link out from under a join.
        platform::remove_directory_link(&link).unwrap();
        assert!(
            !junction_cached(&state, &link, &source),
            "the cache must not vouch for a link that is gone"
        );

        // So the caller makes it again instead of reporting success and
        // leaving the launch gate to fail on a link nobody created.
        create_link(&state, &source, &link, "@Mod_1").unwrap();
        assert!(link.exists(), "the link is back on disk");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_real_folder_at_the_link_path_is_never_deleted() {
        let root = temp_dir("realdir");
        let source = root.join("source");
        std::fs::create_dir_all(&source).unwrap();
        // A manually installed mod sitting where our link would go.
        let link = root.join("@Mod_5");
        std::fs::create_dir_all(&link).unwrap();
        std::fs::write(link.join("keep.pbo"), b"x").unwrap();

        let err = create_link(&ModState::default(), &source, &link, "@Mod_5").unwrap_err();
        assert!(err.contains("real folder"), "{err}");
        assert!(link.join("keep.pbo").exists(), "the folder's files survive");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_stale_link_is_still_replaced() {
        let root = temp_dir("stale");
        let old = root.join("old");
        let new = root.join("new");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        let link = root.join("@Mod_6");
        platform::create_directory_link(&old, &link).unwrap();

        create_link(&ModState::default(), &new, &link, "@Mod_6").unwrap();
        assert_eq!(normalize_path(&std::fs::read_link(&link).unwrap()), normalize_path(&new));
        assert!(old.exists(), "replacing a link leaves its old target alone");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The bug that rebuilt every junction on every pass: Steam says
    /// `C:/…/content/221100/1` and read_link says `C:\…\content\221100\1`.
    #[cfg(windows)]
    #[test]
    fn steams_forward_slashes_match_a_junctions_backslashes() {
        let steam = Path::new("C:/Program Files (x86)/Steam/steamapps/workshop/content/221100/1");
        let read_link = Path::new(r"C:\Program Files (x86)\Steam\steamapps\workshop\content\221100\1");
        assert_eq!(normalize_path(steam), normalize_path(read_link));

        // Casing differs between Steam and the filesystem just as freely.
        let lowered = Path::new(r"c:\program files (x86)\steam\steamapps\workshop\content\221100\1");
        assert_eq!(normalize_path(lowered), normalize_path(read_link));

        // A genuinely different folder must still not match.
        let other = Path::new(r"C:\Program Files (x86)\Steam\steamapps\workshop\content\221100\2");
        assert_ne!(normalize_path(other), normalize_path(read_link));
    }

    /// With the comparison fixed, a link that is already correct is left
    /// alone — it is the needless delete+recreate that opened the window.
    #[test]
    fn an_already_correct_link_is_not_rebuilt() {
        let root = temp_dir("stable");
        let source = root.join("source");
        std::fs::create_dir_all(&source).unwrap();
        let link = root.join("@Mod_3");
        let state = ModState::default();

        create_link(&state, &source, &link, "@Mod_3").unwrap();
        let first = std::fs::symlink_metadata(&link).unwrap().created().ok();

        // A fresh state: no cache to short-circuit, so the on-disk target is
        // what decides. This is prewarm's second pass over the same link.
        let cold = ModState::default();
        create_link(&cold, &source, &link, "@Mod_3").unwrap();
        let second = std::fs::symlink_metadata(&link).unwrap().created().ok();

        assert_eq!(first, second, "the link was recreated when it was already right");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Two names for one workshop id used to leave the winner to read_dir
    /// order, so the `-mod=` list and the launch gate could disagree.
    #[test]
    fn one_workshop_id_resolves_to_one_name_whatever_the_scan_order() {
        let root = temp_dir("dupe");
        let source = root.join("source");
        std::fs::create_dir_all(&source).unwrap();
        let dir = root.join("!dzbl");
        std::fs::create_dir_all(&dir).unwrap();
        let state = ModState::default();

        // Both carry id 4242; only the second resolves.
        let dangling = dir.join("@Old Name_4242");
        let good = dir.join("@New Name_4242");
        create_link(&state, &source, &dangling, "@Old Name_4242").unwrap();
        create_link(&state, &source, &good, "@New Name_4242").unwrap();
        // Break the first one's target the way a rename does.
        platform::remove_directory_link(&dangling).unwrap();
        std::fs::create_dir_all(dir.join("@Old Name_4242")).ok();
        let _ = std::fs::remove_dir(dir.join("@Old Name_4242"));

        let first = read_existing_mod_links(&dir);
        let second = read_existing_mod_links(&dir);
        assert_eq!(first.get("4242"), second.get("4242"), "two scans must agree");
        assert_eq!(
            first.get("4242").map(String::as_str),
            Some("@New Name_4242"),
            "the link that resolves wins"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_cache_entry_for_another_target_is_not_a_hit() {
        let root = temp_dir("target");
        let source = root.join("source");
        let other = root.join("other");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let link = root.join("@Mod_2");
        let state = ModState::default();

        create_link(&state, &source, &link, "@Mod_2").unwrap();
        assert!(!junction_cached(&state, &link, &other), "a different target must miss");

        let _ = std::fs::remove_dir_all(&root);
    }
}
