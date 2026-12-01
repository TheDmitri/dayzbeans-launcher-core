//! Port of `src/electron/deep-sleep-policy.ts` — when the launcher may unload
//! its renderer, and the URL to reload on wake.

/// How often the main process re-checks while the window is out of focus.
pub const DEEP_SLEEP_CHECK_MS: u64 = 30_000;
/// Consecutive checks that must see DayZ running before the renderer is unloaded.
pub const GAME_CHECKS_BEFORE_SLEEP: u32 = 2;
/// How long a window hidden to the tray (no game) is kept loaded.
pub const TRAY_IDLE_BEFORE_SLEEP_MS: u64 = 10 * 60_000;

#[derive(Debug, Clone, Copy)]
pub struct DeepSleepInputs {
    /// The player is using the window.
    pub focused: bool,
    /// Window hidden (tray), not merely minimised to the taskbar.
    pub hidden_to_tray: bool,
    /// How long the window has been out of focus.
    pub away_ms: u64,
    /// Consecutive checks, up to now, that found DayZ running.
    pub game_running_checks: u32,
    pub join_active: bool,
}

pub fn should_deep_sleep(s: DeepSleepInputs) -> bool {
    if s.focused || s.join_active {
        return false;
    }
    if s.game_running_checks >= GAME_CHECKS_BEFORE_SLEEP {
        return true;
    }
    s.hidden_to_tray && s.away_ms >= TRAY_IDLE_BEFORE_SLEEP_MS
}

/// Query flag on the reloaded app URL, so the renderer can tell a wake from a
/// cold start.
pub const WAKE_QUERY: &str = "wake=1";

/// The URL to reload on wake: the app's entry page, on the route the player
/// left, flagged as a wake.
pub fn wake_url(entry_url: &str, left_url: &str) -> String {
    let base = entry_url.split('#').next().unwrap_or("");
    let hash = match left_url.find('#') {
        Some(at) => &left_url[at..],
        None => "",
    };
    if base.contains("?wake=1&") || base.contains("&wake=1&")
        || base.ends_with("?wake=1") || base.ends_with("&wake=1")
    {
        return format!("{base}{hash}");
    }
    let sep = if base.contains('?') { '&' } else { '?' };
    format!("{base}{sep}{WAKE_QUERY}{hash}")
}
