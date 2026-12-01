//! Test seam for the `launcher-tauri` end-to-end tier — the Tauri twin of
//! `src/electron/e2e-hooks.ts` plus `e2e/app/fakes/main-process.fake.cjs`.
//!
//! Inert unless BOTH are true:
//!   - DZBL_E2E=1
//!   - a debug build (`cfg(debug_assertions)`): the module is compiled out of
//!     release builds, so a launcher handed to players cannot be pointed at a
//!     fake by an environment variable.
//!
//! When active:
//!   - DZBL_USER_DATA moves config.json, the snapshot and app-debug.log;
//!   - DZBL_SCENARIO (JSON) describes the fake Steam workshop (same fields as the
//!     Electron fake: steamUp, workshopDir, dayzRunsAfterLaunch, items);
//!   - DZBL_TIMING (JSON) shortens waits (modDownloadTimeoutMs,
//!     metadataOnlyGraceMs, splashMs, sweepPollMs);
//!   - DZBL_API_URL answers the API proxy instead of the real backend;
//!   - DZBL_INIT_SCRIPT (a file) runs in every page before its own scripts;
//!   - DZBL_E2E_DIR is where the fake writes `fake-state.json` (launches and
//!     workshop calls, for assertions) and reads `control.json` (setSteamUp,
//!     setDayZRunning) — WebDriver reaches the page, not this process.
//!   - startup skips OS side effects: protocol registration, Discord, the
//!     spotlight fetch, the update check, crash uploads, the post-launch quit.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use launcher_core::platform::{PlatformFake, SteamInstallType, SteamInstallation};
use serde::Deserialize;
use serde_json::{json, Value};

const SUBSCRIBED: u32 = 1;
const INSTALLED: u32 = 4;
const NEEDS_UPDATE: u32 = 8;
const DOWNLOADING: u32 = 16;
const DOWNLOAD_PENDING: u32 = 32;
const ITEM_BYTES: u64 = 50 * 1024 * 1024;

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(rename_all = "camelCase", default)]
pub struct Timing {
    pub mod_download_timeout_ms: Option<u64>,
    pub metadata_only_grace_ms: Option<u64>,
    pub splash_ms: Option<u64>,
    pub sweep_poll_ms: Option<u64>,
}

pub struct Hooks {
    pub user_data: Option<PathBuf>,
    pub api_url: Option<String>,
    pub init_script: Option<String>,
    pub timing: Timing,
    pub fake: Arc<FakeSteam>,
}

static HOOKS: OnceLock<Option<Hooks>> = OnceLock::new();

/// Null in every normal run.
pub fn hooks() -> Option<&'static Hooks> {
    HOOKS.get_or_init(load).as_ref()
}

pub fn active() -> bool {
    hooks().is_some()
}

pub fn fake_steam() -> Option<Arc<FakeSteam>> {
    hooks().map(|h| Arc::clone(&h.fake))
}

pub fn timing() -> Timing {
    hooks().map(|h| h.timing.clone()).unwrap_or_default()
}

fn load() -> Option<Hooks> {
    if std::env::var("DZBL_E2E").ok().as_deref() != Some("1") {
        return None;
    }
    let dir = std::env::var_os("DZBL_E2E_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join(format!("dzbl-e2e-{}", std::process::id())));
    let _ = std::fs::create_dir_all(&dir);
    let scenario: Scenario = std::env::var("DZBL_SCENARIO")
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let timing: Timing = std::env::var("DZBL_TIMING")
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let init_script = std::env::var_os("DZBL_INIT_SCRIPT").and_then(|p| std::fs::read_to_string(p).ok());
    let fake = Arc::new(FakeSteam::new(scenario, dir.clone()));
    launcher_core::platform::install_test_fake(Box::new(PlatformProbes(Arc::clone(&fake))));
    eprintln!("[e2e] Test hooks active (dir={})", dir.display());
    Some(Hooks {
        user_data: std::env::var_os("DZBL_USER_DATA").map(PathBuf::from),
        api_url: std::env::var("DZBL_API_URL").ok().filter(|u| !u.is_empty()),
        init_script,
        timing,
        fake,
    })
}

/// The API proxy's target under test: the real base is swapped for the fake
/// backend's (`http://127.0.0.1:<port>/api`).
pub fn rewrite_api_url(real_base: &str, url: &str) -> Option<String> {
    let target = hooks()?.api_url.as_deref()?;
    let rest = url.strip_prefix(real_base.trim_end_matches('/'))?;
    Some(format!("{}{rest}", target.trim_end_matches('/')))
}

// ---------------------------------------------------------------------------
// Scenario + fake Steam
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Scenario {
    steam_up: Option<bool>,
    workshop_dir: Option<PathBuf>,
    dayz_runs_after_launch: Option<bool>,
    items: Vec<ItemSpec>,
    /// Steam friends in DayZ, as `friends_in_game` returns them.
    friends: Vec<crate::steam::FriendInGame>,
}

/// One workshop item, as the Electron fake's normalizeItem reads it.
#[derive(Debug, Default, Deserialize, Clone)]
#[serde(rename_all = "camelCase", default)]
struct ItemSpec {
    id: Value,
    title: Option<String>,
    subscribed: Option<bool>,
    installed: Option<bool>,
    local_timestamp: Option<u32>,
    workshop_timestamp: Option<u32>,
    needs_update_flag: bool,
    /// 'install' | 'metadata-only' | 'stall'
    on_download: Option<String>,
    download_ms: Option<u64>,
}

#[derive(Debug, Clone)]
struct Item {
    id: String,
    title: String,
    on_download: String,
    download_ms: u64,
    workshop_timestamp: u32,
    state: u32,
    install: Option<(String, u32)>,
    progress: Option<(u64, u64)>,
    in_flight: bool,
}

struct Inner {
    steam_up: bool,
    dayz_running: bool,
    dayz_runs_after_launch: bool,
    workshop_dir: PathBuf,
    items: BTreeMap<String, Item>,
    launches: Vec<Value>,
    log: Vec<Value>,
}

pub struct FakeSteam {
    inner: Mutex<Inner>,
    dir: PathBuf,
    friends: Vec<crate::steam::FriendInGame>,
}

fn now_s() -> u32 {
    (now_ms() / 1000) as u32
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn id_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn create_folder(workshop_dir: &Path, id: &str) -> String {
    let folder = workshop_dir.join(id);
    let _ = std::fs::create_dir_all(folder.join("addons"));
    let _ = std::fs::write(folder.join("meta.cpp"), format!("publishedid = {id};\n"));
    folder.to_string_lossy().into_owned()
}

impl FakeSteam {
    fn new(scenario: Scenario, dir: PathBuf) -> Self {
        let workshop_dir = scenario
            .workshop_dir
            .clone()
            .unwrap_or_else(|| dir.join("workshop"));
        let items = scenario
            .items
            .iter()
            .map(|spec| {
                let item = Self::normalize(spec, &workshop_dir);
                (item.id.clone(), item)
            })
            .collect();
        let fake = Self {
            inner: Mutex::new(Inner {
                steam_up: scenario.steam_up.unwrap_or(true),
                dayz_running: false,
                dayz_runs_after_launch: scenario.dayz_runs_after_launch.unwrap_or(true),
                workshop_dir,
                items,
                launches: Vec::new(),
                log: Vec::new(),
            }),
            dir,
            friends: scenario.friends,
        };
        fake.persist(&fake.lock());
        fake
    }

    fn normalize(spec: &ItemSpec, workshop_dir: &Path) -> Item {
        let id = id_string(&spec.id);
        let local = spec.local_timestamp.unwrap_or(now_s() - 3600);
        let mut item = Item {
            title: spec.title.clone().unwrap_or_else(|| format!("E2E Mod {id}")),
            on_download: spec.on_download.clone().unwrap_or_else(|| "install".into()),
            download_ms: spec.download_ms.unwrap_or(1500),
            workshop_timestamp: spec.workshop_timestamp.unwrap_or(local),
            state: 0,
            install: None,
            progress: None,
            in_flight: false,
            id,
        };
        if spec.subscribed != Some(false) {
            item.state |= SUBSCRIBED;
        }
        if spec.installed != Some(false) {
            item.state |= INSTALLED;
            item.install = Some((create_folder(workshop_dir, &item.id), local));
        }
        if spec.needs_update_flag {
            item.state |= NEEDS_UPDATE;
        }
        item
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `control.json`, written by the test, applied once and removed.
    fn apply_control(&self, inner: &mut Inner) {
        let path = self.dir.join("control.json");
        let Ok(text) = std::fs::read_to_string(&path) else { return };
        let _ = std::fs::remove_file(&path);
        let Ok(v) = serde_json::from_str::<Value>(&text) else { return };
        if let Some(up) = v.get("steamUp").and_then(Value::as_bool) {
            inner.steam_up = up;
        }
        if let Some(running) = v.get("dayzRunning").and_then(Value::as_bool) {
            inner.dayz_running = running;
        }
    }

    fn with<R>(&self, f: impl FnOnce(&mut Inner) -> R) -> R {
        let mut inner = self.lock();
        self.apply_control(&mut inner);
        f(&mut inner)
    }

    /// `fake-state.json`: what the tests read back (written via a rename so a
    /// reader never sees half a file).
    fn persist(&self, inner: &Inner) {
        let items: serde_json::Map<String, Value> = inner
            .items
            .values()
            .map(|i| {
                (
                    i.id.clone(),
                    json!({
                        "state": i.state,
                        "install": i.install.as_ref().map(|(f, t)| json!({ "folder": f, "timestamp": t })),
                        "workshopTimestamp": i.workshop_timestamp,
                        "inFlight": i.in_flight,
                    }),
                )
            })
            .collect();
        let state = json!({
            "steamUp": inner.steam_up,
            "dayzRunning": inner.dayz_running,
            "launches": inner.launches,
            "log": inner.log,
            "items": items,
        });
        let tmp = self.dir.join("fake-state.json.tmp");
        if std::fs::write(&tmp, state.to_string()).is_ok() {
            let _ = std::fs::rename(&tmp, self.dir.join("fake-state.json"));
        }
    }

    fn record(&self, inner: &mut Inner, method: &str, id: Option<&str>) {
        inner.log.push(json!({ "method": method, "id": id, "at": now_ms() }));
        self.persist(inner);
    }

    pub fn steam_up(&self) -> bool {
        self.with(|i| i.steam_up)
    }

    // -- the SteamClient surface ----------------------------------------------

    pub fn steam_id(&self) -> u64 {
        76_561_190_000_000_001
    }

    pub fn persona_name(&self) -> Option<String> {
        Some("E2E Survivor".into())
    }

    pub fn level(&self) -> i32 {
        10
    }

    pub fn friends_in_game(&self) -> Vec<crate::steam::FriendInGame> {
        self.friends.clone()
    }

    /// Fake friends have no avatar: the launcher shows their initial.
    pub fn friend_avatar(&self, _id: u64) -> Option<crate::steam::FriendAvatar> {
        None
    }

    pub fn is_steam_running(&self) -> bool {
        self.steam_up()
    }

    pub fn subscribed_items(&self) -> Result<Vec<u64>, String> {
        Ok(self.with(|i| {
            i.items
                .values()
                .filter(|it| it.state & SUBSCRIBED != 0)
                .filter_map(|it| it.id.parse().ok())
                .collect()
        }))
    }

    pub fn item_state(&self, id: u64) -> u32 {
        self.with(|i| i.items.get(&id.to_string()).map(|it| it.state).unwrap_or(0))
    }

    pub fn install_info(&self, id: u64) -> Option<(u64, String, u32)> {
        self.with(|i| {
            i.items
                .get(&id.to_string())
                .and_then(|it| it.install.clone())
                .map(|(folder, ts)| (ITEM_BYTES, folder, ts))
        })
    }

    pub fn download_info(&self, id: u64) -> Option<(u64, u64)> {
        self.with(|i| i.items.get(&id.to_string()).and_then(|it| it.progress))
    }

    pub fn download(self: &Arc<Self>, id: u64, high_priority: bool) -> bool {
        let id = id.to_string();
        let start = {
            let mut inner = self.lock();
            self.apply_control(&mut inner);
            let method = if high_priority { "download-high" } else { "download-background" };
            self.record(&mut inner, method, Some(&id));
            let Some(item) = inner.items.get_mut(&id) else {
                return false;
            };
            if item.on_download == "metadata-only" || item.in_flight {
                None
            } else {
                item.in_flight = true;
                item.state |= DOWNLOAD_PENDING;
                (item.on_download != "stall").then_some(item.download_ms)
            }
        };
        if let Some(download_ms) = start {
            let fake = Arc::clone(self);
            std::thread::spawn(move || fake.run_download(&id, download_ms));
        }
        self.persist(&self.lock());
        true
    }

    /// pending → downloading with progress in 5 steps → installed at the
    /// workshop version — the Electron fake's startDownload/finishDownload.
    fn run_download(&self, id: &str, download_ms: u64) {
        const STEPS: u64 = 5;
        let step = Duration::from_millis((download_ms / (STEPS + 1)).max(50));
        std::thread::sleep(step);
        {
            let mut inner = self.lock();
            if let Some(item) = inner.items.get_mut(id) {
                item.state = (item.state & !DOWNLOAD_PENDING) | DOWNLOADING;
                item.progress = Some((0, ITEM_BYTES));
            }
        }
        for n in 1..=STEPS {
            std::thread::sleep(step);
            let mut inner = self.lock();
            if let Some(item) = inner.items.get_mut(id) {
                item.progress = Some((ITEM_BYTES * n / STEPS, ITEM_BYTES));
            }
        }
        let mut inner = self.lock();
        let workshop_dir = inner.workshop_dir.clone();
        if let Some(item) = inner.items.get_mut(id) {
            let folder = item
                .install
                .as_ref()
                .map(|(f, _)| f.clone())
                .unwrap_or_else(|| create_folder(&workshop_dir, id));
            item.install = Some((folder, item.workshop_timestamp));
            item.state = (item.state | INSTALLED) & !(NEEDS_UPDATE | DOWNLOADING | DOWNLOAD_PENDING);
            item.progress = None;
            item.in_flight = false;
        }
        self.record(&mut inner, "download-finished", Some(id));
    }

    pub fn subscribe(&self, id: u64, _timeout: Duration) -> Result<bool, String> {
        let id = id.to_string();
        self.with(|inner| {
            let workshop_dir = inner.workshop_dir.clone();
            let item = inner.items.entry(id.clone()).or_insert_with(|| {
                Self::normalize(
                    &ItemSpec {
                        id: Value::String(id.clone()),
                        subscribed: Some(false),
                        installed: Some(false),
                        ..Default::default()
                    },
                    &workshop_dir,
                )
            });
            item.state |= SUBSCRIBED;
            self.record(inner, "subscribe", Some(&id));
        });
        Ok(true)
    }

    pub fn unsubscribe(&self, id: u64, _timeout: Duration) -> Result<bool, String> {
        let id = id.to_string();
        self.with(|inner| {
            if let Some(item) = inner.items.get_mut(&id) {
                item.state &= !SUBSCRIBED;
            }
            self.record(inner, "unsubscribe", Some(&id));
        });
        Ok(true)
    }

    pub fn get_items(&self, ids: &[u64], _timeout: Duration) -> Result<Vec<Option<Value>>, String> {
        let now = now_s();
        Ok(self.with(|inner| {
            ids.iter()
                .map(|id| {
                    let item = inner.items.get(&id.to_string());
                    Some(json!({
                        "publishedFileId": id.to_string(),
                        "title": item.map(|i| i.title.clone()).unwrap_or_else(|| format!("E2E Mod {id}")),
                        "description": "",
                        "timeCreated": now - 86_400 * 30,
                        "timeUpdated": item.map(|i| i.workshop_timestamp).unwrap_or(now),
                        "fileSize": ITEM_BYTES,
                        "tags": [],
                        "previewUrl": "",
                        "visibility": 0,
                        "banned": false,
                        "acceptedForUse": true,
                        "statistics": { "numSubscriptions": 0, "numFavorites": 0, "numFollowers": 0, "numUniqueWebsiteViews": 0 },
                    }))
                })
                .collect()
        }))
    }

    pub fn get_item(&self, id: u64, timeout: Duration) -> Result<Option<Value>, String> {
        Ok(self.get_items(&[id], timeout)?.into_iter().next().flatten())
    }

    // -- the game -------------------------------------------------------------

    /// Replaces spawning DayZ (or `steam -applaunch`); returns a fake pid.
    pub fn spawn_game(self: &Arc<Self>, command: &str, args: &[String], cwd: Option<&Path>) -> u32 {
        let (pid, runs) = {
            let mut inner = self.lock();
            inner.launches.push(json!({
                "command": command,
                "args": args,
                "cwd": cwd.map(|c| c.to_string_lossy().into_owned()),
                "at": now_ms(),
            }));
            self.persist(&inner);
            (40_000 + inner.launches.len() as u32, inner.dayz_runs_after_launch)
        };
        if runs {
            let fake = Arc::clone(self);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                let mut inner = fake.lock();
                inner.dayz_running = true;
                fake.persist(&inner);
            });
        }
        pid
    }
}

/// The machine probes, answered from the same fake world.
struct PlatformProbes(Arc<FakeSteam>);

impl PlatformFake for PlatformProbes {
    fn steam_installation(&self) -> SteamInstallation {
        let up = self.0.steam_up();
        SteamInstallation {
            kind: if up { SteamInstallType::Native } else { SteamInstallType::None },
            command: "steam".into(),
            supports_native_api: true,
            is_installed: true,
            is_running: up,
            install_path: Some("/fake/steam".into()),
        }
    }

    fn steam_running(&self) -> bool {
        self.0.steam_up()
    }

    fn dayz_running(&self) -> bool {
        self.0.with(|i| i.dayz_running)
    }

    fn kill_dayz(&self) {
        self.0.with(|i| i.dayz_running = false);
        self.0.persist(&self.0.lock());
    }
}
