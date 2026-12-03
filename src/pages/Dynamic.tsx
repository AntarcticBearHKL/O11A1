import React, { useCallback, useEffect, useRef, useState } from 'react';
import { call, cover, formatCount, relativeTime } from '../api';
import { CoverImage } from '../components/CoverImage';
import { ImageViewer } from '../components/ImageViewer';
import { IconBubble, IconSpark, IconThumb } from '../components/Icons';
import { useApp } from '../context';
import type { DynamicItem, DynamicPage } from '../types';
import { scheduleCardRightClick } from '../rightClickGuard';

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

function externalUrlForArticle(item: DynamicItem) {
  if (item.article_id > 0) return `https://www.bilibili.com/read/cv${item.article_id}`;
  return item.link_url || '';
}

function MediaRail({ images, onOpen, shared = false }: {
  images: string[];
  onOpen: (index: number) => void;
  shared?: boolean;
}) {
  const urls = images.filter(Boolean).slice(0, 9);
  if (!urls.length) return null;
  return (
    <div className={`dyn-media${shared ? ' shared' : ''}${urls.length === 1 ? ' single' : ''}`}>
      {urls.map((image, index) => (
        <button
          type="button"
          className="dyn-image"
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

function SharedCard({ item, onOpenImage }: {
  item: DynamicItem;
  onOpenImage: (images: string[], index: number) => void;
}) {
  const { launch, enqueue, toast } = useApp();
  const articleUrl = externalUrlForArticle(item);
  const openVideo = (event: React.MouseEvent) => {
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
    <div className="dyn-shared">
      <div className="dyn-shared-head">
        <span className="dyn-shared-avatar">
          <img src={cover(item.author_face)} alt="" referrerPolicy="no-referrer" />
        </span>
        <span className="dyn-shared-author">{item.author_name}</span>
        <span className="dyn-shared-tag">原动态</span>
      </div>
      {item.text ? <div className="dyn-shared-text">{item.text}</div> : null}
      <MediaRail
        images={item.images}
        shared
        onOpen={(index) => onOpenImage(item.images, index)}
      />
      {item.archive_bvid || item.archive_title ? (
        <div
          className="dyn-video"
          role="button"
          tabIndex={0}
          onClick={openVideo}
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
              openVideo(event as any);
            }
          }}
        >
          <div className="dyn-video-cover">
            <CoverImage src={item.archive_cover} alt="" />
            {item.archive_duration ? <span className="dyn-duration">{item.archive_duration}</span> : null}
          </div>
          {item.archive_title ? <div className="dyn-video-title">{item.archive_title}</div> : null}
        </div>
      ) : null}
      {item.article_title || item.link_title ? (
        <button
          type="button"
          className="dyn-article"
          onClick={() => articleUrl && window.o11a1?.shell?.open(articleUrl)}
        >
          <span className="dyn-article-cover">
            <CoverImage src={item.article_cover || item.link_cover} alt="" />
          </span>
          <span className="dyn-article-copy">
            <span className="dyn-article-tag">{item.article_title ? '专栏' : (item.link_label || '相关动态')}</span>
            <span className="dyn-article-title">{item.article_title || item.link_title}</span>
          </span>
        </button>
      ) : null}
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
  const { launch, enqueue, toast } = useApp();
  const hasVideo = Boolean(item.archive_bvid || item.archive_title);
  const hasArticle = Boolean(item.article_id || item.article_title);
  const hasLink = Boolean(item.link_title);
  const articleUrl = externalUrlForArticle(item);

  const openVideo = (event: React.MouseEvent) => {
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
    <article className="dyn-post" style={{ animationDelay: `${Math.min(index, 10) * 45}ms` }}>
      <div className="dyn-head">
        <button
          type="button"
          className="dyn-avatar"
          onClick={() => item.author_mid > 0 && onAuthor(item.author_mid)}
          aria-label={`查看 ${item.author_name} 的主页`}
        >
          <img src={cover(item.author_face)} alt="" referrerPolicy="no-referrer" />
        </button>
        <button
          type="button"
          className="dyn-author"
          onClick={() => item.author_mid > 0 && onAuthor(item.author_mid)}
        >{item.author_name}</button>
        <time className={`dyn-time ${freshnessTone(item.pub_ts)}`}>{timeLabel(item)}</time>
      </div>

      {item.text ? <div className="dyn-text">{item.text}</div> : null}

      <MediaRail images={item.images} onOpen={(imageIndex) => onOpenImage(item.images, imageIndex)} />

      {hasVideo ? (
        <div
          className="dyn-video"
          role="button"
          tabIndex={0}
          onClick={openVideo}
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
              openVideo(event as any);
            }
          }}
        >
          <div className="dyn-video-cover">
            <CoverImage src={item.archive_cover} alt="" />
            {item.archive_duration ? <span className="dyn-duration">{item.archive_duration}</span> : null}
          </div>
          {item.archive_title ? <div className="dyn-video-title">{item.archive_title}</div> : null}
        </div>
      ) : null}

      {hasArticle || hasLink ? (
        <button
          type="button"
          className="dyn-article"
          onClick={() => articleUrl && window.o11a1?.shell?.open(articleUrl)}
        >
          <span className="dyn-article-cover">
            <CoverImage src={item.article_cover || item.link_cover} alt="" />
          </span>
          <span className="dyn-article-copy">
            <span className="dyn-article-tag">{hasArticle ? '专栏' : (item.link_label || '相关动态')}</span>
            <span className="dyn-article-title">{item.article_title || item.link_title}</span>
          </span>
        </button>
      ) : null}

      {item.shared ? (
        <SharedCard item={item.shared} onOpenImage={onOpenImage} />
      ) : item.kind === 'forward' ? (
        <div className="dyn-shared dyn-shared-empty">原动态已失效</div>
      ) : null}

      <div className="dyn-foot">
        <button
          type="button"
          className={`dyn-stat${item.liked ? ' liked' : ''}`}
          onClick={() => onLike(item)}
          aria-pressed={item.liked}
        >
          <IconThumb />
          <span>{formatCount(item.like_count)}</span>
        </button>
        <span className="dyn-stat">
          <IconBubble />
          <span>{formatCount(item.comment_count)}</span>
        </span>
      </div>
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

  useEffect(() => {
    if (!hasMore || loading || !items.length) return;
    const target = sentinelRef.current;
    if (!target) return;
    const observer = new IntersectionObserver((entries) => {
      if (entries.some((entry) => entry.isIntersecting)) load(false, offset);
    }, { rootMargin: '500px 0px' });
    observer.observe(target);
    return () => observer.disconnect();
  }, [hasMore, loading, offset, items.length, load]);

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
    <div className="dynamic-page">
      {loading && !items.length ? (
        <div className="dyn-loading">
          <span className="spinner" aria-hidden="true" />
          <span>正在同步关注动态…</span>
        </div>
      ) : null}

      {!loading && !items.length && (error || !account) ? (
        <StateView
          title={error ? '动态加载失败' : '登录后查看关注动态'}
          detail={error || '登录后同步关注 UP 主的新视频和动态。'}
          action={error ? '重试' : undefined}
          onAction={error ? () => load(true, '') : undefined}
        />
      ) : null}

      {!loading && !items.length && !error && account ? (
        <StateView
          title="还没有新动态"
          detail="关注 UP 主更新后，新视频和动态会按时间出现在这里。"
          action="刷新"
          onAction={() => load(true, '')}
        />
      ) : null}

      {items.length ? (
        <div className="dynamic-timeline">
          {items.map((item, index) => (
            <DynamicPost
              key={item.id_str}
              item={item}
              index={index}
              onLike={like}
              onOpenImage={openImage}
              onAuthor={(mid) => navigate(`user/${mid}`)}
            />
          ))}
          {loading ? <div className="dyn-footer"><span className="spinner" /></div> : null}
          <div ref={sentinelRef} className="dyn-sentinel" aria-hidden="true" />
        </div>
      ) : null}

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
