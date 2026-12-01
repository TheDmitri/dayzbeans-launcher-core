import {
  DzsaSettingsSnapshot,
  parseDzsaSnapshot,
  previewOfSnapshot,
} from './dzsa-import';

function snapshot(raw: unknown): DzsaSettingsSnapshot | null {
  return parseDzsaSnapshot(raw, '/docs/dzsalauncher/settings.json');
}

describe('dzsa-import', () => {
  describe('parseDzsaSnapshot', () => {
    it('returns null for non-object input', () => {
      expect(snapshot(null)).toBeNull();
      expect(snapshot('garbage')).toBeNull();
      expect(snapshot([1, 2])).toBeNull();
    });

    it('maps DZSA JsonProperty names onto the snapshot fields', () => {
      const s = snapshot({
        dayzpath: 'D:\\Steam\\steamapps\\common\\DayZ',
        ingamename: 'Beans',
        additionalparameters: '-dologs',
        lastpassword: 'pw',
        additionalmods: '@Extra',
        window: true,
        nopause: true,
        nosplash: true,
        nobenchmark: false,
        scriptdebug: false,
        discordPresence: true,
        maxping: 150,
        favourites: [{ ip: '51.68.10.20', port: 27016 }],
      });

      expect(s).not.toBeNull();
      expect(s!.dayzPath).toBe('D:\\Steam\\steamapps\\common\\DayZ');
      expect(s!.ingameName).toBe('Beans');
      expect(s!.additionalParameters).toBe('-dologs');
      expect(s!.lastPassword).toBe('pw');
      expect(s!.additionalMods).toBe('@Extra');
      expect(s!.window).toBeTrue();
      expect(s!.noPause).toBeTrue();
      expect(s!.noSplash).toBeTrue();
      expect(s!.noBenchmark).toBeFalse();
      expect(s!.scriptDebug).toBeFalse();
      expect(s!.discordPresence).toBeTrue();
      expect(s!.maxPing).toBe(150);
      expect(s!.favourites).toEqual([{ ip: '51.68.10.20', port: 27016 }]);
    });

    it('deduplicates and drops malformed endpoints', () => {
      const s = snapshot({
        favourites: [
          { ip: '1.2.3.4', port: 2302 },
          { ip: '1.2.3.4', port: 2302 },
          { ip: '', port: 2302 },
          { ip: '5.6.7.8', port: 0 },
          { ip: '5.6.7.8', port: 70000 },
          { ip: '5.6.7.8', port: 2302.5 },
          'garbage',
          { ip: '9.8.7.6', port: 2402 },
        ],
      });

      expect(s!.favourites).toEqual([
        { ip: '1.2.3.4', port: 2302 },
        { ip: '9.8.7.6', port: 2402 },
      ]);
    });

    it('keeps parseable join dates, nulls unparseable ones, drops entries without endpoint', () => {
      const s = snapshot({
        latestjoined: [
          { joined: '2026-10-16T18:51:41.1234567+02:00', endpoint: { ip: '1.2.3.4', port: 2302 } },
          { joined: 'not-a-date', endpoint: { ip: '5.6.7.8', port: 2402 } },
          { joined: '2026-01-01T00:00:00' },
          { endpoint: { ip: '9.9.9.9', port: 2302 } },
        ],
      });

      expect(s!.latestJoined.length).toBe(3);
      expect(s!.latestJoined[0].joined).toBe('2026-10-16T18:51:41.1234567+02:00');
      expect(s!.latestJoined[1].joined).toBeNull();
      expect(s!.latestJoined[2].endpoint).toEqual({ ip: '9.9.9.9', port: 2302 });
    });

    it('ignores empty and non-string scalar fields', () => {
      const s = snapshot({
        dayzpath: '   ',
        ingamename: 42,
        lastpassword: '',
        window: 'yes',
        maxping: -5,
      });

      expect(s!.dayzPath).toBeUndefined();
      expect(s!.ingameName).toBeUndefined();
      expect(s!.lastPassword).toBeUndefined();
      expect(s!.window).toBeUndefined();
      expect(s!.maxPing).toBeUndefined();
    });

    it('never carries the DZSA tracking guid', () => {
      const s = snapshot({ guid: 'their-tracking-id', favourites: [] });
      expect(s).not.toBeNull();
      expect(JSON.stringify(s)).not.toContain('their-tracking-id');
    });
  });

  describe('previewOfSnapshot', () => {
    it('exposes counts and presence flags but no user values', () => {
      const s = snapshot({
        dayzpath: 'C:\\Games\\DayZ',
        ingamename: 'Survivor',
        lastpassword: 'hunter2',
        additionalparameters: '-cpuCount=8',
        favourites: [
          { ip: '1.2.3.4', port: 2302 },
          { ip: '5.6.7.8', port: 2402 },
        ],
        hidden: [{ ip: '9.9.9.9', port: 2302 }],
        latestjoined: [
          { joined: '2026-01-01T10:00:00', endpoint: { ip: '1.2.3.4', port: 2302 } },
        ],
      })!;

      const preview = previewOfSnapshot(s);
      expect(preview.favourites).toBe(2);
      expect(preview.hidden).toBe(1);
      expect(preview.joinHistory).toBe(1);
      expect(preview.hasDayZPath).toBeTrue();
      expect(preview.hasIngameName).toBeTrue();
      expect(preview.hasServerPassword).toBeTrue();
      expect(preview.hasLaunchParameters).toBeTrue();

      const serialized = JSON.stringify(preview);
      expect(serialized).not.toContain('hunter2');
      expect(serialized).not.toContain('Survivor');
      expect(serialized).not.toContain('1.2.3.4');
    });
  });
});
