//! Port of `src/electron/platform-utils.ts`: Steam/DayZ path discovery, process
//! detection and link creation. The pure pieces are testable; the ones that
//! touch the fs or spawn take injected roots where that helps testing.

use crate::process::NoWindow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::vdf::{self, Edition};

pub fn sep() -> char {
    if cfg!(windows) {
        '\\'
    } else {
        '/'
    }
}

pub fn is_windows() -> bool {
    cfg!(windows)
}
pub fn is_linux() -> bool {
    cfg!(target_os = "linux")
}
pub fn is_mac() -> bool {
    cfg!(target_os = "macos")
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Steam paths
// ---------------------------------------------------------------------------

/// The default Steam install dir candidates, best first. Mirrors
/// getDefaultSteamPath(): first hit wins, else the first guess.
pub fn default_steam_path() -> PathBuf {
    let home = home_dir();
    #[cfg(windows)]
    {
        let pf86 = std::env::var("PROGRAMFILES(X86)")
            .unwrap_or_else(|_| "C:\\Program Files (x86)".into());
        let pf = std::env::var("PROGRAMFILES").unwrap_or_else(|_| "C:\\Program Files".into());
        let w6432 = std::env::var("ProgramW6432").unwrap_or_else(|_| pf.clone());
        let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        let mut paths = vec![
            PathBuf::from(&pf86).join("Steam"),
            PathBuf::from(&pf).join("Steam"),
            PathBuf::from(&w6432).join("Steam"),
            PathBuf::from(&drive).join("\\Steam"),
        ];
        for d in ["D:", "E:", "F:", "G:"] {
            paths.push(PathBuf::from(d).join("\\Steam"));
            paths.push(PathBuf::from(d).join("\\Games\\Steam"));
            paths.push(PathBuf::from(d).join("\\Program Files (x86)\\Steam"));
        }
        for p in &paths {
            if p.join("steam.exe").exists() {
                return p.clone();
            }
        }
        for p in &paths {
            if p.exists() {
                return p.clone();
            }
        }
        return paths.into_iter().next().unwrap();
    }
    #[cfg(target_os = "linux")]
    {
        let paths = [
            home.join(".steam/steam"),
            home.join(".local/share/Steam"),
            home.join(".steam"),
        ];
        for p in &paths {
            if p.exists() {
                return p.clone();
            }
        }
        return paths[0].clone();
    }
    #[cfg(target_os = "macos")]
    {
        return home.join("Library/Application Support/Steam");
    }
}

pub fn steam_apps_path(steam: &Path) -> PathBuf {
    steam.join("steamapps")
}

/// Workshop content dir for DayZ inside one Steam library.
pub fn dayz_workshop_path_in(library: &Path) -> PathBuf {
    steam_apps_path(library)
        .join("workshop")
        .join("content")
        .join(vdf::DAYZ_APP_ID)
}

/// Flatpak Steam's workshop dir (Linux only).
pub fn dayz_workshop_path_flatpak() -> Option<PathBuf> {
    if !is_linux() {
        return None;
    }
    let p = home_dir().join(
        ".var/app/com.valvesoftware.Steam/.local/share/Steam/steamapps/workshop/content/221100",
    );
    p.exists().then_some(p)
}

/// Every Steam library root Steam knows about, primary first, deduped.
/// `steamapps/libraryfolders.vdf` (or the legacy `config/` one) lists them.
pub fn steam_library_paths(primary: &Path) -> Vec<PathBuf> {
    let mut roots = vec![primary.to_path_buf()];
    for vdf_path in [
        primary.join("steamapps/libraryfolders.vdf"),
        primary.join("config/libraryfolders.vdf"),
    ] {
        if let Ok(text) = std::fs::read_to_string(&vdf_path) {
            roots.extend(
                vdf::parse_library_folders_vdf(&text, sep())
                    .into_iter()
                    .map(PathBuf::from),
            );
        }
    }
    let mut seen = HashSet::new();
    roots
        .into_iter()
        .filter(|r| r.is_absolute())
        .filter(|r| {
            seen.insert(match r.canonicalize() {
                Ok(c) => c,
                Err(_) => r.clone(),
            })
        })
        .collect()
}

/// Every plausible DayZ workshop content dir, most likely first.
pub fn dayz_workshop_candidates(install_type: SteamInstallType) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if install_type == SteamInstallType::Flatpak {
        if let Some(p) = dayz_workshop_path_flatpak() {
            candidates.push(p);
        }
    }
    // Every library of every Steam install (registry path included), not just
    // the hard-coded default: a Steam on D:\Programmes\Steam found zero mods.
    for lib in all_steam_libraries() {
        candidates.push(dayz_workshop_path_in(&lib));
    }
    // Still offered when nothing exists yet, for callers that mkdir.
    for lib in steam_library_paths(&default_steam_path()) {
        candidates.push(dayz_workshop_path_in(&lib));
    }
    if let Some(p) = dayz_workshop_path_flatpak() {
        candidates.push(p);
    }
    let mut seen = HashSet::new();
    candidates
        .into_iter()
        .filter(|c| seen.insert(c.clone()))
        .collect()
}

/// First workshop dir that exists; else the best guess for callers that mkdir.
pub fn actual_dayz_workshop_path(install_type: SteamInstallType) -> PathBuf {
    let candidates = dayz_workshop_candidates(install_type);
    candidates
        .iter()
        .find(|c| c.exists())
        .cloned()
        .or_else(|| candidates.first().cloned())
        .unwrap_or_else(|| dayz_workshop_path_in(&default_steam_path()))
}

/// The workshop root actually holding this mod, or None.
pub fn resolve_workshop_root_for_mod(
    install_type: SteamInstallType,
    workshop_id: &str,
) -> Option<PathBuf> {
    if !crate::workshop::is_workshop_id(workshop_id) {
        return None;
    }
    dayz_workshop_candidates(install_type)
        .into_iter()
        .find(|c| c.join(workshop_id).exists())
}

/// True when a folder named `workshop_id` sits under any known workshop dir.
pub fn is_mod_installed_on_disk(install_type: SteamInstallType, workshop_id: &str) -> bool {
    resolve_workshop_root_for_mod(install_type, workshop_id).is_some()
}

/// Every directory name under each workshop content dir (mods on disk).
pub fn installed_mods_from_disk(install_type: SteamInstallType) -> Vec<String> {
    let mut found = HashSet::new();
    for dir in dayz_workshop_candidates(install_type) {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                found.insert(e.file_name().to_string_lossy().into_owned());
            }
        }
    }
    found.into_iter().collect()
}

// ---------------------------------------------------------------------------
// Steam install + process detection
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SteamInstallType {
    Native,
    Flatpak,
    None,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SteamInstallation {
    #[serde(rename = "type")]
    pub kind: SteamInstallType,
    pub command: String,
    pub supports_native_api: bool,
    pub is_installed: bool,
    pub is_running: bool,
    pub install_path: Option<String>,
}

/// Process names that count as "Steam" per platform.
pub fn steam_process_names() -> &'static [&'static str] {
    if is_windows() {
        &["steam.exe"]
    } else if is_mac() {
        &["Steam"]
    } else {
        &["steam", "Steam", "com.valvesoftware.Steam"]
    }
}

/// PIDs whose comm name or (for a reverse-DNS name) cmdline matches.
fn pids_matching(name: &str) -> Vec<u32> {
    let mut pids = Vec::new();
    #[cfg(target_os = "linux")]
    {
        if let Ok(entries) = std::fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                    continue;
                };
                if pid == std::process::id() {
                    continue;
                }
                let comm = std::fs::read_to_string(entry.path().join("comm"))
                    .map(|s| s.trim_end().to_string())
                    .unwrap_or_default();
                let cmdline = std::fs::read_to_string(entry.path().join("cmdline"))
                    .map(|s| s.replace('\0', " ").trim_end().to_string())
                    .unwrap_or_default();
                // `-x` for plain names, `-f` for reverse-DNS / path-bearing ones.
                let hit = if name.contains('.') || name.contains('/') {
                    cmdline.contains(name)
                } else {
                    comm == name
                        || cmdline
                            .split_whitespace()
                            .next()
                            .and_then(|c| Path::new(c).file_name())
                            .map(|f| f.to_string_lossy() == name)
                            .unwrap_or(false)
                };
                if hit {
                    pids.push(pid);
                }
            }
        }
    }
    #[cfg(windows)]
    {
        if let Ok(out) = Command::new("tasklist").no_window()
            .args(["/FI", &format!("IMAGENAME eq {name}"), "/FO", "CSV", "/NH"])
            .output()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                let l = line.trim();
                if l.to_lowercase().starts_with(&format!("\"{}\"", name.to_lowercase())) {
                    if let Some(field) = l.split("\",\"").nth(1) {
                        if let Ok(pid) = field.trim_end_matches('"').parse::<u32>() {
                            pids.push(pid);
                        }
                    }
                }
            }
        }
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = name;
        if let Ok(out) = Command::new("pgrep").no_window().args(["-x", name]).output() {
            let text = String::from_utf8_lossy(&out.stdout);
            pids.extend(text.lines().filter_map(|l| l.trim().parse::<u32>().ok()));
        }
    }
    pids
}

pub fn is_process_running(name: &str) -> bool {
    !pids_matching(name).is_empty()
}

pub fn is_steam_running() -> bool {
    #[cfg(debug_assertions)]
    if let Some(f) = test_fake() {
        return f.steam_running();
    }
    steam_process_names().iter().any(|n| is_process_running(n))
}

/// DayZ process names per platform.
pub fn dayz_process_names() -> &'static [&'static str] {
    if is_windows() {
        &["DayZ_BE.exe", "DayZ_x64.exe", "DayZ.exe"]
    } else {
        &["DayZ_BE.exe", "DayZ_x64.exe", "DayZ.exe", "DayZ"]
    }
}

/// PIDs of real DayZ game processes. On Linux only Wine/Proton cmdlines count —
/// a plain `DayZ` comm match would also catch the launcher itself, whose path
/// contains the word.
pub fn dayz_pids() -> Vec<u32> {
    let mut pids = Vec::new();
    #[cfg(target_os = "linux")]
    {
        if let Ok(entries) = std::fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                    continue;
                };
                if pid == std::process::id() {
                    continue;
                }
                let cmdline = std::fs::read_to_string(entry.path().join("cmdline"))
                    .map(|s| s.replace('\0', " ").to_lowercase())
                    .unwrap_or_default();
                if cmdline.is_empty() {
                    continue;
                }
                let is_wine = cmdline.contains("wine") || cmdline.contains("proton");
                let is_dayz = cmdline.contains("dayz_be.exe")
                    || cmdline.contains("dayz_x64.exe")
                    || cmdline.contains("dayz.exe");
                if is_wine && is_dayz {
                    pids.push(pid);
                }
            }
        }
    }
    #[cfg(windows)]
    {
        for name in dayz_process_names() {
            pids.extend(pids_matching(name));
        }
    }
    #[cfg(target_os = "macos")]
    {
        for name in dayz_process_names() {
            pids.extend(pids_matching(name));
        }
    }
    pids
}

pub fn is_dayz_running() -> bool {
    #[cfg(debug_assertions)]
    if let Some(f) = test_fake() {
        return f.dayz_running();
    }
    !dayz_pids().is_empty()
}

pub fn kill_dayz_processes() -> u32 {
    #[cfg(debug_assertions)]
    if let Some(f) = test_fake() {
        f.kill_dayz();
        return 0;
    }
    let mut killed = 0;
    for pid in dayz_pids() {
        let ok = {
            #[cfg(unix)]
            {
                Command::new("kill").no_window()
                    .args(["-9", &pid.to_string()])
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false)
            }
            #[cfg(windows)]
            {
                Command::new("taskkill").no_window()
                    .args(["/F", "/PID", &pid.to_string()])
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false)
            }
        };
        if ok {
            killed += 1;
        }
    }
    killed
}

/// Steam install detection — the `detectSteamInstallation` port. On Linux,
/// Flatpak gets its own type; elsewhere it's native-or-none. Windows registry
/// probing uses `reg query` (no crate dep needed for three reads).
pub fn detect_steam_installation() -> SteamInstallation {
    #[cfg(debug_assertions)]
    if let Some(f) = test_fake() {
        return f.steam_installation();
    }
    #[cfg(target_os = "linux")]
    {
        // Inside the Flatpak sandbox Steam is definitionally the Flatpak one.
        if Path::new("/.flatpak-info").exists() {
            return SteamInstallation {
                kind: SteamInstallType::Flatpak,
                command: "flatpak run com.valvesoftware.Steam".into(),
                supports_native_api: true,
                is_installed: true,
                is_running: true,
                install_path: None,
            };
        }
        let flatpak_installed = Command::new("flatpak").no_window()
            .arg("list")
            .output()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout).contains("com.valvesoftware.Steam")
            })
            .unwrap_or(false);
        if flatpak_installed {
            let running = is_steam_running();
            return SteamInstallation {
                kind: SteamInstallType::Flatpak,
                command: "flatpak run com.valvesoftware.Steam".into(),
                supports_native_api: running,
                is_installed: true,
                is_running: running,
                install_path: None,
            };
        }
        let running = is_process_running("steam");
        let path = steam_install_path();
        return SteamInstallation {
            kind: if running || path.is_some() {
                SteamInstallType::Native
            } else {
                SteamInstallType::None
            },
            command: "steam".into(),
            supports_native_api: running,
            is_installed: path.is_some(),
            is_running: running,
            install_path: path.map(|p| p.to_string_lossy().into_owned()),
        };
    }
    #[cfg(not(target_os = "linux"))]
    {
        let path = steam_install_path();
        let running = is_steam_running();
        SteamInstallation {
            kind: if running || path.is_some() {
                SteamInstallType::Native
            } else {
                SteamInstallType::None
            },
            command: if is_windows() { "steam.exe" } else { "steam" }.into(),
            supports_native_api: running,
            is_installed: path.is_some(),
            is_running: running,
            install_path: path.map(|p| p.to_string_lossy().into_owned()),
        }
    }
}

/// Steam install path: registry first on Windows, else the default probe.
pub fn steam_install_path() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Some(p) = read_windows_steam_registry() {
            return Some(p);
        }
    }
    let p = default_steam_path();
    p.exists().then_some(p)
}

/// The data of `value` in one `reg query` output. `REG_*` type names aren't
/// localized, so the type token is what the data starts after.
///
/// The data is taken verbatim: splitting the line into words and rejoining
/// them with single spaces collapsed any run of spaces inside the path, so a
/// Steam at `D:\My  Games\Steam` came back as a directory that does not exist
/// and the caller fell through to guessing.
#[cfg(any(windows, test))]
pub(crate) fn parse_reg_output(text: &str, value: &str) -> Option<String> {
    for line in text.lines() {
        let l = line.trim();
        if !l.to_ascii_lowercase().starts_with(&value.to_ascii_lowercase()) {
            continue;
        }
        // "<name>  REG_SZ  <data>"
        let Some(type_at) = l.find("REG_") else { continue };
        let rest = &l[type_at..];
        let Some(gap) = rest.find(char::is_whitespace) else { continue };
        let data = rest[gap..].trim_start_matches([' ', '\t']).trim_end();
        if !data.is_empty() {
            return Some(data.to_string());
        }
    }
    None
}

/// One registry value, through the API first.
///
/// `reg query` prints in the console code page while its output is decoded as
/// UTF-8, so a Steam under `D:\Jeux\Stéam` came back with a replacement character
/// where the accent was, the path did not exist, and discovery fell through to
/// guessing — for a launcher whose players are largely French, German and Spanish,
/// that is an ordinary install, not an exotic one. The API hands back the UTF-16
/// the registry actually stores.
///
/// `reg query` is kept behind it: it still answers where the API cannot (a
/// redirected hive, a policy that denies the open), and it is the path the parser
/// tests cover.
#[cfg(windows)]
fn reg_query(key: &str, value: &str) -> Option<String> {
    if let Some(v) = reg_query_api(key, value) {
        return Some(v);
    }
    let out = Command::new("reg").no_window()
        .args(["query", key, "/v", value])
        .output()
        .ok()?;
    parse_reg_output(&String::from_utf8_lossy(&out.stdout), value)
}

/// The same read through the Win32 registry API, free of any code page.
#[cfg(windows)]
fn reg_query_api(key: &str, value: &str) -> Option<String> {
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ};
    use winreg::RegKey;

    let (root, subkey) = key
        .split_once('\\')
        .map(|(r, s)| (r.to_ascii_uppercase(), s))?;
    let hive = match root.as_str() {
        "HKEY_CURRENT_USER" | "HKCU" => HKEY_CURRENT_USER,
        "HKEY_LOCAL_MACHINE" | "HKLM" => HKEY_LOCAL_MACHINE,
        _ => return None,
    };
    let data: String = RegKey::predef(hive)
        .open_subkey_with_flags(subkey, KEY_READ)
        .ok()?
        .get_value(value)
        .ok()?;
    let data = data.trim();
    (!data.is_empty()).then(|| data.to_string())
}

/// Windows: HKCU before HKLM, per-user installs only write HKCU.
#[cfg(windows)]
fn read_windows_steam_registry() -> Option<PathBuf> {
    for (key, value) in [
        ("HKEY_CURRENT_USER\\SOFTWARE\\Valve\\Steam", "SteamPath"),
        ("HKEY_CURRENT_USER\\SOFTWARE\\Valve\\Steam", "InstallPath"),
        ("HKEY_LOCAL_MACHINE\\SOFTWARE\\WOW6432Node\\Valve\\Steam", "InstallPath"),
        ("HKEY_LOCAL_MACHINE\\SOFTWARE\\Valve\\Steam", "InstallPath"),
    ] {
        if let Some(raw) = reg_query(key, value) {
            let p = PathBuf::from(raw.replace('/', "\\"));
            if p.exists() {
                return Some(p);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// DayZ install discovery
// ---------------------------------------------------------------------------

/// Steam roots worth reading libraryfolders.vdf from, existing only.
fn steam_root_candidates() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    #[cfg(windows)]
    if let Some(p) = read_windows_steam_registry() {
        roots.push(p);
    }
    roots.push(default_steam_path());
    #[cfg(target_os = "linux")]
    {
        let home = home_dir();
        roots.push(home.join(".steam/steam"));
        roots.push(home.join(".local/share/Steam"));
        roots.push(home.join(".var/app/com.valvesoftware.Steam/.local/share/Steam"));
        roots.push(home.join(".var/app/com.valvesoftware.Steam/.steam/steam"));
    }
    vdf::dedupe_paths(
        roots.iter().map(|r| r.to_string_lossy().into_owned()).collect(),
        sep(),
    )
    .into_iter()
    .map(PathBuf::from)
    .filter(|r| r.exists())
    .collect()
}

/// All libraries of all Steam installs, deduped.
pub fn all_steam_libraries() -> Vec<PathBuf> {
    let all: Vec<String> = steam_root_candidates()
        .into_iter()
        .flat_map(|root| steam_library_paths(&root))
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    vdf::dedupe_paths(all, sep()).into_iter().map(PathBuf::from).collect()
}

/// The install dir name an edition's app manifest records under `library`.
pub fn read_dayz_install_dir_name(library: &Path, edition: Edition) -> Option<String> {
    let manifest = library
        .join("steamapps")
        .join(format!("appmanifest_{}.acf", edition.app_id()));
    let text = std::fs::read_to_string(manifest).ok()?;
    vdf::parse_app_manifest_install_dir(&text)
}

fn dayz_dirs_in_libraries(libraries: &[PathBuf], edition: Edition) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for lib in libraries {
        if let Some(dir) = read_dayz_install_dir_name(lib, edition) {
            out.push(lib.join("steamapps").join("common").join(dir));
        }
    }
    for lib in libraries {
        out.push(
            lib.join("steamapps")
                .join("common")
                .join(edition.default_install_dir()),
        );
    }
    out
}

/// Hand-made library folder conventions on Windows.
fn conventional_windows_libraries() -> Vec<PathBuf> {
    if !is_windows() {
        return Vec::new();
    }
    ["C:", "D:", "E:", "F:", "G:", "H:"]
        .iter()
        .flat_map(|d| {
            [
                PathBuf::from(format!("{d}\\SteamLibrary")),
                PathBuf::from(format!("{d}\\Games\\SteamLibrary")),
                PathBuf::from(format!("{d}\\Steam")),
                PathBuf::from(format!("{d}\\Games\\Steam")),
            ]
        })
        .collect()
}

/// Historical fixed exe paths (stable edition only).
fn possible_dayz_exe_paths() -> Vec<PathBuf> {
    let home = home_dir();
    if is_windows() {
        vec![
            PathBuf::from("C:\\Program Files (x86)\\Steam\\steamapps\\common\\DayZ\\DayZ_BE.exe"),
            PathBuf::from("C:\\Program Files\\Steam\\steamapps\\common\\DayZ\\DayZ_BE.exe"),
        ]
    } else if is_linux() {
        vec![
            home.join(".steam/steam/steamapps/common/DayZ/DayZ_BE.exe"),
            home.join(".local/share/Steam/steamapps/common/DayZ/DayZ_BE.exe"),
            home.join(".var/app/com.valvesoftware.Steam/.steam/steam/steamapps/common/DayZ/DayZ_BE.exe"),
        ]
    } else {
        vec![home.join("Library/Application Support/Steam/steamapps/common/DayZ/DayZ_BE.exe")]
    }
}

/// Every folder that may hold DayZ_BE.exe, most likely first.
pub fn dayz_install_dir_candidates(edition: Edition) -> Vec<PathBuf> {
    let libraries = all_steam_libraries();
    let mut candidates = dayz_dirs_in_libraries(&libraries, edition);
    let conventional: Vec<PathBuf> = conventional_windows_libraries()
        .into_iter()
        .filter(|l| l.exists())
        .collect();
    candidates.extend(dayz_dirs_in_libraries(&conventional, edition));
    if edition == Edition::Stable {
        candidates.extend(possible_dayz_exe_paths().iter().filter_map(|p| p.parent().map(Path::to_path_buf)));
    }
    vdf::dedupe_paths(
        candidates.iter().map(|p| p.to_string_lossy().into_owned()).collect(),
        sep(),
    )
    .into_iter()
    .map(PathBuf::from)
    .collect()
}

/// Steam's folder, from the running `steam.exe` itself.
///
/// The last resort Electron had and this port dropped (`platform-utils.ts`,
/// `getWindowsSteamPathFromProcess`). The registry and the probed locations between
/// them miss a Steam somewhere unusual — `H:\Jeux\Steam` is in neither — and
/// `reg query`'s output is decoded as UTF-8 while `reg.exe` writes the console
/// code page, so an install path with an accent in it comes back mangled and the
/// directory "does not exist". Asking the process that is already running sidesteps
/// both.
#[cfg(windows)]
fn steam_path_from_running_process() -> Option<PathBuf> {
    let out = Command::new("powershell")
        .no_window()
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            // PowerShell writes stdout in the console code page, which would put a
            // replacement character wherever the path has an accent — the very
            // installs this fallback exists to rescue.
            "[Console]::OutputEncoding=[Text.Encoding]::UTF8; \
             (Get-CimInstance Win32_Process -Filter \"Name='steam.exe'\" | \
             Select-Object -First 1).ExecutablePath",
        ])
        .output()
        .ok()?;
    let exe = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    if !exe.exists() {
        return None;
    }
    exe.parent().map(Path::to_path_buf)
}

/// The DayZ folder where the executable actually exists, or None.
pub fn find_dayz_executable(edition: Edition) -> Option<PathBuf> {
    let found = dayz_install_dir_candidates(edition)
        .into_iter()
        .map(|d| d.join(vdf::DAYZ_EXECUTABLE))
        .find(|p| p.exists());
    if found.is_some() {
        return found;
    }
    // Costs a PowerShell round trip, so only once everything above has come up
    // empty, and only for Stable: most players have no Experimental, and probing
    // for it would pay that cost on every check. Electron drew the same line.
    #[cfg(windows)]
    if edition == Edition::Stable {
        if let Some(steam) = steam_path_from_running_process() {
            return dayz_dirs_in_libraries(&steam_library_paths(&steam), edition)
                .into_iter()
                .map(|d| d.join(vdf::DAYZ_EXECUTABLE))
                .find(|p| p.exists());
        }
    }
    None
}

/// A leftover DayZ folder with no manifest and no exe — "uninstalled" evidence.
pub fn find_uninstalled_dayz_folder(edition: Edition) -> Option<PathBuf> {
    for library in all_steam_libraries() {
        let steamapps = library.join("steamapps");
        let game_dir = steamapps.join("common").join(edition.default_install_dir());
        if game_dir.exists()
            && !game_dir.join(vdf::DAYZ_EXECUTABLE).exists()
            && !steamapps
                .join(format!("appmanifest_{}.acf", edition.app_id()))
                .exists()
        {
            return Some(game_dir);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Mod link names
// ---------------------------------------------------------------------------

pub const MAX_MOD_LINK_NAME_LENGTH: usize = 64;

/// Windows-unsafe characters out, `;`/`%`→`-` (never reach a shell again).
pub fn sanitize_mod_name(name: &str) -> String {
    name.replace(':', "-")
        .chars()
        .filter(|c| !matches!(c, '<' | '>' | '"' | '/' | '\\' | '|' | '?' | '*'))
        .collect::<String>()
        .replace([';', '%'], "-")
        .trim()
        .to_string()
}

/// `@<name>_<id>` — the id is what makes the name unique.
pub fn build_mod_link_name(mod_name: &str, workshop_id: &str) -> String {
    let readable = sanitize_mod_name(mod_name);
    let mut readable = readable.chars().take(MAX_MOD_LINK_NAME_LENGTH).collect::<String>();
    // A trailing space or dot is stripped by Windows — the on-disk name would
    // differ from what -mod= names.
    while readable.ends_with(['.', ' ']) {
        readable.pop();
    }
    let readable = readable.trim();
    format!("@{}_{}", if readable.is_empty() { "Mod" } else { readable }, workshop_id)
}

/// Recover the workshop id from a `build_mod_link_name` name.
pub fn parse_workshop_id_from_link_name(link_name: &str) -> Option<String> {
    let pos = link_name.rfind('_')?;
    let id = &link_name[pos + 1..];
    (!id.is_empty() && id.chars().all(|c| c.is_ascii_digit())).then(|| id.to_string())
}

// ---------------------------------------------------------------------------
// Links (junctions on Windows, symlinks elsewhere)
// ---------------------------------------------------------------------------

/// True when the name is occupied INCLUDING by a dangling symlink.
pub fn exists_or_link(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

fn normalize_link_path(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    let s = s.trim_end_matches(['/', '\\']);
    PathBuf::from(s)
}

/// Remove a directory link (symlink or junction), never its target. To
/// Windows a junction is a directory: DeleteFileW (`remove_file`) refuses it
/// and RemoveDirectoryW (`remove_dir`) unlinks it — Node's unlink did both.
pub fn remove_directory_link(link: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(link) {
        Ok(()) => Ok(()),
        Err(e) => {
            #[cfg(windows)]
            if std::fs::remove_dir(link).is_ok() {
                return Ok(());
            }
            Err(e)
        }
    }
}

/// `C:\x` for `\\?\C:\x` and `\\server\share` for `\\?\UNC\server\share`: a
/// junction's target comes back from read_link in the verbatim form, while
/// the paths it is compared with are plain.
pub fn strip_verbatim_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\").or_else(|| path.strip_prefix(r"\??\")) {
        rest.to_string()
    } else {
        path.to_string()
    }
}

/// Create a directory link: junction on Windows (no admin needed), symlink
/// elsewhere. Removes an existing link first — a dangling link still occupies it.
/// A real folder or file at that name is refused, never deleted: it may be a
/// mod the player copied in by hand.
pub fn create_directory_link(target: &Path, link: &Path) -> std::io::Result<()> {
    // Junction APIs are picky about a trailing separator on either side.
    let link = &normalize_link_path(link);
    if exists_or_link(link) {
        let meta = std::fs::symlink_metadata(link)?;
        // On Windows a junction reports as a symlink (name-surrogate reparse point).
        if meta.file_type().is_symlink() {
            remove_directory_link(link)?;
        } else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("{} exists and is not a link; refusing to replace it", link.display()),
            ));
        }
    }
    #[cfg(windows)]
    {
        // A real junction needs no admin: junction.exe-level creation via the
        // Win32 reparse-point API.
        junction::create(target, link).map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(all(not(windows), not(unix)))]
    {
        std::fs::hard_link(target, link)
    }
}

/// Validate a DayZ path the user picked — `validateAndFixDayZPath`'s directory
/// half (exe paths are handled by the caller). Tries the folder itself and the
/// folders above/below it.
pub fn validate_dayz_dir_candidates(selected: &Path, install_dir: &str) -> Vec<PathBuf> {
    let s = selected.to_string_lossy();
    vdf::dayz_folders_under(&s, sep(), install_dir)
        .into_iter()
        .map(PathBuf::from)
        .collect()
}

/// Environment edits for a child that must not inherit the AppImage runtime.
/// The AppImage's AppRun points LD_LIBRARY_PATH, GStreamer, GTK, GIO… at its
/// own squashfs mount, which disappears when the launcher quits two seconds
/// after `steam -applaunch` — a Steam client started from there would keep
/// those paths. Path lists drop their `appdir` entries; any other variable
/// pointing inside `appdir` is removed. `None` means "remove".
pub fn appimage_env_scrub(
    vars: impl IntoIterator<Item = (String, String)>,
    appdir: &str,
) -> Vec<(String, Option<String>)> {
    const LISTS: &[&str] = &["PATH", "XDG_DATA_DIRS", "XDG_CONFIG_DIRS"];
    const RUNTIME: &[&str] = &["APPDIR", "APPIMAGE", "ARGV0", "OWD"];
    let appdir = appdir.trim_end_matches('/');
    if appdir.is_empty() {
        return Vec::new();
    }
    let inside = |p: &str| p == appdir || p.starts_with(&format!("{appdir}/"));
    let mut edits = Vec::new();
    for (k, v) in vars {
        if RUNTIME.contains(&k.as_str()) {
            edits.push((k, None));
        } else if LISTS.contains(&k.as_str()) {
            let kept: Vec<&str> = v.split(':').filter(|p| !p.is_empty() && !inside(p)).collect();
            if kept.len() != v.split(':').filter(|p| !p.is_empty()).count() {
                edits.push((k, if kept.is_empty() { None } else { Some(kept.join(":")) }));
            }
        } else if v.split(':').any(inside) {
            edits.push((k, None));
        }
    }
    edits
}

/// Real uid of this process (`process.getuid()`); `UID` is a shell variable
/// that is not exported, so it cannot come from the environment.
#[cfg(unix)]
pub fn current_uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self").ok().map(|m| m.uid())
}

/// No POSIX uid on Windows; the Flatpak path that needs it is Linux-only.
#[cfg(not(unix))]
pub fn current_uid() -> Option<u32> {
    None
}

// ---------------------------------------------------------------------------
// Test seam (debug builds only)
// ---------------------------------------------------------------------------

/// The machine-level probes the app's end-to-end harness replaces (the Tauri
/// twin of DZBL_FAKES' detectSteamInstallation/isSteamRunning/isDayZRunning/
/// killAllDayZProcesses). Compiled out of release builds entirely, so a
/// shipped launcher cannot be pointed at a fake.
#[cfg(debug_assertions)]
pub trait PlatformFake: Send + Sync {
    fn steam_installation(&self) -> SteamInstallation;
    fn steam_running(&self) -> bool;
    fn dayz_running(&self) -> bool;
    fn kill_dayz(&self);
}

#[cfg(debug_assertions)]
static TEST_FAKE: std::sync::OnceLock<Box<dyn PlatformFake>> = std::sync::OnceLock::new();

/// Install the fake once, before anything probes the machine.
#[cfg(debug_assertions)]
pub fn install_test_fake(fake: Box<dyn PlatformFake>) {
    let _ = TEST_FAKE.set(fake);
}

#[cfg(debug_assertions)]
fn test_fake() -> Option<&'static dyn PlatformFake> {
    TEST_FAKE.get().map(|b| b.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reg_output_keeps_the_path_exactly_as_stored() {
        let out = "\r\nHKEY_CURRENT_USER\\SOFTWARE\\Valve\\Steam\r\n    \
                   SteamPath    REG_SZ    C:\\Program Files (x86)\\Steam\r\n";
        assert_eq!(
            parse_reg_output(out, "SteamPath").as_deref(),
            Some("C:\\Program Files (x86)\\Steam")
        );

        // The regression: runs of spaces inside the path must survive. Joining
        // split words with single spaces turned this into a path that is not
        // on disk, and Steam discovery silently fell back to guessing.
        let doubled = "    SteamPath    REG_SZ    D:\\My  Games\\Steam\r\n";
        assert_eq!(
            parse_reg_output(doubled, "SteamPath").as_deref(),
            Some("D:\\My  Games\\Steam")
        );
    }

    /// Against the machine's own registry, when Steam is installed on it: the
    /// parser tests above cannot catch an encoding fault, because they feed the
    /// parser text that is already a Rust string. Skipped where there is no Steam,
    /// so the suite still runs anywhere.
    #[cfg(windows)]
    #[test]
    fn finds_steam_through_the_registry_api() {
        let Some(found) = reg_query_api("HKEY_CURRENT_USER\\SOFTWARE\\Valve\\Steam", "SteamPath")
        else {
            eprintln!("no Steam in HKCU on this machine, skipping");
            return;
        };
        eprintln!("SteamPath = {found}");
        assert!(!found.contains('\u{FFFD}'), "the path lost a character to the code page");
        assert!(
            std::path::Path::new(&found.replace('/', "\\")).exists(),
            "the registry path does not exist on disk: {found}"
        );
    }

    #[test]
    fn reg_output_ignores_other_values_and_empty_data() {
        let out = "    SteamExe    REG_SZ    C:\\Steam\\steam.exe\r\n";
        assert_eq!(parse_reg_output(out, "SteamPath"), None);
        assert_eq!(parse_reg_output("    SteamPath    REG_SZ    \r\n", "SteamPath"), None);
    }
}
