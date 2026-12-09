import { call, callRaw, formatDuration } from './api';

export interface LaunchOptions {
  bvid?: string;
  cid?: number;
  aid?: number;
  title?: string;
  cover?: string;
  startMs?: number;
  quality?: number;
  url?: string;
  audioUrl?: string;
  audioIndex?: number;
  parts?: Array<{ cid: number; title: string; index: number }>;
  partIndex?: number;
  seasonId?: number;
  epId?: number;
  /// `false` for stream/auto-play so it never writes Bilibili history; direct
  /// opens leave it unset (the native player defaults to reporting).
  reportHistory?: boolean;
}

/// Left-click reuses the most recently focused player window (the shell
/// decides); `newWindow` (Ctrl+left-click) always opens a fresh one.
export async function launchPlayer(options: LaunchOptions, newWindow = false): Promise<void> {
  await window.o11a1.player.launch(options, newWindow);
}

/// Warm the two server calls the native player repeats on every open. A card
/// hover is the natural moment: the user usually clicks within a second or
/// two, so the player can reuse the view/playurl responses instead of paying
/// the network round-trip again. Fire-and-forget; a failure only means the
/// real open resolves normally.
const preparedVideos = new Map<string, number>();
const PREPARE_TTL = 30_000;
const PREPARE_MAX = 64;

export function prepareVideo(bvid?: string, cid?: number): void {
  const id = String(bvid || '').trim();
  const part = Number(cid || 0);
  if (!id || !part) return;
  const key = `${id}:${part}`;
  const at = preparedVideos.get(key);
  if (at && Date.now() - at < PREPARE_TTL) return;
  if (preparedVideos.size >= PREPARE_MAX) {
    const oldest = preparedVideos.keys().next().value;
    if (oldest) preparedVideos.delete(oldest);
  }
  preparedVideos.set(key, Date.now());
  callRaw('video.prepare', { bvid: id, cid: part }).catch(() => {});
}

/// Resolve one PGC episode as a direct stream. Only used when a season's data
/// has no `bvid`; normal episodes launch through `bvid`/`cid` like any video,
/// which keeps the DASH quality menu and cid-based danmaku.
export async function resolvePgcSource(epId: number, cid: number): Promise<{ url: string; audioUrl?: string }> {
  const combined = await call<any>('pgc.playurl', { epId, cid });
  if (combined.code !== 0) throw new Error(combined.message || `播放失败（code=${combined.code}）`);
  const url = combined.durl?.[0]?.url;
  if (url) return { url };
  const dash = await call<any>('pgc.playurl_dash', { epId, cid });
  if (dash.code !== 0) throw new Error(dash.message || `播放失败（code=${dash.code}）`);
  const videos = (dash.video || []).slice().sort((a: any, b: any) => {
    const score = (track: any) => (track.codecid === 7 ? 3 : track.codecid === 12 ? 2 : 1) * 1_000_000 + (track.bandwidth || 0);
    return score(b) - score(a);
  });
  const audios = (dash.audio || []).slice().sort((a: any, b: any) => (b.bandwidth || 0) - (a.bandwidth || 0));
  const videoUrl = videos[0]?.base_url || videos[0]?.backup_urls?.[0];
  const audioUrl = audios[0]?.base_url || audios[0]?.backup_urls?.[0];
  if (!videoUrl) throw new Error('没有可用的播放地址');
  return { url: videoUrl, audioUrl };
}

/// Merge one queue row the way the native client does: dedupe by bvid, move
/// the current marker instead of appending a duplicate, keep the newest 200.
async function queueWrite(entry: Record<string, any>, makeCurrent: boolean): Promise<void> {
  if (!entry?.bvid) return;
  // The queue is a mirror of Bilibili's 稍后再看. Add before the local write so
  // the native player's next/prev rows match the account list.
  await call('toview.add', {
    bvid: entry.bvid,
    aid: Number(entry.aid) || 0,
  }).catch(() => {});
  const settings = await call<any>('settings.get');
  const playlist = Array.isArray(settings.playlist) ? settings.playlist.map((row: any) => ({ ...row })) : [];
  const index = playlist.findIndex((row: any) => row.bvid === entry.bvid);
  const merge = (base: any) => {
    const next = { ...base };
    for (const key of ['title', 'owner', 'duration', 'cover']) {
      if (String(entry[key] || '').trim()) next[key] = entry[key];
    }
    if (Number(entry.cid) > 0) next.cid = entry.cid;
    if (Number(entry.aid) > 0) next.aid = entry.aid;
    next.bvid = entry.bvid;
    return next;
  };
  let current = Number.isInteger(settings.playlist_current) ? settings.playlist_current : -1;
  if (index >= 0) {
    playlist[index] = merge(playlist[index]);
    if (makeCurrent) current = index;
  } else {
    playlist.push(merge({ bvid: entry.bvid, cid: 0, aid: 0, title: '', owner: '', duration: '', cover: '' }));
    if (makeCurrent) current = playlist.length - 1;
  }
  // Bilibili's 稍后再看 caps at 100. Drop the oldest mirror rows and remove
  // them from the account list too, keeping the local queue in sync.
  if (playlist.length > 100) {
    const dropped = playlist.splice(0, playlist.length - 100);
    if (current >= 0) current = current - dropped.length;
    for (const row of dropped) {
      if (Number(row.aid) > 0) call('toview.del', { aid: Number(row.aid) }).catch(() => {});
    }
  }
  await call('settings.patch', {
    playlist,
    playlist_current: current >= 0 && current < playlist.length ? current : null,
  });
}

/// Replace the local queue with the account's 稍后再看 list. Called once when
/// the shell boots so the old local-only playlist is reset.
export async function syncWatchLaterPlaylist(): Promise<{
  playlist: any[];
  playlist_current: number | null;
}> {
  const [data, settings] = await Promise.all([
    call<{ items?: Array<Record<string, any>> }>('toview.list'),
    call<any>('settings.get'),
  ]);
  const oldPlaylist = Array.isArray(settings?.playlist) ? settings.playlist : [];
  const oldCurrent = Number.isInteger(settings?.playlist_current)
    ? settings.playlist_current
    : -1;
  const currentBvid = oldCurrent >= 0 ? String(oldPlaylist[oldCurrent]?.bvid || '') : '';
  const playlist = (data?.items || [])
    .filter((item) => item?.bvid)
    .map((item) => ({
      bvid: String(item.bvid),
      cid: Number(item.cid) || 0,
      aid: Number(item.aid) || 0,
      title: String(item.title || ''),
      owner: String(item.owner || ''),
      duration: item.duration ? formatDuration(Number(item.duration)) : '',
      cover: String(item.cover || ''),
    }));
  const index = currentBvid ? playlist.findIndex((row) => row.bvid === currentBvid) : -1;
  return { playlist, playlist_current: index >= 0 ? index : null };
}

export async function enqueuePlaylist(entry: Record<string, any>): Promise<void> {
  await queueWrite(entry, true);
}

export async function addToPlaylist(entry: Record<string, any>): Promise<void> {
  await queueWrite(entry, false);
}
