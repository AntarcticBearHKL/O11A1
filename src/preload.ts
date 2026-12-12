import { call, callRaw, cardCover, cover } from './api';
import { feedAllows, feedFilterActive } from './feedFilter';
import { clearPageCache, putPageCache } from './pageCache';
import { resetFreshFeedCache, warmFreshFeeds } from './feedCache';
import { feedBatchCount, STARTUP_FEED_COUNT } from './feedLayout';
import type { Account, FeedVideo, Settings } from './types';

export interface BootstrapData {
  version?: string;
  settings: Settings;
  account: Account | null;
  sessionReady?: boolean;
  sessionError?: string;
}

export interface PreloadData {
  bootstrap: BootstrapData;
  feed: FeedVideo[];
  hot: Array<{ keyword: string; show_name: string }>;
  history: string[];
  feedError: string;
  /// The saved session was explicitly rejected by the server. The gate must
  /// show the QR login instead of entering with a dead account.
  sessionExpired: boolean;
}

export interface PreloadProgress {
  value: number;
  step: string;
}

let cachedFeed: FeedVideo[] | null = null;
/// True when `cachedFeed` already went through the home feed's watched/time
/// filters. Home can then use it on the first visit even when 过滤看过的 is on.
let cachedFeedFiltered = false;
let cachedSearch: {
  hot: Array<{ keyword: string; show_name: string }>;
  history: string[];
} | null = null;
/// Non-home warming runs once per login. Reset when the account changes.
let warmingAfterEnter = false;

/// The home page consumes the gate's feed exactly once, so entering the shell
/// never shows a skeleton or a second network round-trip. The cache is kept for
/// the lifetime of the window so StrictMode's double mount (dev) is harmless.
export function takePreloadedFeed(): FeedVideo[] | null {
  return cachedFeed;
}

/// Whether the cached first feed already respects the watched/time filters.
export function preloadedFeedFiltered(): boolean {
  return cachedFeedFiltered;
}

export function takePreloadedSearch() {
  return cachedSearch;
}

/// Drop every preloaded snapshot when the account changes. Page data is
/// one-shot and memory-only, but the shell-level feed/search snapshots can also
/// outlive a logout, so clear those too.
export function clearPreloadedData(): void {
  cachedFeed = null;
  cachedFeedFiltered = false;
  cachedSearch = null;
  warmingAfterEnter = false;
  resetFreshFeedCache();
  clearPageCache();
}

/// After a QR login the gate reloads the recommendation once with the new
/// session, so the first screen is already the signed-in feed rather than the
/// anonymous one that was fetched while waiting for the scan.
export async function refreshFeedAfterLogin(account?: Account | null): Promise<FeedVideo[]> {
  // Always fetch a fresh signed-in feed; a page-cache entry from the anonymous
  // preload must not be served here.
  resetFreshFeedCache();
  const feed = await callRaw<FeedVideo[]>('feed.home', { fresh: 0, count: STARTUP_FEED_COUNT });
  if (feed[0]?.pic) {
    localStorage.setItem('o11a1:vinyl-cover', feed[0].pic);
  }
  if (feed.length) {
    cachedFeed = feed;
    cachedFeedFiltered = false;
  }
  const covers = feed.slice(0, 12).map((item) => cardCover(item.pic)).filter(Boolean);
  await Promise.all(covers.map(waitImage));
  warmAfterEnter(account ?? null);
  return feed;
}

function waitImage(url: string): Promise<void> {
  if (!url) return Promise.resolve();
  return new Promise((resolve) => {
    const image = new Image();
    let done = false;
    const finish = () => {
      if (done) return;
      done = true;
      image.onload = null;
      image.onerror = null;
      resolve();
    };
    image.onload = finish;
    image.onerror = finish;
    image.referrerPolicy = 'no-referrer';
    image.src = url;
    setTimeout(finish, 1600);
  });
}

const COVER_KEYS = ['pic', 'cover', 'face', 'avatar', 'images', 'image', 'keyframe'] as const;

/// Pull a small number of image URLs out of a page response. Only known image
/// fields are followed, so titles, descriptions and video URLs are never
/// mistaken for covers.
function collectCovers(value: any, out: string[], cap: number): void {
  const seen = new Set<any>();
  const walk = (node: any, depth: number) => {
    if (!node || out.length >= cap || depth > 5) return;
    if (typeof node === 'string') {
      if (/^https?:\/\//i.test(node)) out.push(node);
      return;
    }
    if (Array.isArray(node)) {
      for (const row of node.slice(0, 6)) {
        walk(row, depth + 1);
        if (out.length >= cap) return;
      }
      return;
    }
    if (typeof node !== 'object' || seen.has(node)) return;
    seen.add(node);
    for (const key of COVER_KEYS) {
      if (key in node) walk(node[key], depth + 1);
      if (out.length >= cap) return;
    }
  };
  walk(value, 0);
}

interface PreloadJob {
  method: string;
  params: Record<string, any>;
  timeout?: number;
}

async function prefetchPage(job: PreloadJob): Promise<any | null> {
  try {
    const data = await withTimeout<any>(
      callRaw<any>(job.method, job.params),
      job.timeout ?? 5000,
      null,
    );
    if (data === null || data === undefined) return null;
    putPageCache(job.method, job.params, data);
    return data;
  } catch {
    return null;
  }
}

/// Warm every page's default first view while the login / boot panel is still
/// on screen. Data is put into the one-shot page cache; images are warmed for
/// the first cards so the first paint is complete instead of filling in.
export async function preloadPages(
  account: Account | null,
  onProgress?: (done: number, total: number) => void,
): Promise<void> {
  const jobs: PreloadJob[] = [];
  if (account) {
    jobs.push(
      { method: 'favorites.folders.all', params: {} },
      { method: 'history.list', params: { max: 100, viewAt: 0 } },
      { method: 'downloads.list', params: {} },
      { method: 'dynamic.list', params: { offset: '', type: 'all' } },
      { method: 'messages.unread', params: {} },
      { method: 'messages.list', params: { kind: 'reply' } },
    );
  } else {
    jobs.push({ method: 'downloads.list', params: {} });
  }
  jobs.push(
    { method: 'regions.latest', params: { rid: 1, page: 1, ps: 24 } },
    { method: 'pgc.timeline', params: {} },
    { method: 'live.index', params: {} },
    { method: 'fish.state', params: {} },
  );
  if (account) {
    jobs.push(
      { method: 'messages.dm.sessions', params: {} },
      // `account.nav` is checked exactly once by `preloadAll`; repeating it
      // here put a second 0.6–1.6s server call on the boot path.
      { method: 'member.vip', params: {}, timeout: 6000 },
    );
  }
  let done = 0;
  const warmed: any[] = [];
  // Page warming is background work. Three concurrent jobs keep it from
  // saturating the same connection pool the home feed and its covers need.
  let jobCursor = 0;
  const jobWorker = async () => {
    while (true) {
      const index = jobCursor;
      jobCursor += 1;
      if (index >= jobs.length) return;
      const data = await prefetchPage(jobs[index]);
      if (data !== null) warmed.push(data);
      done += 1;
      onProgress?.(done, jobs.length);
    }
  };
  await Promise.all(
    Array.from({ length: Math.min(3, jobs.length) }, () => jobWorker()),
  );

  const urls: string[] = [];
  for (const data of warmed) collectCovers(data, urls, 6);
  const covers = [...new Set(urls)].slice(0, 32).map((url) => cardCover(url)).filter(Boolean);
  let coverCursor = 0;
  const coverWorker = async () => {
    while (true) {
      const index = coverCursor;
      coverCursor += 1;
      if (index >= covers.length) return;
      await waitImage(covers[index]);
    }
  };
  await Promise.all(
    Array.from({ length: Math.min(8, covers.length) }, () => coverWorker()),
  );
}

/// Warm everything that is not the home feed after the shell is already on
/// screen. The home feed is the only startup request allowed to hold entry;
/// search, page data and the refresh buffer must not compete with it.
export function warmAfterEnter(account: Account | null): void {
  if (warmingAfterEnter) return;
  warmingAfterEnter = true;
  Promise.all([
    withTimeout(call<Array<{ keyword: string; show_name: string }>>('search.hot').catch(() => []), 4000, []),
    withTimeout(call<string[]>('search.history.get').catch(() => []), 4000, []),
  ])
    .then(([hot, history]) => {
      putPageCache('search.hot', {}, hot);
      putPageCache('search.history.get', {}, history);
      cachedSearch = { hot, history };
    })
    .catch(() => {});
  preloadPages(account).catch(() => {});
  warmFreshFeeds(2).catch(() => {});
}

function withTimeout<T>(promise: Promise<T>, ms: number, fallback: T): Promise<T> {
  return Promise.race([
    promise,
    new Promise<T>((resolve) => setTimeout(() => resolve(fallback), ms)),
  ]);
}

function delay(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/// The home grid shows the 480px rendition first (the same `cardCover` URL
/// `CoverImage` asks for), so the boot screen warms exactly that URL. A failed
/// thumbnail falls back to the full cover; both are best-effort with a short
/// timeout so one dead CDN edge cannot hold the shell forever.
const COVER_TIMEOUT_MS = 3000;
const COVER_CONCURRENCY = 10;
/// The boot screen only waits for the cards that can be on the first screen.
/// Loading every cover before entering was the largest fixed startup delay on
/// a slow CDN: 35–56 images at 10 concurrent, each with a 3s timeout.
const BOOT_COVER_COUNT = 12;
const BOOT_COVER_BUDGET_MS = 1_500;

function loadCoverImage(url: string): Promise<boolean> {
  return new Promise((resolve) => {
    if (!url) {
      resolve(true);
      return;
    }
    const image = new Image();
    let settled = false;
    const finish = (ok: boolean) => {
      if (settled) return;
      settled = true;
      window.clearTimeout(timer);
      image.onload = null;
      image.onerror = null;
      resolve(ok);
    };
    const timer = window.setTimeout(() => finish(false), COVER_TIMEOUT_MS);
    image.referrerPolicy = 'no-referrer';
    image.decoding = 'async';
    image.onload = () => {
      const decoded = image.decode?.();
      if (decoded) decoded.then(() => finish(true)).catch(() => finish(true));
      else finish(true);
    };
    image.onerror = () => finish(false);
    image.src = url;
  });
}

/// Wait for every cover of the first home batch before the shell enters. The
/// grid renders those exact URLs from the HTTP cache, so the first frame has
/// all previews instead of a row of empty boxes filling in one by one.
async function preloadFeedCovers(
  feed: FeedVideo[],
  report: (progress: PreloadProgress) => void,
): Promise<void> {
  const targets = feed
    .slice(0, BOOT_COVER_COUNT)
    .map((item) => ({
      thumb: cardCover(item.pic || ''),
      full: cover(item.pic || ''),
    }))
    .filter((target) => target.thumb || target.full);
  const total = targets.length;
  if (!total) return;
  let done = 0;
  let cursor = 0;
  let closed = false;
  const worker = async () => {
    while (true) {
      const index = cursor;
      cursor += 1;
      if (index >= total) return;
      const target = targets[index];
      let ok = await loadCoverImage(target.thumb);
      if (!ok && target.full && target.full !== target.thumb) {
        ok = await loadCoverImage(target.full);
      }
      done += 1;
      if (!closed) {
        report({
          value: 0.76 + 0.22 * (done / total),
          step: `正在加载首页预览 ${done}/${total}…`,
        });
      }
    }
  };
  const work = Promise.all(
    Array.from({ length: Math.min(COVER_CONCURRENCY, total) }, () => worker()),
  );
  // Never let one slow CDN edge hold the shell. The workers keep warming the
  // remaining first-screen covers while the home page paints.
  await Promise.race([
    work,
    new Promise<void>((resolve) => window.setTimeout(resolve, BOOT_COVER_BUDGET_MS)),
  ]);
  closed = true;
}

async function bootstrapWithRetry(report: (progress: PreloadProgress) => void): Promise<BootstrapData> {
  let lastError: any = null;
  for (let attempt = 0; attempt < 40; attempt += 1) {
    try {
      return await call<BootstrapData>('app.bootstrap');
    } catch (error: any) {
      lastError = error;
      report({
        value: Math.min(0.18, 0.04 + attempt * 0.004),
        step: '正在启动视频引擎…',
      });
      await delay(500);
    }
  }
  throw lastError || new Error('视频引擎启动超时');
}

/// Load the home page before the saved account enters. Only the home feed and
/// one account check may block entry; every other page is warmed afterwards by
/// `warmAfterEnter`.
export async function preloadAll(
  report: (progress: PreloadProgress) => void,
  onBootstrap?: (bootstrap: BootstrapData) => void,
): Promise<PreloadData> {
  report({ value: 0.04, step: '正在连接视频引擎…' });
  const bootstrap = await bootstrapWithRetry(report);
  onBootstrap?.(bootstrap);
  report({
    value: 0.16,
    step: bootstrap.account ? `正在恢复 ${bootstrap.account.uname} 的账号…` : '正在准备登录…',
  });

  // The home feed is the only page that may hold the boot screen. Search and
  // the other tabs are warmed after the shell is visible, so a slow page can
  // never delay the first screen again.
  let feed: FeedVideo[] = [];
  let feedError = '';
  // The account check is independent of the feed. Start it now and await it
  // after the feed so the two server calls overlap instead of serialising.
  const navCheck = bootstrap.account
    ? call<any>('account.nav')
        .then((nav) => ({ nav }))
        .catch(() => null)
    : Promise.resolve(null);
  report({ value: 0.34, step: '正在加载首页推荐…' });
  for (let attempt = 0; attempt < 2; attempt += 1) {
    try {
      feed = await callRaw<FeedVideo[]>('feed.home', {
        fresh: 0,
        count: STARTUP_FEED_COUNT,
      });
      if (feed.length) break;
    } catch (error: any) {
      feedError = error?.message || String(error);
    }
  }

  // Exactly one server-side account check for the whole boot. The page
  // preloader used to repeat it, which added a second 0.6–1.6s call to the
  // critical path. A transient failure keeps the saved account; only an
  // explicit NotLoggedIn logs out.
  let sessionExpired = false;
  if (bootstrap.account) {
    report({ value: 0.72, step: `正在确认 ${bootstrap.account.uname} 的账号…` });
    const result = await navCheck;
    if (result?.nav?.NotLoggedIn) {
      await call('login.logout').catch(() => {});
      bootstrap.account = null;
      sessionExpired = true;
    }
  }

  // The home page's own filters (过滤看过的 / 时间筛选) are applied here too:
  // otherwise the boot screen preloads a feed the home page immediately throws
  // away, and the user enters to a skeleton while it fetches again.
  let feedFiltered = false;
  if (feed.length && feedFilterActive(bootstrap.settings)) {
    let watched = new Set<string>();
    let watchedReady = !bootstrap.settings.feed_filter_watched;
    if (bootstrap.settings.feed_filter_watched) {
      report({ value: 0.74, step: '正在读取观看记录…' });
      try {
        const list = await call<string[]>('watch.bvids');
        watched = new Set(Array.isArray(list) ? list : []);
        watchedReady = true;
      } catch {
        /* Keep the raw feed; Home will retry the filtered load after entry. */
      }
    }
    if (watchedReady) {
      feed = feed.filter((item) => feedAllows(item, bootstrap.settings, watched));
      feedFiltered = true;
    }
  }
  cachedFeedFiltered = feedFiltered;

  if (feed[0]?.pic) {
    localStorage.setItem('o11a1:vinyl-cover', feed[0].pic);
  }
  if (feed.length) {
    report({ value: 0.76, step: '正在加载首页预览…' });
    await preloadFeedCovers(feed, report);
    // The cards' names are part of the feed payload; waiting for the bundled
    // font keeps the first paint from swapping from a fallback face.
    if (document.fonts?.ready) {
      await document.fonts.ready.catch(() => {});
    }
    report({ value: 0.99, step: '正在准备首页…' });
  }
  cachedFeed = feed;
  report({
    value: 1,
    step: feed.length
      ? '首页已就绪'
      : feedError
        ? '首页加载失败，可重试或以游客进入'
        : '首页暂时没有内容',
  });
  return { bootstrap, feed, hot: [], history: [], feedError, sessionExpired };
}
