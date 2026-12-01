//! Port of `src/electron/external-url.ts` — the open-external allowlist.
//!
//! Only http/https/mailto plus two `steam://url/...` deep links and the exact
//! `steam://open/friends` link pass; anything else is refused so the renderer
//! can't launch arbitrary schemes.

/// Opens the Steam friends list (Invite friends). Matched exactly, never as a prefix.
const STEAM_FRIENDS_LINK: &str = "steam://open/friends";

const STEAM_LINKS_PREFIX: &[&str] = &[
    "steam://url/CommunityFilePage/",
    "steam://url/SteamWorkshopPage/",
];

fn scheme_of(url: &str) -> Option<&str> {
    let idx = url.find(':')?;
    let scheme = &url[..idx];
    if scheme.is_empty()
        || !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return None;
    }
    Some(scheme)
}

fn steam_link_ok(url: &str) -> bool {
    if url == STEAM_FRIENDS_LINK {
        return true;
    }
    for prefix in STEAM_LINKS_PREFIX {
        if let Some(rest) = url.strip_prefix(prefix) {
            return !rest.is_empty() && rest.len() <= 20 && rest.bytes().all(|b| b.is_ascii_digit());
        }
    }
    false
}

pub fn is_allowed_external_url(url: &str) -> bool {
    let Some(scheme) = scheme_of(url) else {
        return false;
    };
    match scheme.to_ascii_lowercase().as_str() {
        "http" | "https" | "mailto" => true,
        s if s == "steam" => steam_link_ok(url),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_web_mailto_and_workshop() {
        assert!(is_allowed_external_url("https://example.com/x"));
        assert!(is_allowed_external_url("http://dayzbeans.com"));
        assert!(is_allowed_external_url("mailto:a@b.c"));
        assert!(is_allowed_external_url("steam://url/CommunityFilePage/1559212036"));
        assert!(is_allowed_external_url("steam://url/SteamWorkshopPage/1"));
        assert!(is_allowed_external_url("steam://open/friends"));
    }

    #[test]
    fn rejects_everything_else() {
        for u in [
            "",
            "not-a-url",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "dayzbeans://join/1.2.3.4",
            "steam://run/221100",
            "steam://url/CommunityFilePage/",
            "steam://url/CommunityFilePage/abc",
            "steam://url/CommunityFilePage/123456789012345678901",
            "steam://url/Other/123",
            "steam://open/foo",
            "steam://open/friends/",
            "steam://open/friendsx",
        ] {
            assert!(!is_allowed_external_url(u), "should reject {u}");
        }
    }
}
