/**
 * The DayZ build the player has installed, read from the client exe's version resource.
 *
 * The launch path resolves DayZ_BE.exe (the BattlEye bootstrapper, versioned on its own);
 * the game build lives in DayZ_x64.exe next to it. Each edition resolves its own folder,
 * so Experimental is compared against the Experimental client.
 *
 * Cached by path + mtime: Steam rewrites the exe on an update, which changes the mtime,
 * so a game updated while the launcher is open is picked up on the next join.
 */
import * as fs from 'fs';
import * as path from 'path';

import { GameEdition } from './dayz-install-locator';
import { findDayZExecutable } from './dayz-launcher';
import { logToFile } from './logger';
import { pickGameVersion, readPeVersionInfo } from './pe-version';

export const DAYZ_CLIENT_EXECUTABLE = 'DayZ_x64.exe';

const cache = new Map<string, { mtimeMs: number; version: string | null }>();

/** Null whenever anything is unknown: the caller then skips the check, never blocks. */
export async function readDayZGameVersion(edition: GameEdition): Promise<string | null> {
  const launchExe = await findDayZExecutable(edition);
  if (!launchExe) return null;
  const clientExe = path.join(path.dirname(launchExe), DAYZ_CLIENT_EXECUTABLE);

  let handle: fs.promises.FileHandle | null = null;
  try {
    const { mtimeMs } = await fs.promises.stat(clientExe);
    const hit = cache.get(clientExe);
    if (hit && hit.mtimeMs === mtimeMs) return hit.version;

    handle = await fs.promises.open(clientExe, 'r');
    const file = handle;
    const info = await readPeVersionInfo(async (offset, length) => {
      const buffer = Buffer.alloc(length);
      const { bytesRead } = await file.read(buffer, 0, length, offset);
      return buffer.subarray(0, bytesRead);
    });
    const version = pickGameVersion(info);
    // Raw values logged once per exe build: the exe's version format is not documented,
    // and these lines are how it gets confirmed from a player's app-debug.log.
    logToFile(`[DayZ version${edition.id === 'experimental' ? ' (Experimental)' : ''}] ${clientExe}: ` +
      `fixed=${info?.fixed ?? '-'} FileVersion=${info?.fileVersion ?? '-'} ProductVersion=${info?.productVersion ?? '-'} → ${version ?? 'unknown'}`);
    cache.set(clientExe, { mtimeMs, version });
    return version;
  } catch (error) {
    logToFile(`[DayZ version] Could not read ${clientExe}: ${(error as Error).message}`);
    return null;
  } finally {
    await handle?.close().catch(() => undefined);
  }
}
