//! Port of `src/electron/local-servers/`: Direct Connect's view of DayZ servers
//! on this PC (DayZServer process scan + serverDZ.cfg + mod folders) and on the
//! LAN/one address via A2S. The pure parsers are byte-for-byte ports of
//! `server-process-parse.ts` so its spec vectors port with them.

#[cfg(windows)]
use crate::process::NoWindow;
use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

pub const DEFAULT_GAME_PORT: u16 = 2302;
pub const DEFAULT_STEAM_QUERY_PORT: u16 = 27016;
pub const DAYZ_QUERY_PORT_OFFSET: u32 = 24714;

/// Query ports asked on 127.0.0.1 and broadcast on the LAN.
pub const LOCAL_QUERY_PORTS: &[u16] = &[
    2303, 2305, 2403, 2405, 2503, 2505, 27015, 27016, 27017, 27018, 27019, 27020,
];

pub const MAX_ADDRESS_QUERY_PORTS: usize = 6;
pub const MAX_SERVER_MODS: usize = 128;

// ---------------------------------------------------------------------------
// Command line + config parsing
// ---------------------------------------------------------------------------

/// Splits a Windows command line the way the C runtime does: spaces separate,
/// double quotes group (may open mid-arg), backslashes are literal.
pub fn tokenize_command_line(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut has_token = false;
    for ch in line.chars().take(32_768) {
        if ch == '"' {
            in_quotes = !in_quotes;
            has_token = true;
        } else if !in_quotes && (ch == ' ' || ch == '\t') {
            if has_token {
                tokens.push(std::mem::take(&mut current));
            }
            has_token = false;
        } else {
            current.push(ch);
            has_token = true;
        }
    }
    if has_token {
        tokens.push(current);
    }
    tokens
}

#[derive(Debug, Default, Clone)]
pub struct ServerLaunchArgs {
    pub game_port: u16,
    pub config_path: Option<String>,
    pub mod_entries: Vec<String>,
}

/// `-port`, `-config`, `-mod` of a DayZServer command line (case-insensitive).
pub fn read_server_args(argv: &[String]) -> ServerLaunchArgs {
    let mut result = ServerLaunchArgs { game_port: DEFAULT_GAME_PORT, ..Default::default() };
    for raw in argv {
        let trimmed = raw.trim();
        if !trimmed.starts_with('-') {
            continue;
        }
        let Some(eq) = trimmed.find('=') else { continue };
        let key = trimmed[1..eq].to_lowercase();
        if !key.chars().all(|c| c.is_ascii_alphabetic()) {
            continue;
        }
        let mut value = trimmed[eq + 1..].to_string();
        // Strip one pair of surrounding quotes.
        if value.starts_with('"') && value.ends_with('"') && value.len() >= 2 {
            value = value[1..value.len() - 1].to_string();
        }
        let value = value.trim().to_string();
        match key.as_str() {
            "port" => {
                if let Ok(port) = value.parse::<u16>() {
                    if port > 0 {
                        result.game_port = port;
                    }
                }
            }
            "config" => {
                if !value.is_empty() {
                    result.config_path = Some(value);
                }
            }
            "mod" => {
                result.mod_entries = value
                    .split(';')
                    .map(|e| e.trim().to_string())
                    .filter(|e| !e.is_empty())
                    .take(MAX_SERVER_MODS)
                    .collect();
            }
            _ => {}
        }
    }
    result
}

#[derive(Debug, Default, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerConfigSummary {
    pub steam_query_port: Option<u16>,
    pub hostname: Option<String>,
    pub max_players: Option<u32>,
    /// Only the fact a password is set — never the password itself.
    pub has_password: bool,
}

/// The few serverDZ.cfg values Direct Connect shows. Comments are ignored.
pub fn parse_server_config(text: &str) -> ServerConfigSummary {
    let mut summary = ServerConfigSummary::default();
    let truncated: String = text.chars().take(256 * 1024).collect();
    // Strip /* */ blocks.
    let mut cleaned = String::with_capacity(truncated.len());
    let mut rest = truncated.as_str();
    while let Some(open) = rest.find("/*") {
        cleaned.push_str(&rest[..open]);
        rest = match rest[open + 2..].find("*/") {
            Some(close) => &rest[open + 2 + close + 2..],
            None => "",
        };
    }
    cleaned.push_str(rest);

    for line in cleaned.lines() {
        let line = line.trim_start();
        let Some(eq) = line.find('=') else { continue };
        let key = line[..eq].trim();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let after = line[eq + 1..].trim_start();
        let value = if let Some(stripped) = after.strip_prefix('"') {
            match stripped.find('"') {
                Some(end) => stripped[..end].to_string(),
                None => continue,
            }
        } else {
            after
                .find([';', '/'])
                .map(|i| &after[..i])
                .unwrap_or(after)
                .trim()
                .to_string()
        };
        match key {
            "steamQueryPort" => {
                if let Ok(port) = value.parse::<u16>() {
                    if port > 0 {
                        summary.steam_query_port = Some(port);
                    }
                }
            }
            "hostname" => {
                let v = value.chars().take(256).collect::<String>();
                summary.hostname = (!v.trim().is_empty()).then_some(v);
            }
            "maxPlayers" => {
                if let Ok(max) = value.parse::<u32>() {
                    if max <= 10_000 {
                        summary.max_players = Some(max);
                    }
                }
            }
            "password" => summary.has_password = !value.is_empty(),
            _ => {}
        }
    }
    summary
}

/// `publishedid = 1559212036;` from a Workshop mod's meta.cpp.
pub fn parse_published_id(meta_cpp: &str) -> Option<u64> {
    let truncated: String = meta_cpp.chars().take(64 * 1024).collect();
    for line in truncated.lines() {
        let line = line.trim_start();
        if let Some(rest) = line.strip_prefix("publishedid") {
            let rest = rest.trim_start();
            if let Some(rest) = rest.strip_prefix('=') {
                let digits: String = rest
                    .trim()
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                if let Ok(id) = digits.parse::<u64>() {
                    if id > 0 {
                        return Some(id);
                    }
                }
            }
        }
    }
    None
}

/// `name = "..."` from a mod's meta.cpp or mod.cpp, for display.
pub fn parse_mod_display_name(cpp: &str) -> Option<String> {
    let truncated: String = cpp.chars().take(64 * 1024).collect();
    for line in truncated.lines() {
        let line = line.trim_start();
        if let Some(rest) = line.strip_prefix("name") {
            let rest = rest.trim_start();
            if let Some(rest) = rest.strip_prefix('=') {
                let rest = rest.trim_start();
                if let Some(rest) = rest.strip_prefix('"') {
                    if let Some(end) = rest.find('"') {
                        let name = rest[..end].trim();
                        if !name.is_empty() && name.len() <= 128 {
                            return Some(name.to_string());
                        }
                    }
                }
            }
        }
    }
    None
}

/// Workshop id of a folder named after it (`@1559212036`).
pub fn workshop_id_from_folder_name(name: &str) -> Option<u64> {
    let digits = name.strip_prefix('@')?;
    if digits.len() >= 6 && digits.len() <= 20 && digits.chars().all(|c| c.is_ascii_digit()) {
        digits.parse().ok()
    } else {
        None
    }
}

/// Folder name without its leading @, as shown to the player.
pub fn mod_label_from_folder(folder_name: &str) -> String {
    let stripped = folder_name.trim_start_matches('@');
    let out: String = stripped.chars().take(128).collect();
    if out.is_empty() { folder_name.to_string() } else { out }
}

/// A safe link name for a local mod folder: `@dzbl_local_<cleaned>`.
pub fn local_mod_link_name(folder_name: &str) -> String {
    let cleaned: String = mod_label_from_folder(folder_name)
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .take(64)
        .collect();
    format!("@dzbl_local_{}", if cleaned.is_empty() { "mod" } else { &cleaned })
}

/// "DayZ Server Exp" ⇒ experimental.
pub fn is_experimental_server_path(executable_path: &str) -> bool {
    let lower = executable_path.to_lowercase();
    lower.contains("dayz server exp") || lower.contains("dayzserver exp")
        || lower.contains("dayz_server_exp") || lower.contains("dayzserverexp")
        || lower.contains("dayz_server exp")
}

/// Query ports to try for one address, most likely first, at most six.
pub fn candidate_query_ports(game_port: u16, hint: Option<u16>) -> Vec<u16> {
    let raw: Vec<u32> = vec![
        hint.unwrap_or(0) as u32,
        game_port as u32 + 1,
        game_port as u32 + 3,
        game_port as u32 + DAYZ_QUERY_PORT_OFFSET,
        game_port as u32 + 2,
        DEFAULT_STEAM_QUERY_PORT as u32,
    ];
    let mut seen = HashSet::new();
    raw.into_iter()
        .filter(|p| *p > 0 && *p <= 65535 && *p != game_port as u32)
        .filter(|p| seen.insert(*p))
        .map(|p| p as u16)
        .take(MAX_ADDRESS_QUERY_PORTS)
        .collect()
}

// ---------------------------------------------------------------------------
// IPv4 arithmetic
// ---------------------------------------------------------------------------

pub fn ipv4_to_number(ip: &str) -> Option<u32> {
    ip.parse::<Ipv4Addr>().ok().map(u32::from)
}

pub fn number_to_ipv4(value: u32) -> String {
    Ipv4Addr::from(value).to_string()
}

/// RFC 1918 + link-local: the only ranges the LAN scan touches.
pub fn is_private_ipv4(ip: &str) -> bool {
    let Some(v) = ipv4_to_number(ip) else { return false };
    let a = v >> 24;
    let b = (v >> 16) & 0xff;
    a == 10 || (a == 172 && (16..=31).contains(&b)) || (a == 192 && b == 168) || (a == 169 && b == 254)
}

pub fn is_loopback_ipv4(ip: &str) -> bool {
    ipv4_to_number(ip).is_some() && ip.starts_with("127.")
}

/// Directed broadcast of an interface, or None for /0, /31, /32, invalid mask.
pub fn broadcast_address(address: &str, netmask: &str) -> Option<String> {
    let ip = ipv4_to_number(address)?;
    let mask = ipv4_to_number(netmask)?;
    let host = 0xffff_ffffu32 - mask;
    // A 0.0.0.0 mask (some VPN adapters report it) has no host+1 in u32.
    let size = host.checked_add(1)?;
    if host < 3 {
        return None;
    }
    Some(number_to_ipv4(ip - (ip % size) + host))
}

pub fn in_subnet(candidate: &str, address: &str, netmask: &str) -> bool {
    let (Some(ip), Some(base), Some(mask)) =
        (ipv4_to_number(candidate), ipv4_to_number(address), ipv4_to_number(netmask))
    else {
        return false;
    };
    // Mask 0.0.0.0 would make size overflow to 0 and divide by it: not a LAN.
    let Some(size) = (0xffff_ffffu32 - mask).checked_add(1) else { return false };
    ip / size == base / size
}

/// A unicast IPv4 a lookup may query: never 0/8, multicast, reserved, or .255.
pub fn is_queryable_ipv4(ip: &str) -> bool {
    let Some(v) = ipv4_to_number(ip) else { return false };
    let first = v >> 24;
    if first == 0 || first >= 224 {
        return false;
    }
    v % 256 != 255
}

pub fn pid_key_of(mut pids: Vec<u32>) -> String {
    pids.sort_unstable();
    pids.dedup();
    pids.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
}

/// PIDs from `tasklist /FO CSV /NH` output.
pub fn parse_tasklist_pids(stdout: &str) -> Vec<u32> {
    stdout
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if !line.starts_with('"') {
                return None;
            }
            line.split("\",\"").nth(1)?.parse::<u32>().ok()
        })
        .collect()
}

// ---------------------------------------------------------------------------
// DayZServer process discovery (Linux /proc + Windows tasklist/PowerShell)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ServerProcess {
    pub pid: u32,
    pub executable_path: String,
    pub argv: Vec<String>,
    /// Folder relative -config and -mod paths resolve against.
    pub base_dir: PathBuf,
}

#[derive(Debug, Clone)]
pub struct ProbeMod {
    pub workshop_id: u64,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct LocalFolder {
    pub label: String,
    pub link_name: String,
    pub path: PathBuf,
}

#[derive(Debug)]
pub struct InspectedServer {
    pub pid: u32,
    pub executable_path: String,
    pub game_port: u16,
    pub query_port: u16,
    pub config: Option<ServerConfigSummary>,
    pub workshop_mods: Vec<ProbeMod>,
    pub local_folders: Vec<LocalFolder>,
    pub experimental: bool,
}

/// DayZServer* processes on this PC. Linux: /proc/*/exe + cmdline. Windows:
/// PowerShell CIM (tasklist has no command lines).
pub fn list_server_processes() -> Vec<ServerProcess> {
    #[cfg(target_os = "linux")]
    {
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir("/proc") else { return out };
        for entry in entries.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let exe = entry.path().join("exe");
            let Ok(target) = std::fs::read_link(&exe) else { continue };
            let exe_name = target
                .file_name()
                .map(|f| f.to_string_lossy().to_string())
                .unwrap_or_default();
            if !exe_name.to_lowercase().starts_with("dayzserver") {
                continue;
            }
            let raw = std::fs::read_to_string(entry.path().join("cmdline")).unwrap_or_default();
            let argv: Vec<String> = raw
                .split('\0')
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
            let base_dir = target
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("/"));
            out.push(ServerProcess {
                pid,
                executable_path: target.to_string_lossy().into_owned(),
                argv,
                base_dir,
            });
        }
        out
    }
    #[cfg(windows)]
    {
        // The encoding first: stdout is decoded as UTF-8 here, while PowerShell
        // writes the console code page, so a server under an accented path came
        // back with its path corrupted.
        let script = "[Console]::OutputEncoding=[Text.Encoding]::UTF8; \
                      Get-CimInstance Win32_Process -Filter \"Name like 'DayZServer%'\" | \
                      Select-Object ProcessId,ExecutablePath,CommandLine | ConvertTo-Json -Compress";
        let Ok(out) = std::process::Command::new("powershell").no_window()
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .output()
        else {
            return Vec::new();
        };
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if text.is_empty() {
            return Vec::new();
        }
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
        let rows = match &parsed {
            serde_json::Value::Array(a) => a.clone(),
            serde_json::Value::Object(_) => vec![parsed],
            _ => Vec::new(),
        };
        rows.iter()
            .filter_map(|row| {
                let pid = row.get("ProcessId")?.as_u64()? as u32;
                let exe = row
                    .get("ExecutablePath")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let cmdline = row
                    .get("CommandLine")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let argv = tokenize_command_line(cmdline);
                let base_dir = Path::new(&exe)
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_default();
                Some(ServerProcess { pid, executable_path: exe, argv, base_dir })
            })
            .collect()
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        Vec::new()
    }
}

/// Reads serverDZ.cfg for a process, resolving -config relative to its folder.
fn read_config(proc_: &ServerProcess, args: &ServerLaunchArgs) -> Option<ServerConfigSummary> {
    let cfg = args.config_path.as_ref()?;
    let path = {
        let p = Path::new(cfg);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            proc_.base_dir.join(p)
        }
    };
    std::fs::read_to_string(path).ok().map(|t| parse_server_config(&t))
}

/// Mods of one server process: workshop folders by id (`@<id>`), the rest as
/// local mod folders the launcher can link.
fn inspect_mods(proc_: &ServerProcess, args: &ServerLaunchArgs) -> (Vec<ProbeMod>, Vec<LocalFolder>) {
    let mut workshop = Vec::new();
    let mut local = Vec::new();
    for entry in &args.mod_entries {
        let folder = {
            let p = Path::new(entry);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                proc_.base_dir.join(p)
            }
        };
        if !folder.exists() {
            continue;
        }
        let folder_name = folder
            .file_name()
            .map(|f| f.to_string_lossy().to_string())
            .unwrap_or_default();
        if let Some(id) = workshop_id_from_folder_name(&folder_name) {
            // Prefer the Workshop title from meta.cpp when it exists.
            let meta_name = ["meta.cpp", "mod.cpp"]
                .iter()
                .filter_map(|f| std::fs::read_to_string(folder.join(f)).ok())
                .find_map(|t| parse_mod_display_name(&t));
            workshop.push(ProbeMod {
                workshop_id: id,
                name: meta_name.unwrap_or_else(|| mod_label_from_folder(&folder_name)),
            });
        } else {
            // A non-workshop folder: meta.cpp may still name a published id.
            let published = ["meta.cpp", "mod.cpp"]
                .iter()
                .filter_map(|f| std::fs::read_to_string(folder.join(f)).ok())
                .find_map(|t| parse_published_id(&t));
            match published {
                Some(id) => workshop.push(ProbeMod {
                    workshop_id: id,
                    name: mod_label_from_folder(&folder_name),
                }),
                None => local.push(LocalFolder {
                    label: mod_label_from_folder(&folder_name),
                    link_name: local_mod_link_name(&folder_name),
                    path: folder,
                }),
            }
        }
    }
    (workshop, local)
}

/// Full inspection of every visible DayZServer process.
pub fn inspect_server_processes() -> Vec<InspectedServer> {
    list_server_processes()
        .into_iter()
        .map(|proc_| {
            let args = read_server_args(&proc_.argv);
            let config = read_config(&proc_, &args);
            let query_port = config
                .as_ref()
                .and_then(|c| c.steam_query_port)
                .unwrap_or(DEFAULT_STEAM_QUERY_PORT);
            let (workshop_mods, local_folders) = inspect_mods(&proc_, &args);
            InspectedServer {
                pid: proc_.pid,
                executable_path: proc_.executable_path.clone(),
                game_port: args.game_port,
                query_port,
                config,
                workshop_mods,
                local_folders,
                experimental: is_experimental_server_path(&proc_.executable_path),
            }
        })
        .collect()
}
