import { DOWNLOAD_PAGE_URL, LinuxInstallKind, classifyLinuxInstall, linuxUpdateRoute } from './linux-install-policy';

describe('linux-install-policy', () => {
  const API = 'https://api.example.com/api';

  it('classifies AppImage first, then Flatpak, then the package owner, else tar.gz', () => {
    expect(classifyLinuxInstall({ appImage: '/home/p/DZBL.AppImage', owner: 'deb' })).toBe('appimage');
    expect(classifyLinuxInstall({ flatpakId: 'com.dayzbeanslauncher.Launcher', owner: null })).toBe('flatpak');
    expect(classifyLinuxInstall({ owner: 'deb' })).toBe('deb');
    expect(classifyLinuxInstall({ owner: 'rpm' })).toBe('rpm');
    expect(classifyLinuxInstall({ owner: 'pacman' })).toBe('pacman');
    expect(classifyLinuxInstall({ appImage: '', owner: null })).toBe('tarball');
  });

  it('lets only an AppImage replace itself', () => {
    expect(linuxUpdateRoute('appimage', API)).toEqual({ selfUpdate: true, downloadUrl: null, packageManagerHint: false });
    const managed: LinuxInstallKind[] = ['deb', 'rpm', 'pacman', 'flatpak', 'tarball'];
    for (const kind of managed) {
      expect(linuxUpdateRoute(kind, API).selfUpdate).withContext(kind).toBeFalse();
    }
  });

  it('sends .deb/.rpm/tar.gz installs to their own format of the latest release', () => {
    expect(linuxUpdateRoute('deb', API).downloadUrl).toBe(`${API}/launcher/download/linux/deb`);
    expect(linuxUpdateRoute('rpm', API).downloadUrl).toBe(`${API}/launcher/download/linux/rpm`);
    expect(linuxUpdateRoute('tarball', API).downloadUrl).toBe(`${API}/launcher/download/linux/tar.gz`);
    expect(linuxUpdateRoute('deb', API, 'tauri').downloadUrl).toBe(`${API}/launcher/download/linux/deb?runtime=tauri`);
    expect(linuxUpdateRoute('deb', API).packageManagerHint).toBeFalse();
  });

  it('sends AUR and Flatpak installs to the download page, with the package manager hint', () => {
    for (const kind of ['pacman', 'flatpak'] as const) {
      expect(linuxUpdateRoute(kind, API)).toEqual({ selfUpdate: false, downloadUrl: DOWNLOAD_PAGE_URL, packageManagerHint: true });
    }
  });
});
