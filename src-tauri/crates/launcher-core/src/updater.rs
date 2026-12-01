//! Port of `src/electron/update-service.ts`: backend manifest fetch + compare,
//! download with progress, SHA-256 verification and per-platform install.

use crate::process::NoWindow;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The shape the backend actually sends — field names match LauncherVersionDTO
/// (Jackson getters): `mandatory`, `isNewerThanCurrent`, `changelog`…
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LauncherVersionDto {
    pub version: String,
    pub download_url: String,
    pub changelog: String,
    #[serde(default)]
    pub file_size: u64,
    /// SHA-256, hex.
    #[serde(default)]
    pub file_checksum: String,
    #[serde(default)]
    pub mandatory: bool,
    #[serde(default)]
    pub is_newer_than_current: Option<bool>,
    /// Which build the release is ("ELECTRON" / "TAURI"); absent from backends
    /// that predate side-by-side builds.
    #[serde(default)]
    pub runtime: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheckResult {
    pub update_available: bool,
    pub current_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_notes: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_mandatory: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checksum: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Linux only: how this launcher was installed (`linux_install`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_kind: Option<String>,
    /// Some(false): package-managed install, offered a download, never replaced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_update: Option<bool>,
    /// AUR / Flatpak: "or update with your package manager".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_manager_hint: Option<bool>,
}

impl UpdateCheckResult {
    /// Points a Linux result at the install's own format (see `linux_install`).
    pub fn route_for_linux_install(&mut self, kind: crate::linux_install::LinuxInstallKind, api_url: &str) {
        let route = crate::linux_install::update_route(kind, api_url);
        self.install_kind = Some(kind.as_str().to_string());
        self.self_update = Some(route.self_update);
        self.package_manager_hint = Some(route.package_manager_hint);
        if let Some(url) = route.download_url {
            self.download_url = Some(url);
        }
    }
}

/// 1 / -1 / 0 — same numeric segment walk as the TS version.
pub fn compare_versions(v1: &str, v2: &str) -> i32 {
    let p1: Vec<i64> = v1.trim_start_matches('v').split('.').map(|s| s.parse().unwrap_or(0)).collect();
    let p2: Vec<i64> = v2.trim_start_matches('v').split('.').map(|s| s.parse().unwrap_or(0)).collect();
    for i in 0..p1.len().max(p2.len()) {
        let a = p1.get(i).copied().unwrap_or(0);
        let b = p2.get(i).copied().unwrap_or(0);
        if a > b {
            return 1;
        }
        if a < b {
            return -1;
        }
    }
    0
}

/// GET with a 10s timeout and one level of redirect — the shape the original
/// `makeRequest` had. `api_url` is the build's backend base.
pub fn check_for_updates(
    api_url: &str,
    current_version: &str,
    platform: &str,
    anonymous_id: Option<&str>,
) -> Result<UpdateCheckResult, String> {
    let url = update_check_url(api_url, current_version, platform, anonymous_id);
    let body = http_get(&url)?;
    let info: LauncherVersionDto =
        serde_json::from_str(&body).map_err(|e| format!("invalid update manifest: {e}"))?;

    // Only a release the backend says is a Tauri build. A backend from before
    // side-by-side builds ignores ?runtime=tauri and answers with the Electron
    // release, which this updater must never run.
    let update_available = is_tauri_release(&info)
        && (info.is_newer_than_current == Some(true) || compare_versions(&info.version, current_version) > 0);

    Ok(UpdateCheckResult {
        update_available,
        current_version: current_version.to_string(),
        latest_version: Some(info.version),
        download_url: Some(info.download_url),
        release_notes: Some(info.changelog),
        is_mandatory: Some(info.mandatory),
        file_size: Some(info.file_size),
        checksum: Some(info.file_checksum),
        error: None,
        install_kind: None,
        self_update: None,
        package_manager_hint: None,
    })
}

/// The manifest is for the Tauri build (not the Electron one on the same platform).
pub fn is_tauri_release(info: &LauncherVersionDto) -> bool {
    info.runtime.as_deref().is_some_and(|r| r.eq_ignore_ascii_case("TAURI"))
}

/// The update feed of the Tauri build. `runtime=tauri` is what keeps it apart from
/// the Electron build's feed on the same platform: without it the backend answers
/// with the Electron installer, which this updater would then run next to itself.
pub fn update_check_url(
    api_url: &str,
    current_version: &str,
    platform: &str,
    anonymous_id: Option<&str>,
) -> String {
    let mut url = format!("{api_url}/launcher/latest/{platform}/compare/{current_version}?runtime=tauri");
    if let Some(id) = anonymous_id {
        url.push_str(&format!("&anonymousId={}", url_encode(id)));
    }
    url
}

fn url_encode(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~') {
                c.to_string()
            } else {
                format!("%{:02X}", c as u32)
            }
        })
        .collect()
}

/// A bare HTTPS GET (rustls via `ureq`-less hand-rolled TLS is overkill — use
/// `curl` which ships on every desktop Linux/macOS and Windows 10+).
fn http_get(url: &str) -> Result<String, String> {
    http_get_bytes(url).and_then(|b| String::from_utf8(b).map_err(|e| e.to_string()))
}

fn http_get_bytes(url: &str) -> Result<Vec<u8>, String> {
    let out = std::process::Command::new("curl").no_window()
        .args(["-fsSL", "--proto", "=https", "--proto-redir", "=https", "--max-time", "15", "--", url])
        .output()
        .map_err(|e| format!("curl failed to start: {e}"))?;
    if !out.status.success() {
        return Err(format!("HTTP request failed (curl exit {})", out.status));
    }
    Ok(out.stdout)
}

/// Downloads `url` to `dest`, reporting bytes received so far via
/// `on_progress` (the caller divides by the manifest size for a percentage).
pub fn download_file(
    url: &str,
    dest: &Path,
    mut on_progress: impl FnMut(u64),
) -> Result<(), String> {
    // Progress is coarse: curl writes straight to a temp file and we poll its
    // size — no stderr parsing, works on every platform curl ships on.
    let tmp = dest.with_extension("part");
    // curl does not create the output folder (exit 23 on a fresh machine).
    if let Some(parent) = dest.parent() {
        create_private_dir(parent)?;
    }
    let mut child = std::process::Command::new("curl").no_window()
        .args([
            "-fSL",
            // Abort on a stall (< 1 KB/s for a minute), not on a slow link: a
            // fixed 10 min cap killed 80 MB at 1 Mbit/s. The hard cap is a backstop.
            "--connect-timeout", "30",
            "--speed-limit", "1024",
            "--speed-time", "60",
            "--max-time", "7200",
            "-o", tmp.to_string_lossy().as_ref(),
            "-w", "%{size_download} %{size_header}",
            "--proto", "=https",
            "--proto-redir", "=https",
            "--",
            url,
        ])
        .stderr(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("curl failed to start: {e}"))?;

    // Poll file size as progress until curl exits.
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(format!("Download failed (curl exit {status})"));
                }
                break;
            }
            Ok(None) => {
                if let Ok(meta) = std::fs::metadata(&tmp) {
                    on_progress(meta.len());
                }
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e.to_string());
            }
        }
    }
    std::fs::rename(&tmp, dest).map_err(|e| e.to_string())?;
    if let Ok(meta) = std::fs::metadata(dest) {
        on_progress(meta.len());
    }
    Ok(())
}

/// SHA-256 of a file, lowercase hex — the digest the release pipeline speaks.
/// Hashed in-process: Windows ships no `sha256sum`, so shelling out made every
/// checksummed update fail there.
pub fn sha256_file(path: &Path) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Only an https URL may be downloaded and run as an installer — the same rule
/// Electron applied before handing a manifest URL to the OS.
pub fn is_https_url(url: &str) -> bool {
    url.len() > "https://".len()
        && url[..8].eq_ignore_ascii_case("https://")
        && !url.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// The only hosts an update artifact may be downloaded *and executed* from.
///
/// The manifest's `downloadUrl` is whatever the backend says it is, so a
/// compromised backend could otherwise point the updater at any HTTPS host it
/// likes — and `install_update` runs what lands there (NSIS `/S /R` on
/// Windows, an AppImage replace + relaunch on Linux). These are the project's
/// own origins, all in the same trust boundary as the manifest itself: CI
/// registers the download hosts (`download.` / `staging-download.`), and the
/// backend's own `/launcher/download/linux/{fmt}` route plus the e2e update
/// harness serve from the API hosts. A port would have to be added here too,
/// deliberately.
pub const ALLOWED_DOWNLOAD_HOSTS: &[&str] = &[
    "download.dayzbeanslauncher.com",
    "staging-download.dayzbeanslauncher.com",
    "api.dayzbeanslauncher.com",
    "staging-api.dayzbeanslauncher.com",
];

/// An https URL *and* a host from [`ALLOWED_DOWNLOAD_HOSTS`]: what the
/// updater will download and execute. `show_update_dialog`'s browser-open
/// stays at plain [`is_https_url`] — Electron parity, no execution.
pub fn is_allowed_download_url(url: &str) -> bool {
    if !is_https_url(url) {
        return false;
    }
    let rest = &url["https://".len()..];
    // Authority runs to the first path/query/fragment separator.
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    // Userinfo (`user:pass@host`) is a curl feature no manifest URL of ours
    // ever carries; refusing it keeps this parser and curl's from disagreeing.
    if authority.contains('@') {
        return false;
    }
    // Lowercase host, no port (none of our download URLs carries one), no
    // non-ASCII bytes for a resolver or IDN conversion to reinterpret.
    let host = authority.to_ascii_lowercase();
    ALLOWED_DOWNLOAD_HOSTS.contains(&host.as_str())
}

/// The manifest's checksum, when it is a usable SHA-256 hex digest. Electron
/// refuses a manifest without one, and so do we.
pub fn manifest_checksum(info: &UpdateCheckResult) -> Option<String> {
    info.checksum
        .as_deref()
        .map(|c| c.trim().to_ascii_lowercase())
        .filter(|c| c.len() == 64 && c.chars().all(|ch| ch.is_ascii_hexdigit()))
}

/// The downloaded file, confirmed to be a real, non-empty file.
///
/// Called immediately before the file is executed — as an NSIS installer on
/// Windows, as the replacement binary on Linux. A download that vanished or was
/// truncated has to be reported as that: handed to the OS instead it comes back
/// as an opaque CreateProcess/exec failure, which reads to the player like the
/// launcher itself being broken.
fn verified_download(downloaded: &Path, what: &str) -> Result<std::fs::Metadata, String> {
    let meta = std::fs::metadata(downloaded)
        .map_err(|_| format!("Downloaded {what} is missing or empty"))?;
    if !meta.is_file() || meta.len() == 0 {
        return Err(format!("Downloaded {what} is missing or empty"));
    }
    Ok(meta)
}

/// Verify the downloaded installer's Authenticode signature before running it.
///
/// The manifest's SHA-256 comes from the same manifest as the URL, so it is
/// integrity against the transport, not authenticity against the backend: a
/// compromised backend simply supplies a matching pair. The release pipeline
/// signs every Windows release artifact (Authenticode via eSigner — see
/// docs/security/verify-download.md), so the signature is the one thing the
/// backend cannot forge, and this is where the updater consumes it.
///
/// Policy: a *signed* running launcher (a release build) only installs updates
/// signed by the same publisher as itself. An unsigned launcher (a dev or
/// staging build, which are never signed) cannot demand a signature it does
/// not carry either — the pinned download host and the manifest checksum are
/// all it enforces, and refusing unsigned installers would break the staging
/// update flow end to end.
#[cfg(windows)]
pub fn verify_installer_signature(downloaded: &Path) -> Result<(), String> {
    let exe =
        std::env::current_exe().map_err(|e| format!("cannot resolve the running exe: {e}"))?;
    let (self_status, self_signer) = authenticode_state(&exe)?;
    let self_signed = self_status.eq_ignore_ascii_case("Valid") && !self_signer.trim().is_empty();
    if !self_signed {
        return Ok(());
    }
    let (status, signer) = authenticode_state(downloaded)?;
    if !status.eq_ignore_ascii_case("Valid") {
        return Err(format!(
            "The downloaded installer's Authenticode signature is not valid (status: {status}). \
             A signed launcher only installs its own publisher's updates — download it manually \
             from dayzbeanslauncher.com if this keeps happening."
        ));
    }
    // Same certificate, same subject string: a release pipeline always stamps
    // both halves from the same eSigner certificate. Anything else — including
    // another publisher's perfectly valid signature — is not our update.
    if !signer.trim().eq_ignore_ascii_case(self_signer.trim()) {
        return Err(format!(
            "The downloaded installer is signed by \"{signer}\", not this launcher's \
             publisher \"{self_signer}\". Refusing to run it."
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn verify_installer_signature(_downloaded: &Path) -> Result<(), String> {
    Ok(())
}

/// One file's Authenticode state, via PowerShell's Get-AuthenticodeSignature:
/// `(status name, signer subject)`. The subject is empty for an unsigned file.
/// Parsing happens in Rust rather than in the script so a host culture setting
/// cannot turn the answers into something this parser does not expect.
#[cfg(windows)]
fn authenticode_state(path: &Path) -> Result<(String, String), String> {
    // Single-quoted PowerShell string: a literal ' escapes as ''.
    let quoted = path.to_string_lossy().replace('\'', "''");
    let script = format!(
        "$s = Get-AuthenticodeSignature -LiteralPath '{quoted}'\n\
         Write-Output $s.Status\n\
         if ($s.SignerCertificate) {{ Write-Output $s.SignerCertificate.Subject }} else {{ Write-Output '' }}"
    );
    let out = std::process::Command::new("powershell")
        .no_window()
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .map_err(|e| format!("cannot run powershell to verify the installer: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines = text.lines();
    let status = lines.next().unwrap_or_default().trim().to_string();
    let signer = lines.next().unwrap_or_default().trim().to_string();
    if status.is_empty() {
        return Err(format!(
            "powershell reported nothing for {} (exit {})",
            path.display(),
            out.status
        ));
    }
    Ok((status, signer))
}

/// The update install step after a verified download.
pub fn install_update(downloaded: &Path, platform: &str) -> Result<(), String> {
    match platform {
        "windows" => {
            // The same guard the Linux branch below always had. This path is
            // about to be executed with /S and no further checks, so it is the
            // last point at which a missing or truncated download can still be
            // named for what it is.
            verified_download(downloaded, "installer")?;
            // And the last point at which a tampered or re-signed installer can
            // still be refused: after this, /S runs it unsupervised.
            verify_installer_signature(downloaded)?;
            // NSIS silent install then quit — caller exits the process.
            // /R: Tauri's template relaunches the launcher after a silent
            // install only when asked. Without it the update closed the
            // launcher (right after the splash, for the startup check) and
            // left the player to start it again by hand.
            std::process::Command::new(downloaded)
                .args(["/S", "/R"])
                .spawn()
                .map_err(|e| format!("cannot run the installer {}: {e}", downloaded.display()))?;
            Ok(())
        }
        "linux" => {
            // Only an AppImage replaces itself; see linux_install.
            if crate::linux_install::detect() != crate::linux_install::LinuxInstallKind::AppImage {
                return Err("Package-managed install: update offered, not installed".into());
            }
            let current = std::env::var("APPIMAGE")
                .map_err(|_| "APPIMAGE environment variable not set".to_string())?;
            let src = verified_download(downloaded, "AppImage")?;
            replace_file_atomically(downloaded, Path::new(&current))?;
            let dest = std::fs::metadata(&current).map_err(|e| e.to_string())?;
            if dest.len() != src.len() {
                return Err(format!(
                    "AppImage replacement size mismatch (expected {}, got {})",
                    src.len(),
                    dest.len()
                ));
            }
            relaunch_after_exit(Path::new(&current))?;
            Ok(())
        }
        _ => {
            // macOS: hand the file to the OS to open.
            std::process::Command::new("open")
                .arg(&*downloaded.to_string_lossy())
                .spawn()
                .map_err(|e| e.to_string())?;
            Ok(())
        }
    }
}

/// Starts `binary` once this process has exited, through a detached `sh`.
///
/// Spawned straight away, the new AppImage raced our shutdown (Steam shutdown,
/// saved bounds) for the single-instance D-Bus name: when it lost, it handed
/// itself to the exiting process and quit, and the launcher just closed. So
/// the wait comes first — but the old 30 s cap had its own failure: an exit
/// wedged past it let `exec` run the new AppImage while the old process still
/// held the D-Bus name, the new instance forwarded its argv and quit, the old
/// one exited moments later — and the player was left with no launcher at all.
/// The wait is therefore two-phase: the normal exit (Steam shutdown is bounded
/// at 2 s) lands well inside the first 30 s of fine ticks; a wedged one gets
/// another 15 minutes of coarse 1 s ticks before the exec, trading a lingering
/// shell for a working launcher.
fn relaunch_after_exit(binary: &Path) -> Result<(), String> {
    std::process::Command::new("sh")
        .arg("-c")
        .arg(
            // Phase 1: fine-grained, covers the normal ~3 s exit.
            // Phase 2: coarse, bounded — a wedged exit still relaunches.
            r#"i=0; while kill -0 "$1" 2>/dev/null && [ $i -lt 150 ]; do sleep 0.2; i=$((i+1)); done;
i=0; while kill -0 "$1" 2>/dev/null && [ $i -lt 900 ]; do sleep 1; i=$((i+1)); done;
exec "$0""#,
        )
        .arg(binary)
        .arg(std::process::id().to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("cannot relaunch {}: {e}", binary.display()))
}

/// Swaps `target` for a copy of `src` without ever writing into `target`: the
/// running AppImage is mounted and executing, so overwriting it in place fails
/// (ETXTBSY) or leaves a truncated launcher if we die mid-copy. The copy goes to
/// a sibling `.new` (same filesystem, so the rename is atomic), synced and +x first.
pub fn replace_file_atomically(src: &Path, target: &Path) -> Result<(), String> {
    let mut staged = target.as_os_str().to_owned();
    staged.push(".new");
    let staged = PathBuf::from(staged);
    let result = (|| {
        std::fs::copy(src, &staged).map_err(|e| format!("copy to {}: {e}", staged.display()))?;
        // Opened for WRITING, only to sync it. sync_all() is FlushFileBuffers on
        // Windows, which refuses a read-only handle with ERROR_ACCESS_DENIED;
        // fsync(2) accepts one, so a read-only open here worked on Linux and
        // failed on Windows for as long as this function has existed.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&staged)
            .and_then(|f| f.sync_all())
            .map_err(|e| format!("sync {}: {e}", staged.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("chmod {}: {e}", staged.display()))?;
        }
        // Each step says which one it was: the bare io::Error above gave only
        // "Access denied (os error 5)", with three candidates to attribute it to.
        std::fs::rename(&staged, target).map_err(|e| format!("rename onto {}: {e}", target.display()))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&staged);
    }
    result
}

/// Creates the download folder, private to this user, so another local account
/// cannot pre-create it or swap the installer between check and run.
///
/// Both branches exist because what we put in this folder is then executed. On
/// Unix the chmod does the work. On Windows `%LOCALAPPDATA%` is already ACL'd to
/// this user by inheritance, so there is nothing to tighten — but an
/// unprivileged process can still plant a directory junction or a directory
/// symlink at a path that does not exist yet, which would silently move the
/// download (and the install) somewhere it controls. That is what the reparse
/// point check refuses. This branch used to be absent entirely: on Windows the
/// function did nothing but `create_dir_all`, whatever its name promised.
fn create_private_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        /// winnt.h. A junction, a directory symlink or any other reparse point.
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        // symlink_metadata: the point is to inspect the entry itself, not
        // whatever it may redirect to.
        let meta = std::fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
        // Before the is_dir check, not after: symlink_metadata reports a
        // junction as a symlink rather than a directory, so the generic "not a
        // folder" would otherwise win and hide the reason that matters.
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(format!(
                "{} redirects elsewhere (reparse point); refusing to download an installer into it",
                dir.display()
            ));
        }
        if !meta.is_dir() {
            return Err(format!("{} is not a folder", dir.display()));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
        if !meta.is_dir() {
            return Err(format!("{} is not a folder", dir.display()));
        }
        // chmod only succeeds for the owner, so this also refuses a folder
        // another account planted.
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("cannot secure {}: {e}", dir.display()))?;
    }
    Ok(())
}

/// Per-user folder for update downloads: `$XDG_CACHE_HOME`/`~/.cache` on Linux,
/// `%LOCALAPPDATA%` on Windows. The shared temp dir is the last resort only.
fn updates_dir() -> PathBuf {
    match dirs::cache_dir() {
        Some(base) => base.join("DayZBeansLauncher").join("updates"),
        None => std::env::temp_dir().join("dayz-launcher-updates"),
    }
}

/// Private per-user dir + safe file name for a version's download.
pub fn download_path(version: &str, platform: &str) -> PathBuf {
    let safe: String = version
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' })
        .take(64)
        .collect();
    let ext = match platform {
        "windows" => ".exe",
        "linux" => ".AppImage",
        _ => "",
    };
    updates_dir().join(format!("DayZBeansLauncher-{safe}{ext}"))
}

/// The UpdateCheckResult JSON the renderer expects on error paths.
pub fn update_error(current_version: &str, error: impl Into<String>) -> Value {
    json!({
        "updateAvailable": false,
        "currentVersion": current_version,
        "error": error.into(),
    })
}

#[cfg(test)]
mod install_guard_tests {
    use super::{create_private_dir, install_update};
    use std::path::PathBuf;

    /// Unique per test and per process, so a parallel or repeated run cannot
    /// collide and the failure is never someone else's leftovers.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dzbl-upd-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Only the refusals are exercised below. A readable, non-empty file on
    /// Windows would really be executed with /S, so there is deliberately no
    /// happy-path test for install_update here.
    #[test]
    fn a_missing_windows_installer_is_named_not_handed_to_the_os() {
        let dir = scratch("missing");
        let err = install_update(&dir.join("nope.exe"), "windows").unwrap_err();
        assert!(err.contains("missing or empty"), "unexpected error: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A truncated download: present, zero bytes. CreateProcess on this reports
    /// something unrelated to the real problem.
    #[test]
    fn an_empty_windows_installer_is_refused_before_execution() {
        let dir = scratch("empty");
        let exe = dir.join("DayZBeansLauncher-1.7.0.exe");
        std::fs::write(&exe, b"").unwrap();
        let err = install_update(&exe, "windows").unwrap_err();
        assert!(err.contains("missing or empty"), "unexpected error: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_ordinary_new_folder_is_accepted_and_is_idempotent() {
        let dir = scratch("plain").join("updates");
        create_private_dir(&dir).expect("a fresh folder should be accepted");
        create_private_dir(&dir).expect("running twice should be fine");
        assert!(dir.is_dir());
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    /// The download lands here and is then executed, so a path that silently
    /// redirects somewhere another process chose must not be used.
    #[cfg(windows)]
    #[test]
    fn a_junction_is_refused_as_the_download_folder() {
        let root = scratch("junction");
        let (elsewhere, link) = (root.join("elsewhere"), root.join("updates"));
        std::fs::create_dir_all(&elsewhere).unwrap();
        junction::create(&elsewhere, &link).unwrap();

        let err = create_private_dir(&link).unwrap_err();
        assert!(err.contains("reparse point"), "unexpected error: {err}");

        let _ = junction::delete(&link);
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod download_url_tests {
    use super::{is_allowed_download_url, is_https_url, ALLOWED_DOWNLOAD_HOSTS};

    #[test]
    fn our_own_download_hosts_are_pinned() {
        for host in ALLOWED_DOWNLOAD_HOSTS {
            let url = format!("https://{host}/launcher-releases/v1.9.0/tauri/DayZ-Beans-Launcher-Tauri-1.9.0-Setup.exe");
            assert!(is_allowed_download_url(&url), "{url}");
            // Case-insensitive scheme, and a query string, like the redirect route.
            assert!(is_allowed_download_url(&format!(
                "HTTPS://{host}/x/AppImage?runtime=tauri",
                host = host.to_ascii_uppercase()
            )));
        }
    }

    #[test]
    fn look_alike_hosts_are_refused() {
        let bad = [
            "https://evil.com/x.exe",
            // Suffix and substring look-alikes are someone else's host.
            "https://download.dayzbeanslauncher.com.evil.com/x.exe",
            "https://evil-download.dayzbeanslauncher.com/x.exe",
            "https://dayzbeanslauncher.com/x.exe",
            "https://xn--ownload-2a.dayzbeanslauncher.com/x.exe",
            // Userinfo is a curl feature no manifest URL of ours carries.
            "https://user@download.dayzbeanslauncher.com/x.exe",
            "https://user:pass@download.dayzbeanslauncher.com/x.exe",
            // A port would be a different origin; none of ours carries one.
            "https://download.dayzbeanslauncher.com:8443/x.exe",
            // Backslash tricks against a validator that splits on '/' only.
            "https://evil.com\\@download.dayzbeanslauncher.com/x",
        ];
        for url in bad {
            assert!(!is_allowed_download_url(url), "{url} must be refused");
        }
    }

    #[test]
    fn the_scheme_and_shape_rules_still_apply() {
        assert!(!is_allowed_download_url(
            "http://download.dayzbeanslauncher.com/x.exe"
        ));
        assert!(!is_allowed_download_url("file:///etc/passwd"));
        assert!(!is_allowed_download_url("-K/etc/passwd"));
        assert!(!is_allowed_download_url(
            "https://download.dayzbeanslauncher.com/x y.exe"
        ));
        assert!(!is_allowed_download_url(""));
        // The browser-open rule stays https-only, unchanged, for parity.
        assert!(is_https_url("https://example.com/download"));
    }
}
