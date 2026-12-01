import { EMBED_REFERER, installYouTubeReferer, RefererSession, withEmbedReferer, YOUTUBE_EMBED_URLS } from './youtube-referer';

describe('youtube-referer', () => {
  describe('withEmbedReferer', () => {
    it('adds the launcher site when the request has no Referer (file:// page)', () => {
      expect(withEmbedReferer({ 'User-Agent': 'x' })).toEqual({ 'User-Agent': 'x', Referer: EMBED_REFERER });
    });

    it('keeps a Referer the request already carries, whatever its case', () => {
      const dev = { Referer: 'http://localhost:4200/' };
      expect(withEmbedReferer(dev)).toBe(dev);
      const lower = { referer: 'http://localhost:4200/' };
      expect(withEmbedReferer(lower)).toBe(lower);
    });
  });

  describe('installYouTubeReferer', () => {
    it('hooks the embed document on both YouTube hosts only', () => {
      let urls: string[] = [];
      let listener: Parameters<RefererSession['webRequest']['onBeforeSendHeaders']>[1] | undefined;
      installYouTubeReferer({ webRequest: { onBeforeSendHeaders: (filter, l) => { urls = filter.urls; listener = l; } } });

      expect(urls).toEqual(YOUTUBE_EMBED_URLS);
      expect(urls.every(u => u.includes('/embed/'))).toBeTrue();

      let sent: Record<string, string> | undefined;
      listener!({ requestHeaders: {} }, r => { sent = r.requestHeaders; });
      expect(sent).toEqual({ Referer: EMBED_REFERER });
    });
  });
});
