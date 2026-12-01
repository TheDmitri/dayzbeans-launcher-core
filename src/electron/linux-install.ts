import { execFile } from 'child_process';
import * as fs from 'fs';
import { classifyLinuxInstall, LinuxInstallKind, LinuxPackageOwner } from './linux-install-policy';

/**
 * Probes how this Linux launcher was installed (see linux-install-policy.ts).
 *
 * Package ownership is asked of the package databases with read-only queries that
 * need no root: `dpkg-query -S`, `rpm -qf`, `pacman -Qo` on the real path of the
 * running executable. A tool that is not installed answers ENOENT, which is a no.
 * The answer cannot change while the process runs, so it is computed once.
 */
let cached: Promise<LinuxInstallKind> | null = null;

export function detectLinuxInstall(): Promise<LinuxInstallKind> {
  if (!cached) cached = probe();
  return cached;
}

async function probe(): Promise<LinuxInstallKind> {
  const appImage = process.env['APPIMAGE'];
  const flatpakId = process.env['FLATPAK_ID'];
  let owner: LinuxPackageOwner = null;
  if (!appImage && !flatpakId) {
    let exe = process.execPath;
    try {
      exe = fs.realpathSync(exe);
    } catch {
      // keep execPath
    }
    if (await succeeds('dpkg-query', ['-S', exe])) owner = 'deb';
    else if (await succeeds('rpm', ['-qf', exe])) owner = 'rpm';
    else if (await succeeds('pacman', ['-Qo', exe])) owner = 'pacman';
  }
  const kind = classifyLinuxInstall({ appImage, flatpakId, owner });
  console.log(`🐧 Linux install type: ${kind}`);
  return kind;
}

function succeeds(cmd: string, args: string[]): Promise<boolean> {
  return new Promise(resolve => {
    execFile(cmd, args, { timeout: 5000 }, error => resolve(!error));
  });
}
