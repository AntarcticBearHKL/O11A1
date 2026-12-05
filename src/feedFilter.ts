import type { Settings } from './types';

export type FeedTimeFilter = 'off' | 'three_days' | 'week' | 'month' | 'year';

export const FEED_TIME_OPTIONS: Array<{ value: FeedTimeFilter; label: string }> = [
  { value: 'off', label: '关闭' },
  { value: 'three_days', label: '三天内' },
  { value: 'week', label: '本周' },
  { value: 'month', label: '本月' },
  { value: 'year', label: '本年' },
];

/// First publish timestamp allowed by the selected filter. `null` means "no
/// date restriction". Milliseconds since epoch are converted to seconds.
export function feedTimeCutoff(
  value: string | undefined | null,
  now = new Date(),
): number | null {
  switch (value as FeedTimeFilter) {
    case 'three_days':
      return now.getTime() / 1000 - 3 * 24 * 60 * 60;
    case 'week': {
      const day = new Date(now);
      day.setHours(0, 0, 0, 0);
      const mondayOffset = (day.getDay() + 6) % 7;
      day.setDate(day.getDate() - mondayOffset);
      return day.getTime() / 1000;
    }
    case 'month':
      return new Date(now.getFullYear(), now.getMonth(), 1).getTime() / 1000;
    case 'year':
      return new Date(now.getFullYear(), 0, 1).getTime() / 1000;
    default:
      return null;
  }
}

export function feedFilterActive(
  settings: Pick<Settings, 'feed_filter_watched' | 'feed_time_filter'>,
): boolean {
  return Boolean(settings.feed_filter_watched) || feedTimeCutoff(settings.feed_time_filter) !== null;
}

/// The home-feed rule from the mobile client: drop watched bvids when asked,
/// then drop anything published before the selected calendar boundary.
export function feedAllows(
  item: Record<string, any>,
  settings: Pick<Settings, 'feed_filter_watched' | 'feed_time_filter'>,
  watched: Set<string>,
  now = new Date(),
): boolean {
  const bvid = String(item?.bvid || '').trim();
  if (settings.feed_filter_watched && bvid && watched.has(bvid)) return false;
  const cutoff = feedTimeCutoff(settings.feed_time_filter, now);
  if (cutoff === null) return true;
  let published = Number(item?.pub_ts || item?.pubdate || 0);
  if (!Number.isFinite(published) || published <= 0) return false;
  if (published > 100_000_000_000) published /= 1000;
  return published >= cutoff;
}
