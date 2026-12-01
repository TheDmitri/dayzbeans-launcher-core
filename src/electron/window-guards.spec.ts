import { decideNavigation, decideWindowOpen, guardWebContents, GuardedWebContents } from './window-guards';

const APP = 'file:///opt/launcher/resources/app.asar/dist-angular/dayz-launcher/browser/index.html#/servers';

describe('window-guards', () => {
  describe('decideWindowOpen', () => {
    it('sends http and https to the browser', () => {
      expect(decideWindowOpen('https://discord.gg/GzDenrZS3c')).toBe('external');
      expect(decideWindowOpen('http://example.com/page')).toBe('external');
    });

    it('denies every other scheme', () => {
      for (const url of ['file:///etc/passwd', 'javascript:alert(1)', 'about:blank', 'data:text/html,hi',
        'steam://run/221100', 'dayzbeans://join/1', 'not a url', '']) {
        expect(decideWindowOpen(url)).withContext(url).toBe('deny');
      }
    });
  });

  describe('decideNavigation', () => {
    it('allows a hash change on the app page', () => {
      expect(decideNavigation(APP, APP.replace('#/servers', '#/mods'))).toBe('allow');
    });

    it('allows the dev and e2e renderer to stay on its own page', () => {
      expect(decideNavigation('http://localhost:4200/#/servers', 'http://localhost:4200/#/settings')).toBe('allow');
    });

    it('sends a link to another site to the browser', () => {
      expect(decideNavigation(APP, 'https://www.reddit.com/r/dayzbeanslauncher')).toBe('external');
      expect(decideNavigation('http://localhost:4200/', 'http://localhost:4200/other')).toBe('external');
    });

    it('denies other documents and schemes', () => {
      expect(decideNavigation(APP, 'file:///etc/passwd')).toBe('deny');
      expect(decideNavigation(APP, 'file:///opt/launcher/other.html')).toBe('deny');
      expect(decideNavigation(APP, 'javascript:alert(1)')).toBe('deny');
      expect(decideNavigation(APP, 'garbage')).toBe('deny');
    });
  });

  describe('guardWebContents', () => {
    function fake(url = APP) {
      const listeners: Record<string, (...args: any[]) => void> = {};
      let openHandler: ((d: { url: string }) => { action: string }) | null = null;
      const contents = {
        getURL: () => url,
        setWindowOpenHandler: (h: any) => { openHandler = h; },
        on: (event: string, listener: any) => { listeners[event] = listener; },
      } as unknown as GuardedWebContents;
      return { contents, listeners, open: (u: string) => openHandler!({ url: u }) };
    }

    it('never creates a child window and opens web links externally', () => {
      const { contents, open } = fake();
      const opened: string[] = [];
      guardWebContents(contents, (u) => opened.push(u));
      expect(open('https://youtube.com/@DayZBeansLauncher')).toEqual({ action: 'deny' });
      expect(open('file:///etc/passwd')).toEqual({ action: 'deny' });
      expect(opened).toEqual(['https://youtube.com/@DayZBeansLauncher']);
    });

    it('blocks navigation away from the app', () => {
      const { contents, listeners } = fake();
      const opened: string[] = [];
      guardWebContents(contents, (u) => opened.push(u));
      const nav = (u: string) => {
        const event = { preventDefault: jasmine.createSpy('preventDefault') };
        listeners['will-navigate'](event, u);
        return event.preventDefault.calls.count() > 0;
      };
      expect(nav(APP.replace('#/servers', '#/about'))).toBeFalse();
      expect(nav('https://x.com/dzbeanslauncher')).toBeTrue();
      expect(nav('file:///tmp/evil.html')).toBeTrue();
      expect(opened).toEqual(['https://x.com/dzbeanslauncher']);
    });

    it('refuses <webview> tags', () => {
      const { contents, listeners } = fake();
      guardWebContents(contents, () => {});
      const event = { preventDefault: jasmine.createSpy('preventDefault') };
      listeners['will-attach-webview'](event);
      expect(event.preventDefault).toHaveBeenCalled();
    });
  });
});
