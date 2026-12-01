//! Port of `ping-service.ts`, `a2s/a2s-client.ts` call paths and
//! `local-servers/local-server-discovery.ts`: ping, gamedig-style server info,
//! Direct Connect discovery (processes + loopback + LAN broadcast) and the
//! single-address query.

use launcher_core::process::NoWindow;
use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use launcher_core::a2s::{self, decode_dayz_rules, parse_info, parse_rules};
use launcher_core::a2s_client;
use launcher_core::localservers;

use crate::appmods::{LocalModFolder, LocalServerEntry, ModState};

// =============================================================================
// ping-server (legacy ICMP/system ping fallback)
// =============================================================================

/// `pingServer` — shell ping, average of the time values in its output.
/// Windows `-n 3 -w 2000`; Linux/mac `-c 3 -W 2`.
pub fn ping_server(host: &str) -> Value {
    let (args, is_windows_style) = if cfg!(windows) {
        (vec!["-n", "3", "-w", "2000", host], true)
    } else {
        (vec!["-c", "3", "-W", "2", host], false)
    };
    let _ = is_windows_style;
    let out = Command::new("ping").no_window()
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output();
    match out {
        Ok(o) => {
            let stdout = String::from_utf8_lossy(&o.stdout).to_string();
            let stderr = String::from_utf8_lossy(&o.stderr).to_string();
            if o.status.success() && !stdout.is_empty() {
                let mut times = Vec::new();
                // "time=23ms" / "time<1ms" / Windows "time=23ms"
                for caps in stdout.match_indices("time") {
                    let rest = &stdout[caps.0..];
                    let num: String = rest
                        .trim_start_matches("time")
                        .trim_start_matches(['<', '='])
                        .chars()
                        .take_while(|c| c.is_ascii_digit())
                        .collect();
                    if let Ok(t) = num.parse::<u32>() {
                        if t > 0 && t < 2000 {
                            times.push(t);
                        }
                    }
                }
                if !times.is_empty() {
                    let avg = times.iter().sum::<u32>() / times.len() as u32;
                    return json!({ "success": true, "ping": avg, "samples": times.len(), "raw": stdout });
                }
                if stdout.contains("Destination host unreachable")
                    || stdout.contains("Request timed out")
                    || stdout.contains("could not find host")
                    || stdout.contains("100% packet loss")
                {
                    return json!({ "success": false, "ping": 999, "error": "Host unreachable", "raw": stdout });
                }
            }
            json!({ "success": false, "ping": 999, "error": if stderr.is_empty() { "Ping failed" } else { &stderr }, "raw": stdout })
        }
        Err(e) => json!({ "success": false, "ping": 999, "error": e.to_string() }),
    }
}

// =============================================================================
// gamedig equivalents: A2S ping + full info
// =============================================================================

/// `queryDayZServer` — info (+ challenge), then rules; null → timeout.
pub struct DayZQueryResult {
    pub info: a2s::A2sInfo,
    pub rules: Option<a2s::DayZRulesPayload>,
    pub ping_ms: u64,
}

/// `timeout` bounds the whole query: rules only get what info left over.
pub fn query_dayz_server(ip: &str, query_port: u16, timeout: Duration) -> Option<DayZQueryResult> {
    let addr = SocketAddr::new(ip.parse().ok()?, query_port);
    let deadline = Instant::now() + timeout;
    let (body, info_rtt) = a2s_client::query_info(addr, timeout).ok()?;
    let info = parse_info(&body).ok()?;
    let left = deadline.saturating_duration_since(Instant::now());
    let rules_reply = if left.is_zero() { None } else { a2s_client::query_rules(addr, left).ok() };
    let (rules, rules_rtt) = match rules_reply {
        Some((body, rtt)) => (
            parse_rules(&body)
                .ok()
                .and_then(|r| decode_dayz_rules(&r.chunks).ok()),
            Some(rtt),
        ),
        None => (None, None),
    };
    // GameDig's `state.ping` is the shortest RTT registered over the whole
    // query session — challenge, info and rules legs all count.
    let ping_ms = rules_rtt.map_or(info_rtt, |r| r.min(info_rtt)).as_millis() as u64;
    Some(DayZQueryResult { info, rules, ping_ms })
}

/// The `GameDigPingResult` shape the renderer reads.
fn gamedig_result(ip: &str, query_port: u16, timeout: Duration) -> Value {
    match query_dayz_server(ip, query_port, timeout) {
        Some(r) => json!({
            "success": true,
            "ping": r.ping_ms,
            "serverInfo": {
                "name": r.info.name,
                "map": r.info.map,
                "players": r.info.players,
                "maxPlayers": r.info.max_players,
            },
        }),
        None => json!({ "success": false, "ping": 999, "error": "timeout" }),
    }
}

/// `pingServerGameDig` — 30 s cache like the Electron service.
pub fn ping_server_gamedig_cached(
    cache: &std::sync::Arc<Mutex<std::collections::HashMap<String, (Value, u64)>>>,
    ip: &str,
    query_port: u16,
    timeout: Duration,
) -> Value {
    let key = format!("{ip}:{query_port}");
    {
        let map = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((v, ts)) = map.get(&key) {
            if now_ms().saturating_sub(*ts) < 30_000 {
                return v.clone();
            }
        }
    }
    let result = gamedig_result(ip, query_port, timeout);
    // Only successes get cached — a server coming back must not stay a miss.
    if result.get("success").and_then(Value::as_bool).unwrap_or(false) {
        cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, (result.clone(), now_ms()));
    }
    result
}

pub fn get_server_info_gamedig(ip: &str, query_port: u16, timeout: Duration) -> Value {
    gamedig_result(ip, query_port, timeout)
}

/// `pingServersGameDig` — windowed concurrency, returns `[{serverId, ...}]`
/// in input order. Results come back over a channel as they finish, so one
/// slow server frees no slot late: the next ping starts as soon as any ends.
pub fn ping_servers_gamedig(
    cache: &std::sync::Arc<Mutex<std::collections::HashMap<String, (Value, u64)>>>,
    targets: Vec<(u64, String, u16)>, // (serverId, ip, queryPort)
    concurrency: usize,
    timeout: Duration,
) -> Vec<Value> {
    let concurrency = concurrency.max(1);
    let ids: Vec<u64> = targets.iter().map(|(id, _, _)| *id).collect();
    let mut results: Vec<Option<Value>> = vec![None; targets.len()];
    let (tx, rx) = std::sync::mpsc::channel::<(usize, Value)>();
    let mut running = 0usize;
    let mut iter = targets.into_iter().enumerate();
    loop {
        while running < concurrency {
            let Some((i, (_, ip, port))) = iter.next() else { break };
            let cache2 = std::sync::Arc::clone(cache);
            let tx = tx.clone();
            running += 1;
            std::thread::spawn(move || {
                // A panic still reports, or the window would never refill.
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    ping_server_gamedig_cached(&cache2, &ip, port, timeout)
                }))
                .unwrap_or_else(|_| json!({ "success": false, "ping": 999 }));
                let _ = tx.send((i, res));
            });
        }
        if running == 0 {
            break;
        }
        let Ok((i, res)) = rx.recv() else { break };
        running -= 1;
        results[i] = Some(res);
    }
    results
        .into_iter()
        .zip(ids)
        .map(|(res, id)| {
            let mut res = res.unwrap_or_else(|| json!({ "success": false, "ping": 999 }));
            res["serverId"] = json!(id);
            res
        })
        .collect()
}

// =============================================================================
// Direct Connect — discovery
// =============================================================================

const LOOPBACK: &str = "127.0.0.1";
const LOOPBACK_TIMEOUT: Duration = Duration::from_millis(800);
const LAN_WINDOW: Duration = Duration::from_millis(1500);
const LAN_QUERY_TIMEOUT: Duration = Duration::from_millis(1500);
/// All LAN responders together; chunks run in parallel within it.
const LAN_TOTAL_TIMEOUT: Duration = Duration::from_millis(6000);
const ADDRESS_TIMEOUT: Duration = Duration::from_millis(2500);
const MIN_DISCOVERY_INTERVAL_MS: u64 = 3000;
const REGISTRY_TTL_MS: u64 = 30 * 60_000;
const MAX_INTERFACES: usize = 8;
const LOOKUP_LIMIT: usize = 8;
const LOOKUP_WINDOW_MS: u64 = 10_000;

pub struct DiscoveryState {
    /// localServerKey registry (pid+gamePort+folders), mirrors `registry`.
    pub last_run: Mutex<Option<(bool, u64, Value)>>,
    pub lookup_times: Mutex<Vec<u64>>,
    /// The 30 s gamedig ping cache (cleared by `clear-ping-cache`).
    pub ping_cache: std::sync::Arc<Mutex<std::collections::HashMap<String, (Value, u64)>>>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Any IPv4 of this host (plus loopback) — `isThisMachine`.
pub fn is_this_machine(ip: &str) -> bool {
    if localservers::is_loopback_ipv4(ip) || ip == "localhost" {
        return true;
    }
    own_ipv4_addresses().iter().any(|a| a == ip)
}

/// Own non-loopback IPv4 addresses — Linux: `ip -o -4 addr`, else parse
/// `ifconfig`/Windows `ipconfig` output.
pub fn own_ipv4_addresses() -> Vec<String> {
    let mut out = Vec::new();
    if cfg!(windows) {
        if let Ok(o) = Command::new("ipconfig").no_window().output() {
            let text = String::from_utf8_lossy(&o.stdout);
            out.extend(parse_ipconfig_ipv4(&text).into_iter().map(|(addr, _)| addr));
        }
    } else if let Ok(o) = Command::new("ip").no_window().args(["-o", "-4", "addr", "show"]).output() {
        for line in String::from_utf8_lossy(&o.stdout).lines() {
            // "2: eth0    inet 192.168.1.5/24 brd ..."
            let mut parts = line.split_whitespace();
            while let Some(tok) = parts.next() {
                if tok == "inet" {
                    if let Some(cidr) = parts.next() {
                        if let Some(addr) = cidr.split('/').next() {
                            if localservers::ipv4_to_number(addr).is_some() {
                                out.push(addr.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

/// Private interfaces (address, netmask, broadcast) — `privateInterfaces`.
fn private_interfaces() -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    if cfg!(windows) {
        if let Ok(o) = Command::new("ipconfig").no_window().output() {
            let text = String::from_utf8_lossy(&o.stdout);
            for (addr, mask) in parse_ipconfig_ipv4(&text) {
                let Some(mask) = mask else { continue };
                if localservers::is_private_ipv4(&addr) && out.len() < MAX_INTERFACES {
                    // broadcast_address refuses a 0.0.0.0 mask.
                    if let Some(b) = localservers::broadcast_address(&addr, &mask) {
                        out.push((addr, mask, b));
                    }
                }
            }
        }
        return out;
    }
    if let Ok(o) = Command::new("ip").no_window().args(["-o", "-4", "addr", "show"]).output() {
        for line in String::from_utf8_lossy(&o.stdout).lines() {
            let toks: Vec<&str> = line.split_whitespace().collect();
            let mut addr: Option<String> = None;
            let mut brd: Option<String> = None;
            for (i, t) in toks.iter().enumerate() {
                match *t {
                    "inet" => {
                        addr = toks.get(i + 1).and_then(|s| s.split('/').next()).map(String::from)
                    }
                    "brd" => brd = toks.get(i + 1).map(|s| s.to_string()),
                    _ => {}
                }
            }
            if let (Some(a), Some(b)) = (addr, brd) {
                if localservers::is_private_ipv4(&a) && out.len() < MAX_INTERFACES {
                    // netmask isn't printed by `ip -o`; derive it from the prefix.
                    let prefix: u32 = toks
                        .iter()
                        .position(|t| *t == "inet")
                        .and_then(|i| toks.get(i + 1))
                        .and_then(|s| s.split('/').nth(1))
                        .and_then(|p| p.parse().ok())
                        .unwrap_or(24);
                    let mask = prefix_mask(prefix);
                    out.push((a, mask, b));
                }
            }
        }
    }
    out
}

/// `ipconfig` IPv4 addresses with the mask on the line after each, by layout
/// rather than label: labels are localized ("Subnet Mask", "Masque de
/// sous-réseau", "Subnetzmaske") and arrive in the OEM code page, but every
/// locale keeps "IPv4" in the address label and puts the mask right below.
fn parse_ipconfig_ipv4(text: &str) -> Vec<(String, Option<String>)> {
    /// The dotted quad after the last ':' ("(Preferred)" and the like dropped).
    fn value(line: &str) -> Option<String> {
        let v = line.rsplit(':').next()?.trim();
        let v: String = v.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
        localservers::ipv4_to_number(&v).is_some().then_some(v)
    }
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let mut out = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if !l.contains("IPv4") {
            continue;
        }
        let Some(addr) = value(l) else { continue };
        let mask = lines.get(i + 1).and_then(|n| value(n));
        out.push((addr, mask));
    }
    out
}

fn prefix_mask(prefix: u32) -> String {
    // A /0 would shift by 32, which panics.
    let mask = match prefix {
        0 => 0,
        p if p >= 32 => u32::MAX,
        p => u32::MAX << (32 - p),
    };
    localservers::number_to_ipv4(mask)
}

/// `broadcastInfo` — send A2S_INFO to each (broadcast,port), collect replies.
fn broadcast_info(
    targets: &[(String, u16)],
    window: Duration,
    own: &HashSet<String>,
    ifaces: &[(String, String, String)],
    max_responders: usize,
) -> Vec<(String, u16)> {
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else { return Vec::new() };
    let _ = sock.set_broadcast(true);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(100)));
    let req = a2s::info_request(None);
    for (addr, port) in targets {
        let _ = sock.send_to(&req, format!("{addr}:{port}"));
    }
    let deadline = Instant::now() + window;
    let mut found: Vec<(String, u16)> = Vec::new();
    let mut seen = HashSet::new();
    while Instant::now() < deadline && found.len() < max_responders {
        let mut buf = [0u8; 2048];
        match sock.recv_from(&mut buf) {
            Ok((n, from)) => {
                let addr = from.ip().to_string();
                let a = Ipv4Addr::from([0; 4]);
                let _ = a;
                let accept = localservers::is_private_ipv4(&addr)
                    && !own.contains(&addr)
                    && ifaces
                        .iter()
                        .any(|(iaddr, mask, _)| localservers::in_subnet(&addr, iaddr, mask));
                if !accept {
                    continue;
                }
                if a2s::classify_reply(&buf[..n]).is_some() && seen.insert((addr.clone(), from.port()))
                {
                    found.push((addr, from.port()));
                }
            }
            Err(_) => continue,
        }
    }
    found
}

fn register_local_server(state: &ModState, server: &localservers::InspectedServer) -> Option<String> {
    if server.local_folders.is_empty() {
        return None;
    }
    let mut map = state.local_server_keys.lock().unwrap_or_else(|e| e.into_inner());
    for (key, e) in map.iter_mut() {
        if e.pid == server.pid && e.game_port == server.game_port {
            e.folders = server
                .local_folders
                .iter()
                .map(|f| LocalModFolder {
                    label: f.label.clone(),
                    link_name: f.link_name.clone(),
                    path: f.path.clone(),
                })
                .collect();
            e.seen_at = now_ms();
            return Some(key.clone());
        }
    }
    // 16 random bytes → 32 hex chars, matching the renderer's key regex.
    let mut buf = [0u8; 16];
    use std::time::SystemTime;
    // rand-free entropy: pid + time + stack address — fine for an opaque key.
    let seed = now_ms() ^ (server.pid as u64) << 32;
    for (i, b) in buf.iter_mut().enumerate() {
        *b = ((seed >> (i % 8 * 8)) as u8) ^ (i as u8 * 37) ^ (seed as u8).wrapping_mul(i as u8 + 1);
    }
    // Mix once more with a second timestamp read.
    let t2 = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(1);
    for (i, b) in buf.iter_mut().enumerate() {
        *b ^= (t2 >> (i % 8 * 8)) as u8;
    }
    let key: String = buf.iter().map(|b| format!("{b:02x}")).collect();
    map.insert(
        key.clone(),
        LocalServerEntry {
            pid: server.pid,
            game_port: server.game_port,
            folders: server
                .local_folders
                .iter()
                .map(|f| LocalModFolder {
                    label: f.label.clone(),
                    link_name: f.link_name.clone(),
                    path: f.path.clone(),
                })
                .collect(),
            seen_at: now_ms(),
        },
    );
    Some(key)
}

fn probe_from_query(
    ip: &str,
    query_port: u16,
    source: &str,
    answer: &DayZQueryResult,
    local: Option<&localservers::InspectedServer>,
    key: Option<String>,
    requested_game_port: Option<u16>,
) -> Value {
    let info = &answer.info;
    let from_rules: Option<Vec<Value>> = answer.rules.as_ref().map(|r| {
        r.mods
            .iter()
            .filter(|m| m.workshop_id > 0)
            .map(|m| json!({ "workshopId": m.workshop_id, "name": m.name }))
            .collect()
    });
    let game_port = info
        .game_port
        .or_else(|| local.map(|l| l.game_port).filter(|p| *p > 0))
        .or(requested_game_port)
        .unwrap_or(0);
    json!({
        "ip": ip,
        "gamePort": game_port,
        "queryPort": query_port,
        "source": source,
        "online": true,
        "name": if !info.name.is_empty() { info.name.clone() } else {
            local.and_then(|l| l.config.as_ref().and_then(|c| c.hostname.clone()))
                .filter(|h| !h.is_empty())
                .unwrap_or_else(|| format!("{}:{}", ip, info.game_port.unwrap_or(query_port)))
        },
        "map": info.map,
        "players": info.players,
        "maxPlayers": info.max_players,
        "version": info.version,
        "appId": info.app_id,
        "edition": if let Some(id) = info.app_id {
            match a2s::edition_from_app_id(Some(id)) {
                a2s::GameEdition::Experimental => "experimental",
                _ => "stable",
            }.to_string()
        } else if local.map(|l| l.experimental).unwrap_or(false) {
            "experimental".to_string()
        } else { "stable".to_string() },
        "passwordProtected": info.password_protected
            || local.and_then(|l| l.config.as_ref().map(|c| c.has_password)).unwrap_or(false),
        "firstPerson": info.keywords.iter().any(|k| k == "no3rd"),
        "pingMs": answer.ping_ms,
        "mods": match from_rules {
            Some(m) => json!(m),
            None => local.map(|l| Value::Array(l.workshop_mods.iter().map(|m| json!({
                "workshopId": m.workshop_id, "name": m.name })).collect::<Vec<_>>()))
                .unwrap_or(Value::Null),
        },
        "unpublishedMods": local
            .map(|l| l.local_folders.iter().map(|f| json!({ "name": f.label })).collect::<Vec<_>>())
            .unwrap_or_else(|| answer.rules.as_ref().map(|r| r.mods.iter()
                .filter(|m| m.workshop_id == 0)
                .map(|m| json!({ "name": m.name })).collect::<Vec<_>>()).unwrap_or_default()),
        "modsSource": if answer.rules.is_some() { "rules" } else if local.is_some() { "process" } else { "none" },
        "modsComplete": answer.rules.as_ref().map(|r| r.complete).unwrap_or(local.is_some()),
        "localServerKey": key,
    })
}

fn probe_from_process(server: &localservers::InspectedServer, key: Option<String>) -> Value {
    json!({
        "ip": LOOPBACK,
        "gamePort": server.game_port,
        "queryPort": server.query_port,
        "source": "process",
        "online": false,
        "name": server.config.as_ref().and_then(|c| c.hostname.clone())
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| format!("DayZServer :{}", server.game_port)),
        "map": "",
        "players": 0,
        "maxPlayers": server.config.as_ref().and_then(|c| c.max_players).unwrap_or(0),
        "version": "",
        "appId": Value::Null,
        "edition": if server.experimental { "experimental" } else { "stable" },
        "passwordProtected": server.config.as_ref().map(|c| c.has_password).unwrap_or(false),
        "firstPerson": false,
        "pingMs": Value::Null,
        "mods": server.workshop_mods.iter().map(|m| json!({
            "workshopId": m.workshop_id, "name": m.name })).collect::<Vec<_>>(),
        "unpublishedMods": server.local_folders.iter().map(|f| json!({ "name": f.label }))
            .collect::<Vec<_>>(),
        "modsSource": "process",
        "modsComplete": true,
        "localServerKey": key,
    })
}

/// `discoverLocalServers` — processes first, then loopback answers, then LAN.
pub fn discover_local_servers(state: &AppState2, lan: bool) -> Value {
    // One run at a time: a call that arrives during a run waits for it and
    // then takes its answer from the 3 s cache below instead of scanning again.
    static RUNNING: Mutex<()> = Mutex::new(());
    let _running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    // A call within 3 s of the last run gets the same answer again.
    {
        let last = state.discovery.last_run.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((last_lan, at, result)) = &*last {
            if *last_lan == lan && now_ms().saturating_sub(*at) < MIN_DISCOVERY_INTERVAL_MS {
                return result.clone();
            }
        }
    }
    let started = Instant::now();
    let inspected = localservers::inspect_server_processes();

    let mut ports: Vec<u16> = inspected.iter().map(|s| s.query_port).collect();
    for p in localservers::LOCAL_QUERY_PORTS {
        if !ports.contains(p) {
            ports.push(*p);
        }
    }
    let answers: Vec<(u16, Option<DayZQueryResult>)> = ports
        .iter()
        .map(|&p| (p, query_dayz_server(LOOPBACK, p, LOOPBACK_TIMEOUT)))
        .collect();

    let mut servers = Vec::new();
    let mut taken_game_ports = HashSet::new();
    let mut keep_keys = HashSet::new();

    for server in &inspected {
        if taken_game_ports.contains(&server.game_port) {
            continue;
        }
        let answer = answers
            .iter()
            .find(|(_, r)| r.as_ref().and_then(|a| a.info.game_port) == Some(server.game_port))
            .or_else(|| {
                answers.iter().find(|(p, r)| {
                    *p == server.query_port
                        && r.as_ref().map(|a| a.info.game_port.is_none()).unwrap_or(false)
                })
            });
        let key = register_local_server(&state.mods, server);
        if let Some(k) = &key {
            keep_keys.insert(k.clone());
        }
        match answer {
            Some((port, Some(result))) => servers.push(probe_from_query(
                LOOPBACK, *port, "process", result, Some(server), key, None,
            )),
            _ => servers.push(probe_from_process(server, key)),
        }
        taken_game_ports.insert(server.game_port);
    }

    for (port, result) in &answers {
        let Some(r) = result else { continue };
        let Some(game_port) = r.info.game_port else { continue };
        if taken_game_ports.contains(&game_port) {
            continue;
        }
        servers.push(probe_from_query(LOOPBACK, *port, "loopback", r, None, None, None));
        taken_game_ports.insert(game_port);
    }

    // Registry GC — keys whose server vanished live REGISTRY_TTL_MS longer.
    {
        let mut map = state.mods.local_server_keys.lock().unwrap_or_else(|e| e.into_inner());
        let now = now_ms();
        map.retain(|k, e| keep_keys.contains(k) || now.saturating_sub(e.seen_at) <= REGISTRY_TTL_MS);
    }

    if lan {
        let ifaces = private_interfaces();
        let own: HashSet<String> = ifaces.iter().map(|(a, _, _)| a.clone()).collect();
        let targets: Vec<(String, u16)> = ifaces
            .iter()
            .flat_map(|(_, _, b)| {
                localservers::LOCAL_QUERY_PORTS.iter().map(move |p| (b.clone(), *p))
            })
            .collect();
        let responders = broadcast_info(&targets, LAN_WINDOW, &own, &ifaces, 32);
        let mut seen = HashSet::new();
        let deadline = Instant::now() + LAN_TOTAL_TIMEOUT;
        for chunk in responders.chunks(8) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let timeout = left.min(LAN_QUERY_TIMEOUT);
            // The chunk's responders in parallel; results kept in chunk order.
            let answers: Vec<Option<DayZQueryResult>> = std::thread::scope(|s| {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|(addr, port)| s.spawn(move || query_dayz_server(addr, *port, timeout)))
                    .collect();
                handles.into_iter().map(|h| h.join().ok().flatten()).collect()
            });
            for ((addr, port), answer) in chunk.iter().zip(answers) {
                let Some(r) = answer else { continue };
                let Some(game_port) = r.info.game_port else { continue };
                if !seen.insert(format!("{addr}:{game_port}")) {
                    continue;
                }
                servers.push(probe_from_query(addr, *port, "lan", &r, None, None, None));
            }
        }
    }

    let servers: Vec<Value> = servers
        .into_iter()
        .filter(|s| s.get("gamePort").and_then(Value::as_u64).unwrap_or(0) > 0)
        .collect();
    let result = json!({
        "servers": servers,
        "scannedPorts": ports,
        "lanScanned": lan,
        "tookMs": started.elapsed().as_millis() as u64,
    });
    *state.discovery.last_run.lock().unwrap_or_else(|e| e.into_inner()) =
        Some((lan, now_ms(), result.clone()));
    result
}

/// `queryAddress` — rate-limited; answer accepted only when game ports match.
pub fn query_address(state: &AppState2, host: &str, game_port: u16, query_port_hint: Option<u16>) -> Value {
    {
        let mut times = state.discovery.lookup_times.lock().unwrap_or_else(|e| e.into_inner());
        let now = now_ms();
        times.retain(|t| now.saturating_sub(*t) <= LOOKUP_WINDOW_MS);
        if times.len() >= LOOKUP_LIMIT {
            return json!({ "ok": false, "reason": "rate-limited", "triedPorts": [] });
        }
        times.push(now);
    }
    let ip = match resolve_ipv4(host) {
        Some(ip) => ip,
        None => return json!({ "ok": false, "reason": "dns", "triedPorts": [] }),
    };
    if !localservers::is_queryable_ipv4(&ip) {
        return json!({ "ok": false, "reason": "rejected", "triedPorts": [] });
    }

    let ports = localservers::candidate_query_ports(game_port, query_port_hint);
    let answers: Vec<(u16, Option<DayZQueryResult>)> = ports
        .iter()
        .map(|&p| (p, query_dayz_server(&ip, p, ADDRESS_TIMEOUT)))
        .collect();
    let matched = answers
        .iter()
        .find(|(_, r)| r.as_ref().and_then(|a| a.info.game_port) == Some(game_port))
        .or_else(|| {
            answers.iter().find(|(p, r)| {
                Some(*p) == query_port_hint
                    && r.as_ref().map(|a| a.info.game_port.is_none()).unwrap_or(false)
            })
        });
    match matched {
        Some((port, Some(result))) => {
            let mut probe = probe_from_query(&ip, *port, "address", result, None, None, Some(game_port));
            // Typed address on this machine still gets its local mods.
            if is_this_machine(&ip) {
                if let Some((key, entry)) = find_registered(&state.mods, game_port) {
                    probe["unpublishedMods"] = json!(entry
                        .folders
                        .iter()
                        .map(|f| json!({ "name": f.label }))
                        .collect::<Vec<_>>());
                    probe["localServerKey"] = json!(key);
                }
            }
            json!({ "ok": true, "server": probe })
        }
        _ => {
            let mismatch = answers.iter().any(|(_, r)| r.is_some());
            json!({ "ok": false, "reason": if mismatch { "mismatch" } else { "timeout" }, "triedPorts": ports })
        }
    }
}

fn find_registered(state: &ModState, game_port: u16) -> Option<(String, LocalServerEntry)> {
    state
        .local_server_keys
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(_, e)| e.game_port == game_port)
        .map(|(k, e)| (k.clone(), e.clone()))
}

fn resolve_ipv4(host: &str) -> Option<String> {
    if localservers::ipv4_to_number(host).is_some() {
        return Some(host.to_string());
    }
    if host.eq_ignore_ascii_case("localhost") {
        return Some(LOOPBACK.to_string());
    }
    (host, 0)
        .to_socket_addrs()
        .ok()?
        .find_map(|a| match a.ip() {
            std::net::IpAddr::V4(v4) => Some(v4.to_string()),
            _ => None,
        })
}

/// Trait object anchor — `AppState` forward use.
pub type AppState2 = crate::AppState;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipconfig_parsed_by_layout_in_any_locale() {
        let french = "Configuration IP de Windows\r\n\r\nCarte Ethernet Ethernet :\r\n\r\n   Suffixe DNS propre à la connexion. . . : home\r\n   Adresse IPv6 de liaison locale. . . . .: fe80::1c2d:3e4f:5a6b:7c8d%12\r\n   Adresse IPv4. . . . . . . . . . . . . .: 192.168.1.42\r\n   Masque de sous-réseau. . . . . . . . . : 255.255.255.0\r\n   Passerelle par défaut. . . . . . . . . : 192.168.1.1\r\n";
        let german = "Windows-IP-Konfiguration\r\n\r\nEthernet-Adapter Ethernet:\r\n\r\n   Verbindungsspezifisches DNS-Suffix: fritz.box\r\n   IPv4-Adresse  . . . . . . . . . . : 10.0.0.7\r\n   Subnetzmaske  . . . . . . . . . . : 255.255.0.0\r\n   Standardgateway . . . . . . . . . : 10.0.0.1\r\n";
        assert_eq!(
            parse_ipconfig_ipv4(french),
            vec![("192.168.1.42".to_string(), Some("255.255.255.0".to_string()))]
        );
        assert_eq!(
            parse_ipconfig_ipv4(german),
            vec![("10.0.0.7".to_string(), Some("255.255.0.0".to_string()))]
        );
        // `ipconfig /all` style suffix, and an address with no mask below it.
        let odd = "   IPv4 Address. . . : 172.16.0.9(Preferred)\r\n   Lease Obtained. . : Monday\r\n";
        assert_eq!(parse_ipconfig_ipv4(odd), vec![("172.16.0.9".to_string(), None)]);
    }

    #[test]
    fn prefix_mask_handles_the_edges() {
        assert_eq!(prefix_mask(0), "0.0.0.0");
        assert_eq!(prefix_mask(24), "255.255.255.0");
        assert_eq!(prefix_mask(32), "255.255.255.255");
    }
}
