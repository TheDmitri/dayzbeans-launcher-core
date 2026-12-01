/**
 * How a Linux launcher was installed, and how it gets its updates — pure, so it can
 * be tested without Electron. The probing (env, package databases) is in
 * linux-install.ts; the Tauri build has the same rules in launcher-core
 * (`linux_install`), keep both in step.
 *
 * Only an AppImage can replace itself: the updater copies the new AppImage over
 * $APPIMAGE. Every other install belongs to something else (dpkg, rpm, pacman,
 * Flatpak, or the player who unpacked a tar.gz), and overwriting its files would
 * leave the package database describing files that are no longer there. Those get
 * the update offered as a download of their own format instead.
 */

export type LinuxInstallKind = 'appimage' | 'deb' | 'rpm' | 'pacman' | 'flatpak' | 'tarball';

/** Package database that owns the running executable, if any. */
export type LinuxPackageOwner = 'deb' | 'rpm' | 'pacman' | null;

export interface LinuxInstallFacts {
  /** $APPIMAGE: set by the AppImage runtime to the file the player launched. */
  appImage?: string;
  /** $FLATPAK_ID: set inside a Flatpak sandbox. */
  flatpakId?: string;
  owner: LinuxPackageOwner;
}

export function classifyLinuxInstall(facts: LinuxInstallFacts): LinuxInstallKind {
  if (facts.appImage) return 'appimage';
  if (facts.flatpakId) return 'flatpak';
  if (facts.owner) return facts.owner;
  return 'tarball';
}

/** Where a package-managed install sends the player when it cannot update itself. */
export const DOWNLOAD_PAGE_URL = 'https://dayzbeanslauncher.com/download';

export interface LinuxUpdateRoute {
  /** The updater may download and replace the running build. */
  selfUpdate: boolean;
  /** What the "Download" action opens (null: keep the manifest's own URL). */
  downloadUrl: string | null;
  /** Show "or update with your package manager": the install has a repository. */
  packageManagerHint: boolean;
}

/**
 * The backend serves each format of the latest release at a stable redirect
 * (`/launcher/download/linux/{deb|rpm|tar.gz}`). AUR and Flatpak installs have no
 * file of ours to fetch: the download page, plus the package manager hint.
 */
export function linuxUpdateRoute(kind: LinuxInstallKind, apiUrl: string, runtime?: 'tauri'): LinuxUpdateRoute {
  const query = runtime ? `?runtime=${runtime}` : '';
  const direct = (format: string): LinuxUpdateRoute => ({
    selfUpdate: false,
    downloadUrl: `${apiUrl}/launcher/download/linux/${format}${query}`,
    packageManagerHint: false,
  });
  switch (kind) {
    case 'appimage':
      return { selfUpdate: true, downloadUrl: null, packageManagerHint: false };
    case 'deb':
      return direct('deb');
    case 'rpm':
      return direct('rpm');
    case 'tarball':
      return direct('tar.gz');
    case 'pacman':
    case 'flatpak':
      return { selfUpdate: false, downloadUrl: DOWNLOAD_PAGE_URL, packageManagerHint: true };
  }
}
