//! Port of `src/electron/linux-install-policy.ts` + `linux-install.ts`: how a
//! Linux launcher was installed and how it gets its updates. Keep both in step.
//!
//! Only an AppImage replaces itself ($APPIMAGE). A .deb, .rpm, AUR, Flatpak or
//! unpacked tar.gz install belongs to something else; overwriting its files
//! would leave the package database describing files that are gone. Those are
//! offered the update as a download of their own format instead.

use std::process::{Command, Stdio};
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxInstallKind {
    AppImage,
    Deb,
    Rpm,
    Pacman,
    Flatpak,
    Tarball,
}

impl LinuxInstallKind {
    /// Same strings as the Electron `installKind`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AppImage => "appimage",
            Self::Deb => "deb",
            Self::Rpm => "rpm",
            Self::Pacman => "pacman",
            Self::Flatpak => "flatpak",
            Self::Tarball => "tarball",
        }
    }
}

/// Package database that owns the running executable, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageOwner {
    Deb,
    Rpm,
    Pacman,
}

pub fn classify(app_image: Option<&str>, flatpak_id: Option<&str>, owner: Option<PackageOwner>) -> LinuxInstallKind {
    if app_image.is_some_and(|s| !s.is_empty()) {
        return LinuxInstallKind::AppImage;
    }
    if flatpak_id.is_some_and(|s| !s.is_empty()) {
        return LinuxInstallKind::Flatpak;
    }
    match owner {
        Some(PackageOwner::Deb) => LinuxInstallKind::Deb,
        Some(PackageOwner::Rpm) => LinuxInstallKind::Rpm,
        Some(PackageOwner::Pacman) => LinuxInstallKind::Pacman,
        None => LinuxInstallKind::Tarball,
    }
}

/// Where AUR / Flatpak installs are sent: there is no file of ours for them.
pub const DOWNLOAD_PAGE_URL: &str = "https://dayzbeanslauncher.com/download";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateRoute {
    pub self_update: bool,
    /// What "Download" opens; None keeps the manifest's own URL.
    pub download_url: Option<String>,
    pub package_manager_hint: bool,
}

/// The backend's stable per-format redirect for the latest Tauri release.
pub fn update_route(kind: LinuxInstallKind, api_url: &str) -> UpdateRoute {
    let direct = |format: &str| UpdateRoute {
        self_update: false,
        download_url: Some(format!("{api_url}/launcher/download/linux/{format}?runtime=tauri")),
        package_manager_hint: false,
    };
    match kind {
        LinuxInstallKind::AppImage => UpdateRoute { self_update: true, download_url: None, package_manager_hint: false },
        LinuxInstallKind::Deb => direct("deb"),
        LinuxInstallKind::Rpm => direct("rpm"),
        // The Tauri build publishes no tar.gz (publish-tauri: exe, AppImage, deb, rpm),
        // so an unpacked Tauri binary is sent to the download page to pick a format.
        LinuxInstallKind::Tarball => UpdateRoute {
            self_update: false,
            download_url: Some(DOWNLOAD_PAGE_URL.to_string()),
            package_manager_hint: false,
        },
        LinuxInstallKind::Pacman | LinuxInstallKind::Flatpak => UpdateRoute {
            self_update: false,
            download_url: Some(DOWNLOAD_PAGE_URL.to_string()),
            package_manager_hint: true,
        },
    }
}

/// Probes once per process: env, then read-only package-database queries that
/// need no root (`dpkg-query -S`, `rpm -qf`, `pacman -Qo` on the executable).
/// A missing tool fails to spawn, which counts as "not owned".
pub fn detect() -> LinuxInstallKind {
    static KIND: OnceLock<LinuxInstallKind> = OnceLock::new();
    *KIND.get_or_init(|| {
        let app_image = std::env::var("APPIMAGE").ok();
        let flatpak_id = std::env::var("FLATPAK_ID").ok();
        let owner = if app_image.is_none() && flatpak_id.is_none() { package_owner() } else { None };
        classify(app_image.as_deref(), flatpak_id.as_deref(), owner)
    })
}

fn package_owner() -> Option<PackageOwner> {
    let exe = std::env::current_exe().ok()?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let owns = |cmd: &str, flag: &str| {
        Command::new(cmd)
            .arg(flag)
            .arg(&exe)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    if owns("dpkg-query", "-S") {
        Some(PackageOwner::Deb)
    } else if owns("rpm", "-qf") {
        Some(PackageOwner::Rpm)
    } else if owns("pacman", "-Qo") {
        Some(PackageOwner::Pacman)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appimage_wins_and_is_the_only_self_updating_kind() {
        assert_eq!(classify(Some("/home/p/DZBL.AppImage"), None, Some(PackageOwner::Deb)), LinuxInstallKind::AppImage);
        assert!(update_route(LinuxInstallKind::AppImage, "https://api").self_update);
        for k in [LinuxInstallKind::Deb, LinuxInstallKind::Rpm, LinuxInstallKind::Pacman, LinuxInstallKind::Flatpak, LinuxInstallKind::Tarball] {
            assert!(!update_route(k, "https://api").self_update, "{k:?} must never self-replace");
        }
    }

    #[test]
    fn flatpak_then_package_owner_then_tarball() {
        assert_eq!(classify(None, Some("com.dayzbeanslauncher.Launcher"), None), LinuxInstallKind::Flatpak);
        assert_eq!(classify(None, None, Some(PackageOwner::Rpm)), LinuxInstallKind::Rpm);
        assert_eq!(classify(Some(""), None, None), LinuxInstallKind::Tarball);
    }

    #[test]
    fn routes_point_at_the_tauri_format_or_the_download_page() {
        let r = update_route(LinuxInstallKind::Deb, "https://api.example.com/api");
        assert_eq!(r.download_url.as_deref(), Some("https://api.example.com/api/launcher/download/linux/deb?runtime=tauri"));
        assert!(!r.package_manager_hint);
        let t = update_route(LinuxInstallKind::Tarball, "https://api");
        assert_eq!(t.download_url.as_deref(), Some(DOWNLOAD_PAGE_URL));
        assert!(!t.package_manager_hint);
        let p = update_route(LinuxInstallKind::Pacman, "https://api");
        assert_eq!(p.download_url.as_deref(), Some(DOWNLOAD_PAGE_URL));
        assert!(p.package_manager_hint);
    }
}
