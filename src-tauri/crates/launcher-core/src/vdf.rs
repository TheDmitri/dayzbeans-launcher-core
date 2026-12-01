//! Port of `src/electron/dayz-install-locator.ts`: Steam VDF parsing and the
//! DayZ path arithmetic. Pure string work — the fs probing lives in `steamfs`.

pub const DAYZ_APP_ID: &str = "221100";
pub const DAYZ_DEFAULT_INSTALL_DIR: &str = "DayZ";
pub const DAYZ_EXECUTABLE: &str = "DayZ_BE.exe";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edition {
    Stable,
    Experimental,
}

impl Edition {
    pub fn app_id(self) -> &'static str {
        match self {
            Edition::Stable => DAYZ_APP_ID,
            Edition::Experimental => "1024020",
        }
    }
    pub fn default_install_dir(self) -> &'static str {
        match self {
            Edition::Stable => DAYZ_DEFAULT_INSTALL_DIR,
            Edition::Experimental => "DayZ Exp",
        }
    }
    /// electron-store key of the player's own path for this edition.
    pub fn settings_key(self) -> &'static str {
        match self {
            Edition::Stable => "settings.dayzPath",
            Edition::Experimental => "settings.dayzExpPath",
        }
    }
    pub fn id(self) -> &'static str {
        match self {
            Edition::Stable => "stable",
            Edition::Experimental => "experimental",
        }
    }
}

/// Edition of a server or request; anything but 'experimental' is stable.
pub fn edition_of(id: Option<&str>) -> Edition {
    match id {
        Some("experimental") => Edition::Experimental,
        _ => Edition::Stable,
    }
}

/// `\\` inside VDF values escapes a backslash; collapse them onto `sep`.
/// `\"` is an escaped quote and stays a quote.
fn unescape_vdf(raw: &str, sep: char) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek() == Some(&'\\') {
            chars.next();
            out.push(sep);
        } else if c == '\\' && chars.peek() == Some(&'"') {
            chars.next();
            out.push('"');
        } else {
            out.push(c);
        }
    }
    out
}

/// Library roots listed in a `libraryfolders.vdf`, in file order.
///
/// Both VDF shapes are handled: the current one nests a `"path"` key per entry,
/// the old one maps an index straight to the path string. The legacy pattern is
/// only consulted when no `"path"` key exists (the modern format also holds
/// index-keyed string pairs inside each library's "apps" block).
pub fn parse_library_folders_vdf(contents: &str, sep: char) -> Vec<String> {
    let path_keys = find_quoted_pairs(contents, "path")
        .map(|raw| unescape_vdf(&raw, sep))
        .collect::<Vec<_>>();
    if !path_keys.is_empty() {
        return path_keys;
    }
    // Legacy shape: `"0"  "D:\\SteamLibrary"` on its own line — exactly two
    // quoted tokens and nothing else (the TS regex was line-anchored).
    let mut roots = Vec::new();
    for line in contents.lines() {
        let line = line.trim();
        if !line.starts_with('"') || !line.ends_with('"') {
            continue;
        }
        // Offsets, not lengths: the end of the gap was computed as
        // `line.len() - 1 - value.len()`, which is the value's first character
        // rather than its opening quote, so the gap always held that quote, was
        // never blank, and every legacy line was skipped — this whole format went
        // unread, and a long-lived install that still uses it had its libraries on
        // other drives invisible.
        let tokens = quoted_tokens(line);
        let [(key_at, key), (value_at, value)] = tokens[..] else {
            continue;
        };
        let gap_from = key_at + 1 + key.len() + 1;
        if gap_from > value_at || !line[gap_from..value_at].trim().is_empty() {
            continue;
        }
        if !key.is_empty() && key.chars().all(|c| c.is_ascii_digit()) {
            roots.push(unescape_vdf(value, sep));
        }
    }
    roots
}

/// The folder name under `steamapps/common` that an app manifest says the game
/// lives in (usually "DayZ").
pub fn parse_app_manifest_install_dir(contents: &str) -> Option<String> {
    find_quoted_pairs_case_insensitive(contents, "installdir")
        .map(|s| s.trim().to_string())
        .next()
        .filter(|s| !s.is_empty())
}

/// Every `"quoted"` token's contents in `contents`, in order, with the offset
/// where each token starts. Contents are raw (still escaped): a backslash
/// escapes the next character, so a label like `5\" SSD` does not end its
/// token early and shift every later key/value pair.
fn quoted_tokens(contents: &str) -> Vec<(usize, &str)> {
    let mut tokens = Vec::new();
    let mut chars = contents.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c != '"' {
            continue;
        }
        let start = i + 1;
        let mut end = None;
        while let Some((j, c2)) = chars.next() {
            if c2 == '\\' {
                chars.next();
            } else if c2 == '"' {
                end = Some(j);
                break;
            }
        }
        match end {
            Some(e) => tokens.push((i, &contents[start..e])),
            None => break,
        }
    }
    tokens
}

/// Yields the value of every `"key" "value"` pair matching `key` exactly.
fn find_quoted_pairs<'a>(contents: &'a str, key: &str) -> impl Iterator<Item = String> + 'a {
    let tokens = quoted_tokens(contents);
    tokens
        .windows(2)
        .filter_map({
            move |w| {
                let (koff, k) = w[0];
                let (voff, v) = w[1];
                // The key must be exactly `key` and the two tokens must be
                // separated only by whitespace — otherwise `v` is a new key.
                if k != key {
                    return None;
                }
                let between = &contents[koff + k.len() + 2..voff];
                if between.trim().is_empty() {
                    Some(v.to_string())
                } else {
                    None
                }
            }
        })
        .collect::<Vec<_>>()
        .into_iter()
}

fn find_quoted_pairs_case_insensitive<'a>(
    contents: &'a str,
    key: &'a str,
) -> impl Iterator<Item = String> + 'a {
    let tokens = quoted_tokens(contents);
    tokens
        .windows(2)
        .filter_map({
            move |w| {
                let (koff, k) = w[0];
                let (voff, v) = w[1];
                if !k.eq_ignore_ascii_case(key) {
                    return None;
                }
                if contents[koff + k.len() + 2..voff].trim().is_empty() {
                    Some(v.to_string())
                } else {
                    None
                }
            }
        })
        .collect::<Vec<_>>()
        .into_iter()
}

/// Joins with the given separator without touching the head of the first part,
/// so a POSIX root ("/") or a UNC share ("\\server\share") survives.
pub fn join_path(sep: char, parts: &[&str]) -> String {
    let mut iter = parts.iter().filter(|p| !p.is_empty());
    let Some(first) = iter.next() else {
        return String::new();
    };
    let all_sep = first.chars().all(|c| c == '/' || c == '\\');
    let mut result = if all_sep {
        first.to_string()
    } else {
        first.trim_end_matches(['/', '\\']).to_string()
    };
    for part in iter {
        let trimmed = part.trim_matches(|c| c == '/' || c == '\\');
        if trimmed.is_empty() {
            continue;
        }
        if !result.ends_with('/') && !result.ends_with('\\') {
            result.push(sep);
        }
        result.push_str(trimmed);
    }
    result
}

/// Folders that may hold DayZ_BE.exe when the user browsed to `selected`.
pub fn dayz_folders_under(selected: &str, sep: char, install_dir: &str) -> Vec<String> {
    dedupe_paths(
        vec![
            selected.to_string(),
            join_path(sep, &[selected, install_dir]),
            join_path(sep, &[selected, "common", install_dir]),
            join_path(sep, &[selected, "steamapps", "common", install_dir]),
        ],
        sep,
    )
}

/// Drops repeats while keeping the first occurrence's position. Windows paths
/// compare case-insensitively; a trailing separator never makes two paths
/// different.
pub fn dedupe_paths(paths: Vec<String>, sep: char) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    paths
        .into_iter()
        .filter(|candidate| {
            if candidate.is_empty() {
                return false;
            }
            let mut key = if candidate.len() > 1 {
                candidate.trim_end_matches(['/', '\\']).to_string()
            } else {
                candidate.clone()
            };
            if sep == '\\' {
                key = key.replace('/', "\\").to_lowercase();
            }
            seen.insert(key)
        })
        .collect()
}
