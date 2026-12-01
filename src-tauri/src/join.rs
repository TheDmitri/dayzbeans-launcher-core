//! Port of the `join-server` handler and `launchDayZ` (dayz-launcher.ts).
//!
//! Order of operations is preserved exactly: Discord "connecting" → find exe →
//! (mods: ensure Steam, join phase, download+verify, junctions) → build args →
//! profile snapshot → assert gate → spawn → Discord "playing". On Linux the
//! game is started through `steam -applaunch` and the launcher exits ~2 s
//! later on its own thread to release the steamworks app-id lock.

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};

use launcher_core::dayz;
use launcher_core::platform;
use launcher_core::store::JsonStore;
use launcher_core::vdf::Edition;

use crate::appmods::{self, ModState, ModVerification, ServerMod};
use crate::discord::DiscordService;
use crate::AppState;

/// settings.hideDiscordServerDetails — the privacy flag every presence call honors.
pub fn hide_server(store: &JsonStore) -> bool {
    store.get("settings.hideDiscordServerDetails").and_then(|v| v.as_bool()).unwrap_or(false)
}

#[derive(Debug, Deserialize, Default, Clone)]
#[serde(rename_all = "camelCase", default)]
pub struct ServerModInput {
    #[serde(deserialize_with = "de_u64_lenient")]
    pub workshop_id: u64,
    #[serde(default)]
    pub name: String,
    /// Some renderers send `steamWorkshopId`; the launcher treats them the same.
    #[serde(alias = "steamWorkshopId")]
    pub steam_workshop_id: Option<u64>,
}

fn de_u64_lenient<'de, D>(d: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Num {
        U(u64),
        S(String),
    }
    Ok(match Option::<Num>::deserialize(d)? {
        Some(Num::U(v)) => v,
        Some(Num::S(s)) => s.parse().map_err(serde::de::Error::custom)?,
        None => 0,
    })
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ServerData {
    pub ip: String,
    pub port: u16,
    pub name: Option<String>,
    pub password: Option<String>,
    pub is_promoted: Option<bool>,
    pub description: Option<String>,
    pub trailer_url: Option<String>,
    pub banner_url: Option<String>,
    pub logo_url: Option<String>,
    pub cover_url: Option<String>,
    pub gallery_urls: Option<Vec<String>>,
    pub discord_url: Option<String>,
    pub website_url: Option<String>,
    pub mods: Option<Vec<ServerModInput>>,
    /// "stable" | "experimental"; absent = stable.
    pub edition: Option<String>,
    pub local_server_key: Option<String>,
}

impl ServerData {
    /// The ServerDataSchema bounds serde's defaults let through: an empty or
    /// argument-like ip, port 0, a localServerKey that is not a key.
    pub fn validate(&self) -> Result<(), &'static str> {
        if !launcher_core::limits::is_join_host(&self.ip) {
            return Err("ip must be a host name or an IPv4/IPv6 address");
        }
        if self.port == 0 {
            return Err("port must be 1-65535");
        }
        if let Some(k) = &self.local_server_key {
            if !launcher_core::limits::is_local_server_key(k) {
                return Err("localServerKey must be a local server key");
            }
        }
        if !matches!(self.edition.as_deref(), None | Some("stable") | Some("experimental")) {
            return Err("edition must be stable or experimental");
        }
        Ok(())
    }

    fn edition(&self) -> Edition {
        match self.edition.as_deref() {
            Some("experimental") => Edition::Experimental,
            _ => Edition::Stable,
        }
    }

    /// Premium = promoted, or any owner-editable field filled (Discord parity).
    fn is_premium(&self) -> bool {
        self.is_promoted == Some(true)
            || self.description.is_some()
            || self.trailer_url.is_some()
            || self.banner_url.is_some()
            || self.logo_url.is_some()
            || self.cover_url.is_some()
            || self.gallery_urls.as_ref().map(|g| !g.is_empty()).unwrap_or(false)
            || self.discord_url.is_some()
            || self.website_url.is_some()
    }

    fn mods(&self) -> Vec<ServerMod> {
        self.mods
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(|m| ServerMod {
                workshop_id: if m.workshop_id != 0 { m.workshop_id } else { m.steam_workshop_id.unwrap_or(0) },
                name: m.name,
            })
            .collect()
    }
}

/// Build the -connect/… argv the exe or `steam -applaunch` gets.
/// Passwords only ever enter `args` — never a log line. The shared
/// `extra_launch_args` builds everything after -mod (password resolution,
/// custom params, profile name/path, window/intro/pause flags).
fn build_args(store: &JsonStore, data: &ServerData, mod_entries: &[String]) -> Vec<String> {
    let mut args = vec![format!("-connect={}", data.ip), format!("-port={}", data.port)];
    if !mod_entries.is_empty() {
        args.push(format!("-mod={}", mod_entries.join(";")));
    }
    args.extend(dayz::extra_launch_args(store, data.password.as_deref()));
    args
}

fn redact_args(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            if a.starts_with("-password=") {
                "-password=***".to_string()
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `steam -applaunch` does not hand our argv to the game as-is: Steam joins it
/// into one command line that the game (under Proton, with Windows rules)
/// splits again. A space splits a value into a stray argument, a quote or a
/// leading `-` can smuggle in one of its own. Whether Steam preserves quoting
/// on that path is unverified, so such values are refused, not quoted.
fn applaunch_arg_problem(args: &[String]) -> Option<String> {
    let unsafe_value = |v: &str| {
        v.starts_with('-') || v.chars().any(|c| c.is_whitespace() || c == '"' || c == '\'')
    };
    for a in args {
        if let Some(pw) = a.strip_prefix("-password=") {
            if unsafe_value(pw) {
                return Some(
                    "This server password cannot be passed to DayZ through Steam on Linux: it contains spaces or quotes, or starts with '-'."
                        .into(),
                );
            }
        } else if let Some(name) = a.strip_prefix("-name=") {
            if unsafe_value(name) {
                return Some(
                    "Your profile name cannot be passed to DayZ through Steam on Linux: remove spaces and quotes (and a leading '-') in Settings."
                        .into(),
                );
            }
        } else if a.chars().any(|c| c.is_whitespace() || c == '"') {
            return Some(format!(
                "The launch parameter \"{a}\" cannot be passed to DayZ through Steam on Linux: it contains spaces or quotes. Change it in Settings."
            ));
        }
    }
    None
}

/// The join was cancelled (`cancel-join-process`) — checked between steps.
fn check_cancelled(state: &AppState) -> Result<(), String> {
    if state.mods.cancelled.load(Ordering::SeqCst) {
        return Err("Join process cancelled".into());
    }
    Ok(())
}

pub struct LaunchResult {
    pub pid: u32,
    /// Linux launches must quit the launcher ~2 s after spawn.
    pub launcher_should_quit: bool,
}

/// `launchDayZ` — build args, gate, spawn. Returns the spawned pid.
pub fn launch_dayz(
    _app: &AppHandle,
    state: &AppState,
    data: &ServerData,
    verification: Option<&ModVerification>,
    link_failures: &[appmods::ModLinkFailure],
) -> Result<LaunchResult, String> {
    let edition = data.edition();
    let exe = dayz::find_dayz_executable(&state.store, edition).ok_or_else(|| {
        match edition {
            Edition::Experimental => {
                "DayZ Experimental is not installed. Install it through Steam to join this server."
            }
            Edition::Stable => "DayZ executable not found. Please set the path in settings.",
        }
        .to_string()
    })?;

    check_cancelled(state)?;

    let mods = data.mods();
    let mut mod_entries: Vec<String> = Vec::new();
    // Resolved once and handed to the gate below: a second scan of !dzbl can
    // answer with a different name for the same workshop id, which would let
    // the gate pass on folders the engine was never told about.
    let mut link_names: HashMap<String, String> = HashMap::new();

    if !mods.is_empty() {
        if platform::is_linux() {
            // "@id" symlinks live in the DayZ root; resolve sources via Steam
            // install info first (it is the authoritative location).
            let workshop_root = verification.map(|v| v.workshop_root.clone()).or_else(|| {
                let p = platform::actual_dayz_workshop_path(platform::detect_steam_installation().kind);
                p.exists().then_some(p)
            });
            let folders = verification.map(|v| &v.folders);
            if let Some(root) = workshop_root {
                let _ = appmods::create_workshop_id_symlinks(
                    &state.steam,
                    &root,
                    &mods,
                    &exe,
                    folders,
                );
            }
            mod_entries.push(
                mods.iter()
                    .map(|m| format!("@{}", m.workshop_id))
                    .collect::<Vec<_>>()
                    .join(";"),
            );
        } else {
            link_names = appmods::windows_mod_link_names(&mods, &exe);
            mod_entries.push(
                mods.iter()
                    .map(|m| {
                        let id = m.workshop_id.to_string();
                        // Falls back to the name the gate checks for, never to
                        // an empty one: `-mod=!dzbl\` would reach the engine.
                        let name = link_names
                            .get(&id)
                            .cloned()
                            .unwrap_or_else(|| platform::build_mod_link_name(&m.name, &id));
                        format!("!dzbl\\{name}")
                    })
                    .collect::<Vec<_>>()
                    .join(";"),
            );
        }
    }

    // Non-Workshop folders of a local server, if the player chose to load them.
    if let Some(key) = &data.local_server_key {
        if !key.is_empty() {
            let folders =
                appmods::resolve_local_server_mods(&state.mods, key, &data.ip, data.port)?;
            if !folders.is_empty() {
                mod_entries.extend(appmods::link_local_server_mods(&state.mods, &folders, &exe)?);
            }
        }
    }

    let args = build_args(&state.store, data, &mod_entries);
    if platform::is_linux() {
        if let Some(problem) = applaunch_arg_problem(&args) {
            return Err(problem);
        }
    }

    // Profile snapshot before the game writes (drift detection).
    dayz::record_profile_snapshot(&state.store);

    // The only gate that proves preparation worked.
    if !mods.is_empty() {
        appmods::assert_mods_ready_to_launch(
            &state.steam,
            &state.store,
            &mods,
            &exe,
            &verification.map(|v| v.skipped.clone()).unwrap_or_default(),
            link_failures,
            &link_names,
        )?;
    }

    check_cancelled(state)?;
    // Kill any running DayZ only once nothing else can fail: this used to run
    // before the links and the gate, so a join that failed validation had
    // already killed the client the player was in. Electron killed at the top
    // of launchDayZ; moving it here deliberately diverges — the success path
    // (gate passed → kill → 300 ms → spawn) is identical.
    if platform::is_windows() {
        platform::kill_dayz_processes();
        std::thread::sleep(Duration::from_millis(300));
    }
    // To the log, not just stderr: a packaged Windows build has no console, so
    // these two lines went nowhere in every real install. They are the only
    // record of what the engine was actually told — which settings like
    // `-window` reached it, and which did not — and answering "it started
    // windowed and I never asked for that" needs them. redact_args keeps the
    // server password out, the same way the stderr copy always did.
    crate::handlers::log_to_file(&state, &format!("Launching DayZ: {}", exe.display()));
    crate::handlers::log_to_file(&state, &format!("Arguments: {}", redact_args(&args)));
    eprintln!("Launching DayZ: {}", exe.display());
    eprintln!("Arguments: {}", redact_args(&args));

    let pid = spawn_dayz(&exe, &args, edition)?;
    Ok(LaunchResult {
        pid,
        launcher_should_quit: platform::is_linux(),
    })
}

fn spawn_dayz(exe: &Path, args: &[String], edition: Edition) -> Result<u32, String> {
    // e2e: record the launch the real code would make, start nothing.
    #[cfg(debug_assertions)]
    if let Some(fake) = crate::e2e::fake_steam() {
        let (command, argv): (String, Vec<String>) = if platform::is_linux() {
            let head = ["-applaunch".to_string(), edition.app_id().to_string(), "-nolauncher".to_string()];
            ("steam".into(), head.into_iter().chain(args.iter().cloned()).collect())
        } else {
            (exe.to_string_lossy().into_owned(), args.to_vec())
        };
        return Ok(fake.spawn_game(&command, &argv, exe.parent()));
    }
    if platform::is_linux() {
        // steam -applaunch <appId> -nolauncher <args> — Steam sets up Proton.
        let app_id = edition.app_id().to_string();
        let install = platform::detect_steam_installation();
        let steam_args: Vec<String> = std::iter::once("-applaunch".to_string())
            .chain(std::iter::once(app_id))
            .chain(std::iter::once("-nolauncher".to_string()))
            .chain(args.iter().cloned())
            .collect();

        let mut cmd = if install.kind == platform::SteamInstallType::Flatpak {
            let mut c = Command::new("flatpak-spawn");
            c.arg("--host");
            if let Some(uid) = platform::current_uid() {
                c.arg(format!("--env=XDG_RUNTIME_DIR=/run/user/{uid}"));
                c.arg(format!("--env=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/{uid}/bus"));
            }
            for k in ["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY"] {
                if let Ok(v) = std::env::var(k) {
                    if !v.trim().is_empty() {
                        c.arg(format!("--env={k}={v}"));
                    }
                }
            }
            c.arg("flatpak").arg("run").arg("com.valvesoftware.Steam").args(&steam_args);
            c
        } else {
            let mut c = Command::new("steam");
            c.args(&steam_args);
            c
        };
        // Steam may be started by this call: it must not inherit the AppImage
        // runtime, and it must outlive the launcher's post-launch quit
        // (Electron spawned it `detached`).
        if let Ok(appdir) = std::env::var("APPDIR") {
            for (k, v) in platform::appimage_env_scrub(std::env::vars(), &appdir) {
                match v {
                    Some(v) => cmd.env(k, v),
                    None => cmd.env_remove(k),
                };
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        crate::scrub_graphics_quirks(&mut cmd);
        cmd.env_remove("SteamAppId")
            .env_remove("SteamGameId")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|c| c.id())
            .map_err(|e| format!("Failed to launch via Steam: {e}"))
    } else {
        Command::new(exe)
            .args(args)
            .current_dir(exe.parent().unwrap_or(Path::new("")))
            // The launcher's own app id is not the game's business.
            .env_remove("SteamAppId")
            .env_remove("SteamGameId")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|c| c.id())
            .map_err(|e| format!("Failed to launch DayZ: {e}"))
    }
}

/// Holds `join_active` for one join, and the Steam download queue while mods
/// are awaited. Released in Drop so an early return or a panic cannot leave
/// the sweep paused or a second join locked out.
struct JoinGuard<'a> {
    state: &'a AppState,
    holds_queue: bool,
}

impl<'a> JoinGuard<'a> {
    fn acquire(state: &'a AppState) -> Option<Self> {
        state
            .join_active
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()?;
        Some(Self { state, holds_queue: false })
    }

    /// Own the Steam download queue while we wait on it.
    fn hold_queue(&mut self) {
        if !self.holds_queue {
            self.state.mods.join_count.fetch_add(1, Ordering::SeqCst);
            self.holds_queue = true;
        }
    }
}

impl Drop for JoinGuard<'_> {
    fn drop(&mut self) {
        if self.holds_queue {
            self.state.mods.join_count.fetch_sub(1, Ordering::SeqCst);
            *self.state.mods.sweep_wake.lock().unwrap_or_else(|e| e.into_inner()) =
                std::time::Instant::now();
        }
        self.state.join_active.store(false, Ordering::SeqCst);
    }
}

/// The `join-server` IPC handler. Runs the whole flow on a blocking thread —
/// waits can take minutes and must not stall the command pool.
pub fn join_server(app: AppHandle, data: ServerData) -> Value {
    let state = app.state::<AppState>();
    let discord = app.state::<DiscordService>();
    let Some(mut guard) = JoinGuard::acquire(&state) else {
        crate::handlers::log_to_file(&state, "Join refused: a join is already in progress");
        return json!({ "success": false, "error": "A join is already in progress" });
    };
    // Reset once, here: a cancel from an earlier join must not stop this one,
    // and a cancel during this one must stick until it ends.
    state.mods.cancelled.store(false, Ordering::SeqCst);
    let server_label = data
        .name
        .clone()
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| format!("{}:{}", data.ip, data.port));
    let premium = data.is_premium();
    let mods = data.mods();
    // In the app log: a join that never reaches DayZ used to leave no trace there.
    // `mods: []` is vanilla; an absent mods field is a payload regression (the
    // BUG-007 class: a modded server joined modless gets kicked in-game with
    // nothing in the launcher to notice) — the log has to tell the two apart
    // after the fact.
    let mods_note = match data.mods.as_ref().map(Vec::len) {
        Some(n) => format!("{n} mods"),
        None => "no mods field in the payload (joined as vanilla)".to_string(),
    };
    crate::handlers::log_to_file(
        &state,
        &format!("Join started: {}:{} with {mods_note}", data.ip, data.port),
    );

    discord.set_connecting(&server_label, &data.ip, data.port, premium, hide_server(&state.store));

    let result = (|| -> Result<u32, String> {
        let exe = dayz::find_dayz_executable(&state.store, data.edition()).ok_or_else(|| {
            let _ = discord.set_browsing(hide_server(&state.store));
            match data.edition() {
                Edition::Experimental => {
                    "DayZ Experimental is not installed. Install it through Steam to join this server."
                        .to_string()
                }
                Edition::Stable => {
                    "DayZ executable not found. Please set the path in settings.".to_string()
                }
            }
        })?;

        let mut verification: Option<ModVerification> = None;
        let mut link_failures: Vec<appmods::ModLinkFailure> = Vec::new();
        if !mods.is_empty() {
            if !state.steam.ensure_initialized() {
                let _ = discord.set_browsing(hide_server(&state.store));
                return Err("Steam is not running. Cannot join server with mods.".into());
            }
            let _ = app.emit("mod-download-status", json!({ "status": "Starting join process..." }));
            discord.set_downloading(mods.len() as u32, None, &server_label, &data.ip, data.port, premium, hide_server(&state.store));

            guard.hold_queue();

            let v = appmods::download_and_verify_mods(&app, &state.steam, &state.store, &state.mods, &mods)?;
            crate::handlers::log_to_file(&state, "Join: mods verified, linking");
            let (_, failures) = appmods::create_mod_junctions(&state.mods, &v, &mods, &exe)?;
            check_cancelled(&state)?;
            // Logged as they happen: the gate reports them too, but a launch
            // that then succeeds used to leave no trace of a link that failed.
            for f in &failures {
                crate::handlers::log_to_file(
                    &state,
                    &format!("Mod link failed: {} ({}) — {}", f.name, f.workshop_id, f.error),
                );
            }
            link_failures = failures;
            let _ = app.emit(
                "mod-download-status",
                json!({ "status": format!("Created {} mod junctions. Launching DayZ...", mods.len()) }),
            );
            verification = Some(v);
        }

        let launch = launch_dayz(&app, &state, &data, verification.as_ref(), &link_failures)?;
        if launch.launcher_should_quit {
            // Electron did setTimeout(app.quit, 2000) right after spawn: give
            // `steam -applaunch` a beat to take the app-id lock, then exit so
            // the still-running launcher can't make DayZ report "already
            // running". Not deferred to the 30 s deep-sleep poll — that was
            // far too late. Skipped under self-test like Electron's e2e flag.
            if std::env::var_os("DZL_SELF_TEST").is_none() && !crate::e2e_active() {
                let app2 = app.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(2));
                    app2.exit(0);
                });
            }
        }
        Ok(launch.pid)
    })();

    drop(guard);

    match result {
        Ok(pid) => {
            crate::handlers::log_to_file(&state, &format!("Join: DayZ launched (pid {pid})"));
            discord.set_playing(&server_label, &data.ip, data.port, premium, hide_server(&state.store), None, None);
            json!({ "success": true, "message": "DayZ is launching with all required mods.", "pid": pid })
        }
        Err(e) => {
            crate::handlers::log_to_file(&state, &format!("Join failed: {e}"));
            let _ = discord.set_browsing(hide_server(&state.store));
            let _ = app.emit("mod-download-status", json!({ "status": format!("Error: {e}"), "error": e }));
            json!({ "success": false, "error": e })
        }
    }
}

/// `cancel-join-process` — the wait loops poll `ModState::cancelled`.
pub fn cancel_join(state: &ModState) -> Value {
    state.cancelled.store(true, Ordering::SeqCst);
    json!({ "success": true })
}

/// The DayZ `profiles` directory snapshot hook — thin wrapper for the module.
#[allow(dead_code)]
pub fn record_profile_snapshot(store: &JsonStore) {
    dayz::record_profile_snapshot(store);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn applaunch_refuses_values_steam_would_resplit() {
        assert_eq!(applaunch_arg_problem(&args(&["-connect=1.2.3.4", "-password=hunter2", "-name=Bean"])), None);
        assert!(applaunch_arg_problem(&args(&["-password=two words"])).is_some());
        assert!(applaunch_arg_problem(&args(&["-password=-connect=evil"])).is_some());
        assert!(applaunch_arg_problem(&args(&["-name=a\"b"])).is_some());
        assert!(applaunch_arg_problem(&args(&["-name=-mod=x"])).is_some());
        assert!(applaunch_arg_problem(&args(&["-profiles=/home/me/My Profiles"])).is_some());
        // The message never echoes a password.
        let msg = applaunch_arg_problem(&args(&["-password=se cret"])).unwrap();
        assert!(!msg.contains("se cret"));
    }
}
