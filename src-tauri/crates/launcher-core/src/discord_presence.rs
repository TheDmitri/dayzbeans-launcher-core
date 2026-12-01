//! Port of `discord-service.ts`'s `buildPresence` — the activity payload the
//! Discord client gets. Pure JSON building so the table of states is testable;
//! transport (Discord IPC socket) lives in the app crate.

use serde_json::{json, Map, Value};

const LAUNCHER_URL: &str = "https://dayzbeanslauncher.com";

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max - 3).collect();
    out.push_str("...");
    out
}

fn as_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}
fn as_u64(v: &Value, key: &str) -> Option<u64> {
    v.get(key).and_then(Value::as_u64)
}
fn as_bool(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// Build the activity JSON the IPC layer sends to Discord. `data` is the
/// PresenceData shape (`{state, serverName?, ...}`), `hide_server` is the
/// privacy flag (`settings.hideDiscordServerDetails`), `start_ts` the session
/// start epoch-ms the 'browsing' presence anchors to.
pub fn build_presence(data: &Value, hide_server: bool, start_ts: i64) -> Value {
    let state = as_str(data, "state").unwrap_or("browsing");
    let server_name = as_str(data, "serverName");
    let server_ip = as_str(data, "serverIp");
    let server_port = as_u64(data, "serverPort");
    let player_count = as_u64(data, "playerCount");
    let max_players = as_u64(data, "maxPlayers");
    let mod_count = as_u64(data, "modCount");
    let download_progress = data.get("downloadProgress").and_then(Value::as_f64);
    let is_premium_server = as_bool(data, "isPremiumServer");

    let mut buttons = Vec::new();
    if !hide_server
        && server_ip.is_some()
        && server_port.is_some()
        && matches!(state, "viewing" | "connecting" | "playing")
    {
        buttons.push(json!({
            "label": "Join Server",
            "url": format!("dayzbeans://server/connect/{}:{}", server_ip.unwrap(), server_port.unwrap()),
        }));
    }
    buttons.push(json!({ "label": "Get DayZ Beans Launcher", "url": LAUNCHER_URL }));

    // Premium servers get their name as the large-image text (title); that
    // must never happen when hiding server details.
    let is_premium = !hide_server && is_premium_server && server_name.is_some();

    let mut presence = Map::new();
    presence.insert("details".into(), Value::Null); // filled per state below
    presence.insert("state".into(), Value::Null);
    presence.insert("startTimestamp".into(), json!(0i64));
    presence.insert("largeImageKey".into(), json!("dayz_beans_launcher"));
    presence.insert(
        "largeImageText".into(),
        json!(if is_premium { truncate(server_name.unwrap(), 128) } else { "DayZ Beans Launcher".to_string() }),
    );
    presence.insert("smallImageKey".into(), json!("dayz_icon"));
    presence.insert("smallImageText".into(), json!(if is_premium { "via DayZ Beans Launcher" } else { "DayZ" }));
    presence.insert("instance".into(), json!(false));
    presence.insert("buttons".into(), Value::Array(buttons));

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    match state {
        "browsing" => {
            presence["details"] = json!("Browsing Servers");
            presence["state"] = json!("Looking for a server to join");
            presence["startTimestamp"] = json!(start_ts);
        }
        "viewing" => {
            presence["details"] = json!(
                if is_premium || hide_server {
                    "Viewing Server".to_string()
                } else {
                    server_name.map(|n| format!("Viewing: {}", truncate(n, 50))).unwrap_or_else(|| "Viewing Server".into())
                }
            );
            presence["state"] = json!(match (player_count, max_players) {
                (Some(p), Some(m)) => format!("{p}/{m} players"),
                _ => "Checking server info".to_string(),
            });
            presence["startTimestamp"] = json!(start_ts);
        }
        "connecting" => {
            presence["details"] = json!(if is_premium || hide_server { "Connecting..." } else { "Connecting to Server" });
            presence["state"] = json!(
                if is_premium || hide_server {
                    "Preparing to join".to_string()
                } else {
                    server_name.map(|n| truncate(n, 50)).unwrap_or_else(|| "Preparing to join...".into())
                }
            );
            presence["startTimestamp"] = json!(now);
        }
        "downloading" => {
            presence["details"] = json!("Downloading Mods");
            presence["state"] = json!(match download_progress {
                Some(p) => format!("Progress: {p}%"),
                None => match mod_count {
                    Some(c) => format!("{c} mods to download"),
                    None => "Preparing downloads...".to_string(),
                },
            });
            presence["startTimestamp"] = json!(now);
        }
        "playing" => {
            presence["details"] = json!("Playing DayZ");
            presence["state"] = json!(if is_premium || hide_server {
                match (player_count, max_players) {
                    (Some(p), Some(m)) => format!("{p}/{m} players"),
                    _ => "In-game".to_string(),
                }
            } else {
                server_name.map(|n| truncate(n, 50)).unwrap_or_else(|| "In-game".into())
            });
            presence["startTimestamp"] = json!(now);
        }
        "mods" => {
            presence["details"] = json!("Managing Mods");
            presence["state"] = json!(match mod_count {
                Some(c) => format!("{c} mods subscribed"),
                None => "Browsing Workshop".to_string(),
            });
            presence["startTimestamp"] = json!(start_ts);
        }
        _ => {
            presence["details"] = json!("DayZ Beans Launcher");
            presence["state"] = json!("Idle");
            presence["startTimestamp"] = json!(start_ts);
        }
    }
    Value::Object(presence)
}

/// The `build_presence` shape is the one `discord-service.ts` hands to
/// @xhayper/discord-rpc, which converts it before it reaches the socket
/// (ClientUser.setActivity). This is that conversion: the raw IPC activity
/// Discord reads. Sent as-is, Discord kept the text but dropped the camelCase
/// keys, so the presence had no images and no elapsed time.
pub fn to_ipc_activity(presence: &Value, now_ms: i64) -> Value {
    let mut out = Map::new();
    out.insert("type".into(), json!(0));
    out.insert("created_at".into(), json!(now_ms));
    out.insert("instance".into(), json!(as_bool(presence, "instance")));
    for key in ["details", "state"] {
        if let Some(v) = as_str(presence, key).filter(|v| !v.is_empty()) {
            out.insert(key.into(), json!(v));
        }
    }
    let mut timestamps = Map::new();
    for (from, to) in [("startTimestamp", "start"), ("endTimestamp", "end")] {
        if let Some(v) = presence.get(from).and_then(Value::as_i64).filter(|v| *v > 0) {
            timestamps.insert(to.into(), json!(v));
        }
    }
    if !timestamps.is_empty() {
        out.insert("timestamps".into(), Value::Object(timestamps));
    }
    let mut assets = Map::new();
    for (from, to) in [
        ("largeImageKey", "large_image"),
        ("smallImageKey", "small_image"),
        ("largeImageText", "large_text"),
        ("smallImageText", "small_text"),
    ] {
        if let Some(v) = as_str(presence, from).filter(|v| !v.is_empty()) {
            assets.insert(to.into(), json!(v));
        }
    }
    if !assets.is_empty() {
        out.insert("assets".into(), Value::Object(assets));
    }
    if let Some(buttons) = presence.get("buttons").and_then(Value::as_array).filter(|b| !b.is_empty()) {
        out.insert("buttons".into(), Value::Array(buttons.clone()));
    }
    Value::Object(out)
}
