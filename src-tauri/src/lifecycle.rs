//! App-lifecycle pieces Electron's main process gave the launcher for free:
//! events held until the page listens, the saved window bounds, and crash
//! reports for the Rust side.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use launcher_core::process::NoWindow;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, WebviewWindow};

// ---------------------------------------------------------------------------
// Buffered events
// ---------------------------------------------------------------------------
//
// Tauri drops an event no page is listening for. Electron held these until the
// renderer was ready (pendingProtocolUrl, deep-sleep's sendToApp queue): a
// `dayzbeans://` link that starts the app, one that arrives while the webview
// is parked on about:blank, the startup update notice shown during the splash.

/// The Angular app (not the splash, not a deep-sleep park) finished loading
/// at least once — startup work that reports to the page waits for it.
static APP_PAGE_LOADED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The splash (loading.html) finished loading — its veil and logo are ready
/// to paint, so showing the window no longer reveals the bare window colour.
static SPLASH_LOADED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn note_page_loaded(url: &str) {
    if url.contains("loading.html") {
        SPLASH_LOADED.store(true, std::sync::atomic::Ordering::SeqCst);
    } else if !url.starts_with("about:") {
        APP_PAGE_LOADED.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Block until the splash has loaded, or `max` passes. A cold WebKitGTK start
/// (AppImage) can take seconds to bring up its web process; a fixed delay
/// showed the empty window for that long.
pub fn wait_for_splash(max: std::time::Duration) {
    let start = std::time::Instant::now();
    while !SPLASH_LOADED.load(std::sync::atomic::Ordering::SeqCst) && start.elapsed() < max {
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

/// Block until the app page has loaded, or `max` passes (a minimized start
/// still loads it; the cap is for a page that never comes up).
pub fn wait_for_app_page(max: std::time::Duration) {
    let start = std::time::Instant::now();
    while !APP_PAGE_LOADED.load(std::sync::atomic::Ordering::SeqCst) && start.elapsed() < max {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// Channels held for the page instead of dropped.
pub const BUFFERED_CHANNELS: &[&str] = &["protocol-action", "update-available", "event-reminder-open"];

/// Per channel: is the current page subscribed, and what it has not seen yet.
#[derive(Default)]
pub struct PendingEvents {
    inner: Mutex<PendingInner>,
}

#[derive(Default)]
struct PendingInner {
    subscribed: HashSet<String>,
    queued: HashMap<String, Vec<Value>>,
}

/// A page never needs more than the last few of any of these.
const MAX_QUEUED_PER_CHANNEL: usize = 8;

impl PendingEvents {
    /// The page went away (navigation, reload, deep-sleep park): nothing is
    /// listening any more until it subscribes again.
    pub fn page_unloaded(&self) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).subscribed.clear();
    }

    /// The page subscribed to `channel`: hand it what it missed.
    pub fn subscribe(&self, channel: &str) -> Vec<Value> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.subscribed.insert(channel.to_string());
        inner.queued.remove(channel).unwrap_or_default()
    }

    /// True when the payload should be emitted now; otherwise it is queued.
    fn deliver_or_queue(&self, channel: &str, payload: &Value) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.subscribed.contains(channel) {
            return true;
        }
        let q = inner.queued.entry(channel.to_string()).or_default();
        q.push(payload.clone());
        if q.len() > MAX_QUEUED_PER_CHANNEL {
            q.remove(0);
        }
        false
    }
}

/// Emit on a buffered channel: straight to a listening page, else held.
pub fn emit_buffered(app: &AppHandle, channel: &str, payload: Value) {
    let pending = app.state::<PendingEvents>();
    if pending.deliver_or_queue(channel, &payload) {
        let _ = app.emit(channel, payload);
    }
}

// ---------------------------------------------------------------------------
// Event-reminder open request
// ---------------------------------------------------------------------------

/// Electron opened the event only when its reminder notification was clicked.
/// Tauri's desktop notifications report no clicks, so the request waits for
/// the player to come back to the launcher (focus) within this window, rather
/// than yanking the UI to the event the moment the notification fires.
pub const REMINDER_OPEN_WINDOW: std::time::Duration = std::time::Duration::from_secs(15 * 60);

#[derive(Default)]
pub struct ReminderOpen {
    pending: Mutex<Option<(Value, std::time::Instant)>>,
}

impl ReminderOpen {
    pub fn set(&self, request: Value) {
        *self.pending.lock().unwrap_or_else(|e| e.into_inner()) = Some((request, std::time::Instant::now()));
    }

    pub fn take_recent(&self) -> Option<Value> {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .filter(|(_, at)| at.elapsed() <= REMINDER_OPEN_WINDOW)
            .map(|(req, _)| req)
    }
}

// ---------------------------------------------------------------------------
// Window bounds
// ---------------------------------------------------------------------------
//
// Same store key and shape as Electron's saveWindowBounds (`windowBounds`,
// logical pixels), so a migrated config.json brings the window back where the
// Electron build left it. Default is maximized, like Electron's DEFAULT_BOUNDS.

pub const WINDOW_BOUNDS_KEY: &str = "windowBounds";

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub is_maximized: bool,
}

impl WindowBounds {
    pub fn from_json(v: &Value) -> Option<Self> {
        Some(Self {
            x: v.get("x")?.as_f64()?,
            y: v.get("y")?.as_f64()?,
            width: v.get("width").and_then(Value::as_f64).unwrap_or(1600.0),
            height: v.get("height").and_then(Value::as_f64).unwrap_or(900.0),
            is_maximized: v.get("isMaximized").and_then(Value::as_bool).unwrap_or(true),
        })
    }

    pub fn to_json(self) -> Value {
        json!({
            "x": self.x.round(),
            "y": self.y.round(),
            "width": self.width.round(),
            "height": self.height.round(),
            "isMaximized": self.is_maximized,
        })
    }
}

/// Apply the saved bounds before the window is first shown. Off-screen
/// positions fall back to the default (maximized), as in getSavedWindowBounds.
pub fn restore_window_bounds(window: &WebviewWindow, saved: Option<Value>) {
    let bounds = saved.as_ref().and_then(WindowBounds::from_json);
    let monitors: Vec<(f64, f64, f64, f64)> = window
        .available_monitors()
        .unwrap_or_default()
        .iter()
        .map(|m| {
            let scale = m.scale_factor();
            let p = m.position().to_logical::<f64>(scale);
            let s = m.size().to_logical::<f64>(scale);
            (p.x, p.y, s.width, s.height)
        })
        .collect();
    match bounds.filter(|b| bounds_visible(b, &monitors)) {
        Some(b) => {
            let _ = window.set_size(LogicalSize::new(b.width.max(900.0), b.height.max(600.0)));
            let _ = window.set_position(LogicalPosition::new(b.x, b.y));
            if b.is_maximized {
                let _ = window.maximize();
            }
        }
        None => {
            let _ = window.maximize();
        }
    }
}

/// Electron's visibility test: the saved top-left (with 100 px slack) falls
/// inside some display.
pub fn bounds_visible(b: &WindowBounds, monitors: &[(f64, f64, f64, f64)]) -> bool {
    monitors.iter().any(|&(x, y, w, h)| {
        b.x >= x - 100.0 && b.x < x + w && b.y >= y - 100.0 && b.y < y + h
    })
}

/// The window's current bounds; a maximized window keeps its last restored
/// rectangle (the one already saved) and only flips the flag.
pub fn current_window_bounds(window: &WebviewWindow, previous: Option<Value>) -> Option<WindowBounds> {
    let maximized = window.is_maximized().ok()?;
    if maximized || window.is_minimized().unwrap_or(false) {
        let prev = previous.as_ref().and_then(WindowBounds::from_json);
        return Some(WindowBounds {
            is_maximized: maximized,
            ..prev.unwrap_or(WindowBounds { x: 0.0, y: 0.0, width: 1600.0, height: 900.0, is_maximized: maximized })
        });
    }
    let scale = window.scale_factor().ok()?;
    let pos = window.outer_position().ok()?.to_logical::<f64>(scale);
    let size = window.inner_size().ok()?.to_logical::<f64>(scale);
    Some(WindowBounds { x: pos.x, y: pos.y, width: size.width, height: size.height, is_maximized: false })
}

// ---------------------------------------------------------------------------
// Crash reports (GlitchTip)
// ---------------------------------------------------------------------------
//
// Electron posted main-process errors to GlitchTip as a minimal Sentry
// envelope (sentry.ts). A Rust panic is written to disk by the panic hook —
// the process may be on its way down — and a background pass uploads what is
// pending, now and at the next launch. Opt-out: `settings.crashReporting`.

const PRODUCTION_DSN: &str = "https://c27be1a984574273bcd96bbe49f75c60@glitchtip.dayzbeanslauncher.com/1";
const DEVELOPMENT_DSN: &str = "https://d48872f28f124e1080998a4f1b6ac11e@glitchtip.dayzbeanslauncher.com/2";

pub fn crash_dir(log_dir: &Path) -> PathBuf {
    log_dir.join("pending-crashes")
}

/// `https://key@host/project` → the envelope endpoint.
pub fn envelope_url(dsn: &str) -> Option<String> {
    let rest = dsn.strip_prefix("https://")?;
    let (key, rest) = rest.split_once('@')?;
    let (host, project) = rest.split_once('/')?;
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_hexdigit()) || !project.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(format!("https://{host}/api/{project}/envelope/?sentry_key={key}&sentry_version=7"))
}

fn dsn(production: bool) -> &'static str {
    if production {
        PRODUCTION_DSN
    } else {
        DEVELOPMENT_DSN
    }
}

/// The Sentry envelope for one panic, in sentry.ts' buildEvent shape.
pub fn panic_envelope(message: &str, location: &str, release: &str, environment: &str, now_ms: u64) -> String {
    let event_id: String = (0..32)
        .map(|_| char::from_digit(rand::random::<u32>() % 16, 16).unwrap_or('0'))
        .collect();
    let event = json!({
        "event_id": event_id,
        "timestamp": now_ms as f64 / 1000.0,
        "platform": "native",
        "level": "fatal",
        "server_name": "redacted",
        "release": release,
        "environment": environment,
        "tags": { "process": "main", "runtime": "tauri" },
        "sdk": { "name": "dzbl-minimal-envelope", "version": "1.0.0" },
        "exception": { "values": [{
            "type": "panic",
            "value": message,
            "stacktrace": { "frames": [{ "filename": location, "in_app": true }] },
        }]},
    });
    let payload = event.to_string();
    format!(
        "{}\n{}\n{}",
        json!({ "event_id": event_id }),
        json!({ "type": "event", "length": payload.len() }),
        payload
    )
}

/// Write the envelope for a panic; called from the panic hook, so no locks
/// and no network here.
pub fn record_panic(dir: &Path, envelope: &str, now_ms: u64) {
    let _ = std::fs::create_dir_all(dir);
    let _ = std::fs::write(dir.join(format!("{now_ms}-{}.envelope", std::process::id())), envelope);
}

/// Upload and delete every pending envelope. Reporting disabled → the files
/// are deleted unsent, matching "disabled means nothing is sent".
pub fn upload_pending_crashes(dir: &Path, enabled: bool, production: bool) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let url = envelope_url(dsn(production));
    for e in entries.flatten() {
        let path = e.path();
        if path.extension().and_then(|x| x.to_str()) != Some("envelope") {
            continue;
        }
        if enabled {
            if let Some(url) = &url {
                let sent = std::process::Command::new("curl")
                    .no_window()
                    .args(["-fsS", "--max-time", "10", "--proto", "=https", "-X", "POST"])
                    .args(["-H", "Content-Type: application/x-sentry-envelope"])
                    .arg("--data-binary")
                    .arg(format!("@{}", path.display()))
                    .arg("--")
                    .arg(url)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                if !sent {
                    continue; // keep it for the next pass
                }
            }
        }
        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffered_events_wait_for_a_subscriber() {
        let p = PendingEvents::default();
        assert!(!p.deliver_or_queue("protocol-action", &json!(1)));
        assert_eq!(p.subscribe("protocol-action"), vec![json!(1)]);
        assert!(p.deliver_or_queue("protocol-action", &json!(2)), "a subscribed page gets it live");
        assert!(p.subscribe("protocol-action").is_empty(), "nothing replayed twice");
        p.page_unloaded();
        assert!(!p.deliver_or_queue("protocol-action", &json!(3)));
        assert_eq!(p.subscribe("protocol-action"), vec![json!(3)]);
    }

    #[test]
    fn buffered_queue_is_bounded() {
        let p = PendingEvents::default();
        for i in 0..20 {
            p.deliver_or_queue("update-available", &json!(i));
        }
        let got = p.subscribe("update-available");
        assert_eq!(got.len(), MAX_QUEUED_PER_CHANNEL);
        assert_eq!(got.last(), Some(&json!(19)));
    }

    #[test]
    fn bounds_round_trip_and_visibility() {
        let b = WindowBounds::from_json(&json!({"x": 10, "y": 20, "width": 1700, "height": 950, "isMaximized": false})).unwrap();
        assert_eq!(WindowBounds::from_json(&b.to_json()), Some(b));
        let screen = [(0.0, 0.0, 1920.0, 1080.0)];
        assert!(bounds_visible(&b, &screen));
        assert!(!bounds_visible(&WindowBounds { x: 5000.0, ..b }, &screen));
        assert!(WindowBounds::from_json(&json!({})).is_none());
    }

    #[test]
    fn dsn_parses_like_sentry_ts() {
        assert_eq!(
            envelope_url(PRODUCTION_DSN).as_deref(),
            Some("https://glitchtip.dayzbeanslauncher.com/api/1/envelope/?sentry_key=c27be1a984574273bcd96bbe49f75c60&sentry_version=7")
        );
        assert!(envelope_url("http://k@h/1").is_none());
    }

    #[test]
    fn panic_envelope_is_three_lines_with_matching_length() {
        let env = panic_envelope("boom", "src/x.rs:1:1", "dayz-beans-launcher@1.0.0", "production", 1_000);
        let lines: Vec<&str> = env.split('\n').collect();
        assert_eq!(lines.len(), 3);
        let header: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(header["length"].as_u64().unwrap() as usize, lines[2].len());
    }
}
