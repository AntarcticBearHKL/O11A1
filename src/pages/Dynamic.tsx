import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { call, cover, formatCount, relativeTime } from '../api';
import { CoverImage } from '../components/CoverImage';
import { ImageViewer } from '../components/ImageViewer';
import {
  IconActivity, IconBubble, IconLink, IconRefresh, IconShare, IconSpark, IconThumb,
} from '../components/Icons';
import { useApp } from '../context';
import type { DynamicItem, DynamicPage } from '../types';
import { scheduleCardRightClick } from '../rightClickGuard';

type FilterKey = 'all' | 'video' | 'media' | 'forward';

const FILTERS: Array<{ key: FilterKey; label: string }> = [
  { key: 'all', label: '全部' },
  { key: 'video', label: '视频' },
  { key: 'media', label: '图文' },
  { key: 'forward', label: '转发' },
];

/// Dynamic image URLs normally carry no rendition suffix, but a profile or
/// forwarded row may. Strip it once so the rail and the viewer address the
/// same underlying file.
function splitRendition(url: string) {
  const full = cover(url);
  const [path, query] = full.split('?');
  return {
    base: path.replace(/@[^/]+$/, ''),
    query: query ? `?${query}` : '',
    isCdn: /hdslb\.com\/bfs\//i.test(full),
  };
}

function dynamicImage(url: string, large = false) {
  const { base, query, isCdn } = splitRendition(url);
  if (!isCdn || /\.gif$/i.test(base)) return `${base}${query}`;
  return `${base}@${large ? '960w_720h_1c' : '480w_480h_1c'}.webp${query}`;
}

function dynamicFull(url: string) {
  const { base, query, isCdn } = splitRendition(url);
  return isCdn ? `${base}${query}` : cover(url);
}

/// iOS freshness palette: today / this week / this month / quarter / year.
function freshnessTone(ts: number) {
  if (!ts) return 'fresh-muted';
  const age = Math.max(0, Date.now() / 1000 - Number(ts));
  const day = 86400;
  if (age < day) return 'fresh-hot';
  if (age < day * 7) return 'fresh-warm';
  if (age < day * 30) return 'fresh-green';
  if (age < day * 90) return 'fresh-blue';
  if (age < day * 365) return 'fresh-violet';
  return 'fresh-muted';
}

function timeLabel(item: DynamicItem) {
  return item.pub_time || relativeTime(item.pub_ts);
}

function dayKey(ts: number) {
  if (!ts) return 'earlier';
  const date = new Date(ts * 1000);
  return `${date.getFullYear()}-${date.getMonth() + 1}-${date.getDate()}`;
}

function dayLabel(ts: number) {
  if (!ts) return '更早';
  const date = new Date(ts * 1000);
  const today = new Date();
  const startToday = new Date(today.getFullYear(), today.getMonth(), today.getDate()).getTime();
  const start = new Date(date.getFullYear(), date.getMonth(), date.getDate()).getTime();
  const days = Math.round((startToday - start) / 86400000);
  if (days === 0) return '今天';
  if (days === 1) return '昨天';
  if (days > 1 && days < 7) return `周${'日一二三四五六'[date.getDay()]}`;
  return `${date.getMonth() + 1}月${date.getDate()}日`;
}

function isVideoItem(item: DynamicItem) {
  return Boolean(item.archive_bvid || item.archive_title) || item.kind === 'video';
}

function isForwardItem(item: DynamicItem) {
  return item.kind === 'forward' || Boolean(item.shared);
}

function isMediaItem(item: DynamicItem) {
  if (isVideoItem(item) || isForwardItem(item)) return false;
  return item.images.length > 0
    || Boolean(item.article_id || item.article_title || item.link_title)
    || item.kind === 'article';
}

function kindLabel(item: DynamicItem) {
  if (isForwardItem(item)) return '转发';
  if (isVideoItem(item)) return '视频';
  if (item.article_id > 0 || item.article_title) return '专栏';
  if (item.images.length > 0) return '图文';
  return '动态';
}

function externalUrlForArticle(item: DynamicItem) {
  if (item.article_id > 0) return `https://www.bilibili.com/read/cv${item.article_id}`;
  return item.link_url || '';
}

function openDynamic(item: DynamicItem) {
  if (!item.id_str) return;
  void window.o11a1?.shell?.open(`https://t.bilibili.com/${item.id_str}`);
}

function MediaRail({ images, onOpen, shared = false }: {
  images: string[];
  onOpen: (index: number) => void;
  shared?: boolean;
}) {
  const urls = images.filter(Boolean).slice(0, 9);
  if (!urls.length) return null;
  return (
    <div className={`dy-media count-${Math.min(urls.length, 3)}${shared ? ' shared' : ''}`}>
      {urls.map((image, index) => (
        <button
          type="button"
          className="dy-image"
          key={`${image}-${index}`}
          aria-label={`查看第 ${index + 1} 张图片`}
          onClick={() => onOpen(index)}
        >
          <img
            src={shared ? dynamicImage(image) : dynamicImage(image, urls.length === 1)}
            alt=""
            loading="lazy"
            referrerPolicy="no-referrer"
            draggable={false}
          />
        </button>
      ))}
    </div>
  );
}

function VideoTile({ item, compact = false }: { item: DynamicItem; compact?: boolean }) {
  const { launch, enqueue, toast } = useApp();
  if (!item.archive_bvid && !item.archive_title) return null;
  const open = (event: React.MouseEvent | React.KeyboardEvent) => {
    if (!item.archive_bvid) return;
    event.stopPropagation();
    launch({
      bvid: item.archive_bvid,
      title: item.archive_title,
      cover: item.archive_cover,
      owner: item.author_name,
    }, event.ctrlKey || event.metaKey).catch((reason) => toast(reason.message, true));
  };
  return (
    <div
      className={`dy-video${compact ? ' compact' : ''}`}
      role="button"
      tabIndex={0}
      onClick={open}
      onContextMenu={(event) => {
        event.preventDefault();
        if (!item.archive_bvid) return;
        scheduleCardRightClick(() => {
          void enqueue({
            bvid: item.archive_bvid,
            title: item.archive_title,
            cover: item.archive_cover,
            owner: item.author_name,
          });
        });
      }}
      onKeyDown={(event) => {
        if (event.key === 'Enter' || event.key === ' ') {
          event.preventDefault();
          open(event);
        }
      }}
    >
      <div className="dy-video-cover">
        <CoverImage src={item.archive_cover} alt="" />
        {item.archive_duration ? <span className="dy-duration">{item.archive_duration}</span> : null}
      </div>
      <div className="dy-video-copy">
        {item.archive_title ? <div className="dy-video-title">{item.archive_title}</div> : null}
        <div className="dy-video-meta">
          <span>视频</span>
          {item.archive_meta ? <span>{item.archive_meta}</span> : null}
        </div>
      </div>
    </div>
  );
}

function ArticleTile({ item }: { item: DynamicItem }) {
  const url = externalUrlForArticle(item);
  if (!item.article_title && !item.link_title) return null;
  return (
    <button
      type="button"
      className="dy-article"
      onClick={() => url && window.o11a1?.shell?.open(url)}
    >
      <span className="dy-article-cover">
        <CoverImage src={item.article_cover || item.link_cover} alt="" />
      </span>
      <span className="dy-article-copy">
        <span className="dy-article-tag">{item.article_title ? '专栏' : (item.link_label || '相关链接')}</span>
        <span className="dy-article-title">{item.article_title || item.link_title}</span>
        {item.article_summary ? <span className="dy-article-summary">{item.article_summary}</span> : null}
      </span>
    </button>
  );
}

function SharedCard({ item, onOpenImage }: {
  item: DynamicItem;
  onOpenImage: (images: string[], index: number) => void;
}) {
  return (
    <div className="dy-shared">
      <div className="dy-shared-head">
        <span className="dy-shared-avatar">
          <img src={cover(item.author_face)} alt="" referrerPolicy="no-referrer" />
        </span>
        <span className="dy-shared-author">{item.author_name}</span>
        <span className="dy-shared-tag">原动态</span>
      </div>
      {item.text ? <div className="dy-shared-text">{item.text}</div> : null}
      <MediaRail
        images={item.images}
        shared
        onOpen={(index) => onOpenImage(item.images, index)}
      />
      <VideoTile item={item} compact />
      <ArticleTile item={item} />
    </div>
  );
}

function DynamicPost({ item, index, onLike, onOpenImage, onAuthor }: {
  item: DynamicItem;
  index: number;
  onLike: (item: DynamicItem) => void;
  onOpenImage: (images: string[], index: number) => void;
  onAuthor: (mid: number) => void;
}) {
  return (
    <article className="dy-post" style={{ animationDelay: `${Math.min(index, 8) * 40}ms` }}>
      <header className="dy-head">
        <button
          type="button"
          className="dy-avatar"
          onClick={() => item.author_mid > 0 && onAuthor(item.author_mid)}
          aria-label={`查看 ${item.author_name} 的主页`}
        >
          <img src={cover(item.author_face)} alt="" referrerPolicy="no-referrer" />
        </button>
        <div className="dy-identity">
          <button
            type="button"
            className="dy-author"
            onClick={() => item.author_mid > 0 && onAuthor(item.author_mid)}
          >{item.author_name}</button>
          <div className="dy-meta">
            <span className="dy-kind">{kindLabel(item)}</span>
            <span className="dy-meta-dot" />
            <time className={`dy-time ${freshnessTone(item.pub_ts)}`}>{timeLabel(item)}</time>
          </div>
        </div>
      </header>

      <div className="dy-body">
        {item.text ? <div className="dy-text">{item.text}</div> : null}
        <MediaRail images={item.images} onOpen={(imageIndex) => onOpenImage(item.images, imageIndex)} />
        <VideoTile item={item} />
        <ArticleTile item={item} />
        {item.shared ? (
          <SharedCard item={item.shared} onOpenImage={onOpenImage} />
        ) : item.kind === 'forward' ? (
          <div className="dy-shared-empty">原动态已失效</div>
        ) : null}
      </div>

      <footer className="dy-foot">
        <button
          type="button"
          className={`dy-stat${item.liked ? ' liked' : ''}`}
          onClick={() => onLike(item)}
          aria-pressed={item.liked}
        >
          <IconThumb />
          <span>{formatCount(item.like_count)}</span>
        </button>
        <span className="dy-stat">
          <IconBubble />
          <span>{formatCount(item.comment_count)}</span>
        </span>
        <span className="dy-stat">
          <IconShare />
          <span>{formatCount(item.forward_count)}</span>
        </span>
        <span className="dy-foot-spacer" />
        <button
          type="button"
          className="dy-open"
          onClick={() => openDynamic(item)}
          title="在浏览器打开这条动态"
        >
          <IconLink size={12} />
          <span>查看原动态</span>
        </button>
      </footer>
    </article>
  );
}

function StateView({ title, detail, action, onAction }: {
  title: string;
  detail: string;
  action?: string;
  onAction?: () => void;
}) {
  return (
    <div className="dyn-state">
      <span className="dyn-state-icon" aria-hidden="true"><IconSpark size={24} /></span>
      <div className="dyn-state-title">{title}</div>
      <div className="dyn-state-detail">{detail}</div>
      {action && onAction ? <button type="button" className="dyn-state-action" onClick={onAction}>{action}</button> : null}
    </div>
  );
}

export default function Dynamic() {
  const { navigate, account, toast } = useApp();
  const [items, setItems] = useState<DynamicItem[]>([]);
  const [offset, setOffset] = useState('');
  const [hasMore, setHasMore] = useState(false);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');
  const [filter, setFilter] = useState<FilterKey>('all');
  const [viewer, setViewer] = useState<{ images: string[]; index: number } | null>(null);
  const loadingRef = useRef(false);
  const sentinelRef = useRef<HTMLDivElement>(null);

  const load = useCallback(async (reset: boolean, nextOffset: string) => {
    if (loadingRef.current) return;
    loadingRef.current = true;
    setLoading(true);
    setError('');
    try {
      const page = await call<DynamicPage>('dynamic.list', {
        offset: reset ? '' : nextOffset,
        type: 'all',
      });
      setItems((current) => reset ? page.items : [...current, ...page.items]);
      setOffset(page.offset);
      setHasMore(page.has_more);
    } catch (reason: any) {
      setError(reason?.message || String(reason));
    } finally {
      loadingRef.current = false;
      setLoading(false);
    }
  }, []);

  useEffect(() => { load(true, ''); }, [load]);

  useEffect(() => {
    const onRefresh = () => load(true, '');
    window.addEventListener('o11a1:refresh', onRefresh);
    return () => window.removeEventListener('o11a1:refresh', onRefresh);
  }, [load]);

  const counts = useMemo(() => ({
    all: items.length,
    video: items.filter(isVideoItem).length,
    media: items.filter(isMediaItem).length,
    forward: items.filter(isForwardItem).length,
  }), [items]);

  const visible = useMemo(() => {
    if (filter === 'video') return items.filter(isVideoItem);
    if (filter === 'media') return items.filter(isMediaItem);
    if (filter === 'forward') return items.filter(isForwardItem);
    return items;
  }, [filter, items]);

  const groups = useMemo(() => {
    const rows: Array<{ key: string; label: string; items: DynamicItem[] }> = [];
    for (const item of visible) {
      const key = dayKey(item.pub_ts);
      let group = rows[rows.length - 1];
      if (!group || group.key !== key) {
        group = { key, label: dayLabel(item.pub_ts), items: [] };
        rows.push(group);
      }
      group.items.push(item);
    }
    return rows;
  }, [visible]);

  const authorCount = useMemo(
    () => new Set(items.map((item) => item.author_mid || item.author_name)).size,
    [items],
  );

  const topAuthors = useMemo(() => {
    const map = new Map<string, { mid: number; name: string; face: string; count: number }>();
    for (const item of items) {
      const key = item.author_mid > 0 ? `m${item.author_mid}` : `n${item.author_name}`;
      const row = map.get(key);
      if (row) {
        row.count += 1;
      } else {
        map.set(key, {
          mid: item.author_mid,
          name: item.author_name,
          face: item.author_face,
          count: 1,
        });
      }
    }
    return [...map.values()]
      .sort((a, b) => b.count - a.count || a.name.localeCompare(b.name))
      .slice(0, 5);
  }, [items]);

  // A filtered view can be empty on the first loaded page. Keep infinite
  // loading for the normal feed, but require one deliberate click before
  // walking many pages that may not contain the selected type.
  const canAutoLoad = filter === 'all' || visible.length > 0;

  useEffect(() => {
    if (!hasMore || loading || !items.length || !canAutoLoad) return;
    const target = sentinelRef.current;
    if (!target) return;
    const observer = new IntersectionObserver((entries) => {
      if (entries.some((entry) => entry.isIntersecting)) load(false, offset);
    }, { rootMargin: '600px 0px' });
    observer.observe(target);
    return () => observer.disconnect();
  }, [canAutoLoad, filter, hasMore, items.length, loading, offset, load, visible.length]);

  const like = async (item: DynamicItem) => {
    try {
      const code = await call<number>('dynamic.like', { id: item.id_str, liked: !item.liked });
      if (code !== 0) throw new Error(`点赞失败（code=${code}）`);
      setItems((current) => current.map((row) => row.id_str === item.id_str
        ? { ...row, liked: !row.liked, like_count: row.like_count + (row.liked ? -1 : 1) }
        : row));
    } catch (reason: any) {
      toast(reason?.message || String(reason), true);
    }
  };

  const openImage = (images: string[], index: number) => {
    setViewer({ images: images.map(dynamicFull), index });
  };

  return (
    <div className="dynamic-page dy-page">
      <header className="dy-hero">
        <div className="dy-hero-copy">
          <div className="dy-eyebrow"><IconActivity size={12} /> 关注时间线</div>
          <h1 className="dy-title">动态</h1>
          <p className="dy-sub">关注的人最近在做什么。按天分组，视频、图文和转发一眼扫完。</p>
        </div>
        <div className="dy-hero-actions">
          <div className="dy-hero-stat"><strong>{items.length || '—'}</strong><span>已加载动态</span></div>
          <div className="dy-hero-stat"><strong>{authorCount || '—'}</strong><span>位 UP 主</span></div>
          <button
            type="button"
            className={`dy-refresh${loading ? ' loading' : ''}`}
            onClick={() => load(true, '')}
            disabled={loading}
          >
            <IconRefresh size={14} /> {loading ? '同步中' : '刷新'}
          </button>
        </div>
      </header>

      {account ? (
        <>
          <div className="dy-toolbar">
            <div className="dy-tabs" role="tablist" aria-label="动态筛选">
              {FILTERS.map((tab) => (
                <button
                  key={tab.key}
                  type="button"
                  role="tab"
                  aria-selected={filter === tab.key}
                  className={`dy-tab${filter === tab.key ? ' active' : ''}`}
                  onClick={() => setFilter(tab.key)}
                >
                  {tab.label}<span>{counts[tab.key]}</span>
                </button>
              ))}
            </div>
            <div className="dy-toolbar-meta">
              <span>已加载 {items.length} 条</span>
              <span className="dy-toolbar-dot" />
              <span>按时间倒序</span>
            </div>
          </div>

          {error && items.length ? (
            <div className="dy-inline-error">
              <span>{error}</span>
              <button type="button" onClick={() => load(true, '')}>重试</button>
            </div>
          ) : null}

          {loading && !items.length ? (
            <div className="dy-initial-loading">
              <span className="spinner" aria-hidden="true" />
              <span>正在同步关注动态…</span>
            </div>
          ) : error && !items.length ? (
            <StateView title="动态加载失败" detail={error} action="重试" onAction={() => load(true, '')} />
          ) : !items.length ? (
            <StateView
              title="还没有新动态"
              detail="关注 UP 主更新后，新视频和动态会按时间出现在这里。"
              action="刷新"
              onAction={() => load(true, '')}
            />
          ) : (
            <div className="dy-layout">
              <div className="dy-feed">
                {groups.map((group) => (
                  <section className="dy-day" key={group.key}>
                    <div className="dy-day-head">
                      <span className="dy-day-label">{group.label}</span>
                      <span className="dy-day-line" />
                      <span className="dy-day-count">{group.items.length} 条</span>
                    </div>
                    {group.items.map((item, index) => (
                      <DynamicPost
                        key={item.id_str}
                        item={item}
                        index={index}
                        onLike={like}
                        onOpenImage={openImage}
                        onAuthor={(mid) => navigate(`user/${mid}`)}
                      />
                    ))}
                  </section>
                ))}

                {!visible.length ? (
                  <div className="dy-filter-empty">
                    <div>当前已加载的动态里没有「{FILTERS.find((tab) => tab.key === filter)?.label}」内容。</div>
                    <div className="dy-filter-actions">
                      <button type="button" onClick={() => setFilter('all')}>查看全部</button>
                      {hasMore ? (
                        <button type="button" onClick={() => load(false, offset)} disabled={loading}>
                          {loading ? '加载中…' : '继续加载'}
                        </button>
                      ) : null}
                    </div>
                  </div>
                ) : null}

                {loading && items.length ? (
                  <div className="dy-loading-row"><span className="spinner" aria-hidden="true" /><span>正在加载更多…</span></div>
                ) : null}
                {hasMore ? (
                  <button
                    type="button"
                    className="dy-load-more"
                    onClick={() => load(false, offset)}
                    disabled={loading}
                  >
                    {loading ? '加载中…' : '加载更多动态'}
                  </button>
                ) : (
                  <div className="dy-end">已经到底了 · 共 {items.length} 条</div>
                )}
                <div ref={sentinelRef} className="dy-sentinel" aria-hidden="true" />
              </div>

              <aside className="dy-side" aria-label="动态概览">
                <section className="dy-side-block">
                  <div className="dy-side-kicker">本次加载</div>
                  <div className="dy-side-numbers">
                    <div><strong>{items.length}</strong><span>条动态</span></div>
                    <div><strong>{authorCount}</strong><span>位 UP 主</span></div>
                  </div>
                  <div className="dy-side-breakdown">
                    <span>视频 {counts.video}</span>
                    <span>图文 {counts.media}</span>
                    <span>转发 {counts.forward}</span>
                  </div>
                  {items[0] ? (
                    <div className="dy-side-latest">
                      <span>最近更新</span>
                      <time className={freshnessTone(items[0].pub_ts)}>{timeLabel(items[0])}</time>
                    </div>
                  ) : null}
                </section>

                {topAuthors.length ? (
                  <section className="dy-side-block">
                    <div className="dy-side-kicker">活跃 UP 主</div>
                    <div className="dy-side-authors">
                      {topAuthors.map((row) => (
                        <button
                          key={`${row.mid}-${row.name}`}
                          type="button"
                          className="dy-author-row"
                          onClick={() => row.mid > 0 && navigate(`user/${row.mid}`)}
                        >
                          <img src={cover(row.face)} alt="" referrerPolicy="no-referrer" />
                          <span className="dy-author-row-name">{row.name || '未知 UP 主'}</span>
                          <span className="dy-author-row-count">{row.count} 条</span>
                        </button>
                      ))}
                    </div>
                  </section>
                ) : null}

                <div className="dy-side-note">
                  <IconRefresh size={13} />
                  <span>滚动到底部会自动加载；也可以点「加载更多动态」。</span>
                </div>
              </aside>
            </div>
          )}
        </>
      ) : (
        <StateView
          title="登录后查看关注动态"
          detail="登录后同步关注 UP 主的新视频和动态。"
          action="去登录"
          onAction={() => navigate('member')}
        />
      )}

      {viewer ? (
        <ImageViewer
          images={viewer.images}
          initialIndex={viewer.index}
          onClose={() => setViewer(null)}
        />
      ) : null}
    </div>
  );
}
