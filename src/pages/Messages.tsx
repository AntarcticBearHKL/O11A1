import React, { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { call, cover, relativeTime } from '../api';
import { useApp } from '../context';
import type { DmMessage, DmPage, DmSession, MsgItem, MsgPage } from '../types';
import { Empty, ErrorBox, PageHead, Tabs } from '../components/Common';
import { ImageViewer } from '../components/ImageViewer';
import { IconBubble, IconRefresh } from '../components/Icons';

type NoticeKind = 'reply' | 'at' | 'like';
type NoticeItem = MsgItem & { kind: NoticeKind };
type MsgCursor = MsgPage['cursor'];
type ReadMap = Record<string, number>;

function readMapKey(mid: number): string {
  return `o11a1:dm-read:${mid}`;
}

function loadReadMap(mid: number): ReadMap {
  try {
    const raw = window.localStorage.getItem(readMapKey(mid));
    const parsed = raw ? JSON.parse(raw) : null;
    return parsed && typeof parsed === 'object' ? parsed : {};
  } catch {
    return {};
  }
}

function saveReadMap(mid: number, map: ReadMap) {
  try {
    window.localStorage.setItem(readMapKey(mid), JSON.stringify(map));
  } catch {
    /* storage may be unavailable; the in-memory map still works */
  }
}

const NOTICE_KINDS: NoticeKind[] = ['reply', 'at', 'like'];
const NOTICE_LABELS: Record<NoticeKind, string> = {
  reply: '回复',
  at: '@我',
  like: '赞',
};

function dmDisplayName(session: DmSession | null): string {
  return session?.name?.trim() || '未知用户';
}

function dmInitial(session: DmSession | null): string {
  const name = dmDisplayName(session).trim();
  return name ? name.slice(0, 1).toUpperCase() : '?';
}

function dmReadableContent(raw: string): string {
  const text = raw.trim();
  if (!text.startsWith('[') && !text.startsWith('{')) return raw;
  try {
    const pick = (value: any): string => {
      if (Array.isArray(value)) {
        return value.map(pick).filter(Boolean).join('\n');
      }
      if (value && typeof value === 'object') {
        if (typeof value.text === 'string') return value.text;
        if (typeof value.content === 'string') return value.content;
        if (typeof value.title === 'string') return value.title;
      }
      return '';
    };
    const readable = pick(JSON.parse(text));
    if (readable) return readable;
  } catch {
    /* keep the original text */
  }
  return raw;
}

function dmMessageText(message: DmMessage): string {
  if (message.msg_status === 1 || message.msg_status === 2) return '消息已撤回';
  if (message.msg_status === 50) return '[图片已失效]';
  if (message.text) return dmReadableContent(message.text);
  if (message.msg_type === 2) return '[图片]';
  return `[消息类型 ${message.msg_type}]`;
}

function dmMessageImage(message: DmMessage): string {
  if (message.msg_status === 1 || message.msg_status === 2 || message.msg_status === 50) return '';
  return message.image || '';
}

function dmDayKey(ts: number): string {
  if (!ts) return 'unknown';
  const date = new Date(ts * 1000);
  return `${date.getFullYear()}-${date.getMonth() + 1}-${date.getDate()}`;
}

function dmDayLabel(ts: number): string {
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

function dmClock(ts: number): string {
  if (!ts) return '';
  const date = new Date(ts * 1000);
  return `${String(date.getHours()).padStart(2, '0')}:${String(date.getMinutes()).padStart(2, '0')}`;
}

export default function Messages() {
  const { account, navigate, toast } = useApp();
  const [tab, setTab] = useState(0);
  const [unread, setUnread] = useState<any>(null);
  const [notices, setNotices] = useState<NoticeItem[]>([]);
  const [noticeHasMore, setNoticeHasMore] = useState(false);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');
  const [sessions, setSessions] = useState<DmSession[]>([]);
  const [dmUnread, setDmUnread] = useState(0);
  const [thread, setThread] = useState<DmSession | null>(null);
  const [threadMessages, setThreadMessages] = useState<DmMessage[]>([]);
  const [threadMore, setThreadMore] = useState(false);
  const [threadError, setThreadError] = useState('');
  const [minSeqno, setMinSeqno] = useState(0);
  const [draft, setDraft] = useState('');
  const [sending, setSending] = useState(false);
  const [viewer, setViewer] = useState<{ images: string[]; index: number } | null>(null);

  const chatRef = useRef<HTMLDivElement>(null);
  const scrollToBottomRef = useRef(false);
  const prependRef = useRef<{ height: number; top: number } | null>(null);
  const threadRequestRef = useRef(0);
  const readMapRef = useRef<ReadMap>({});
  const noticeCursorRef = useRef<Record<NoticeKind, MsgCursor | null>>({
    reply: null,
    at: null,
    like: null,
  });
  const noticeEndedRef = useRef<Record<NoticeKind, boolean>>({
    reply: false,
    at: false,
    like: false,
  });

  const showLoading = loading && (tab === 0 ? !sessions.length : !notices.length);

  const applySessions = useCallback((rows: DmSession[]) => {
    const readMap = readMapRef.current;
    const adjusted = rows.map((row) => {
      const readAt = readMap[String(row.talker_id)] || 0;
      if (row.unread > 0 && readAt > 0 && (!row.at_time || row.at_time <= readAt)) {
        // The server keeps reporting the last unread count even after the
        // thread was opened. Once the session's newest message is at or before
        // our local read stamp, keep it read across tab switches and restarts.
        return { ...row, unread: 0 };
      }
      return row;
    });
    setSessions(adjusted);
    setDmUnread(adjusted.reduce((sum, row) => sum + Math.max(0, row.unread), 0));
    setThread((current) => {
      if (!current) return current;
      return adjusted.find((row) => row.talker_id === current.talker_id) || current;
    });
  }, []);

  const loadUnread = useCallback(() => {
    call('messages.unread').then(setUnread).catch(() => {});
  }, []);

  const loadDm = useCallback(async () => {
    const rows = await call<DmSession[]>('messages.dm.sessions');
    applySessions(rows);
  }, [applySessions]);

  const fetchNotices = useCallback(async (reset: boolean) => {
    const kinds = reset
      ? NOTICE_KINDS
      : NOTICE_KINDS.filter((kind) => !noticeEndedRef.current[kind]);
    if (!kinds.length) {
      setNoticeHasMore(false);
      return;
    }
    const results = await Promise.all(kinds.map(async (kind) => {
      const cursor = reset ? null : noticeCursorRef.current[kind];
      const page = cursor
        ? await call<MsgPage>('messages.page', { kind, cursor })
        : await call<MsgPage>('messages.list', { kind });
      return { kind, page };
    }));
    setNotices((current) => {
      const base = reset ? [] : current;
      const map = new Map(base.map((item) => [`${item.kind}-${item.id}`, item]));
      for (const { kind, page } of results) {
        for (const item of page.items) {
          map.set(`${kind}-${item.id}`, { ...item, kind });
        }
      }
      return [...map.values()].sort((a, b) => b.time - a.time);
    });
    for (const { kind, page } of results) {
      noticeCursorRef.current[kind] = page.is_end ? null : page.cursor;
      noticeEndedRef.current[kind] = page.is_end || !page.cursor?.id;
    }
    setNoticeHasMore(NOTICE_KINDS.some((kind) => !noticeEndedRef.current[kind]));
  }, []);

  const load = useCallback(async (nextTab: number) => {
    if (!account) return;
    setLoading(true);
    setError('');
    try {
      if (nextTab === 0) {
        await loadDm();
      } else {
        await fetchNotices(true);
      }
    } catch (reason: any) {
      setError(reason?.message || String(reason));
    } finally {
      setLoading(false);
    }
  }, [account, fetchNotices, loadDm]);

  useEffect(() => {
    loadUnread();
  }, [account?.mid, loadUnread]);

  useEffect(() => {
    readMapRef.current = account ? loadReadMap(account.mid) : {};
  }, [account?.mid]);

  // A light session sync keeps the private tab's unread count alive while the
  // page is open, without polling the full conversation.
  useEffect(() => {
    if (!account) return;
    const timer = window.setInterval(() => {
      if (document.visibilityState === 'visible') {
        void call<DmSession[]>('messages.dm.sessions').then(applySessions).catch(() => {});
      }
    }, 45000);
    return () => window.clearInterval(timer);
  }, [account, applySessions]);

  useEffect(() => {
    setThread(null);
    setThreadMessages([]);
    setThreadMore(false);
    setThreadError('');
    setViewer(null);
    setDraft('');
    setMinSeqno(0);
    void load(tab);
  }, [tab, load]);

  const openThread = async (session: DmSession) => {
    const token = ++threadRequestRef.current;
    prependRef.current = null;
    setViewer(null);
    setThread(session);
    setThreadMessages([]);
    setThreadMore(false);
    setThreadError('');
    setMinSeqno(0);
    setDraft('');
    setLoading(true);
    try {
      const page = await call<DmPage>('messages.dm.messages', { talker: session.talker_id });
      if (token !== threadRequestRef.current) return;
      scrollToBottomRef.current = true;
      setThreadMessages(page.messages);
      setThreadMore(page.has_more);
      setMinSeqno(page.min_seqno);
      const latest = page.messages.reduce((max, message) => Math.max(max, message.timestamp), 0);
      const readAt = Math.max(latest, Number(session.at_time) || 0);
      if (account && readAt > 0) {
        readMapRef.current[String(session.talker_id)] = Math.max(
          readAt,
          readMapRef.current[String(session.talker_id)] || 0,
        );
        saveReadMap(account.mid, readMapRef.current);
      }
      if (session.unread > 0) {
        setDmUnread((current) => Math.max(0, current - session.unread));
        setSessions((current) => current.map((row) => row.talker_id === session.talker_id
          ? { ...row, unread: 0 }
          : row));
      }
    } catch (reason: any) {
      if (token !== threadRequestRef.current) return;
      setThreadError(reason?.message || String(reason));
      toast(reason.message, true);
    } finally {
      if (token === threadRequestRef.current) setLoading(false);
    }
  };

  const loadEarlier = async () => {
    if (!thread || !minSeqno) return;
    const node = chatRef.current;
    if (node) prependRef.current = { height: node.scrollHeight, top: node.scrollTop };
    try {
      const page = await call<DmPage>('messages.dm.more', { talker: thread.talker_id, seqno: minSeqno });
      setThreadMessages((current) => [...page.messages, ...current]);
      setThreadMore(page.has_more);
      setMinSeqno(page.min_seqno);
    } catch (reason: any) {
      prependRef.current = null;
      toast(reason.message, true);
    }
  };

  useLayoutEffect(() => {
    const node = chatRef.current;
    if (!node) return;
    if (prependRef.current) {
      const { height, top } = prependRef.current;
      prependRef.current = null;
      node.scrollTop = top + (node.scrollHeight - height);
      return;
    }
    if (scrollToBottomRef.current) {
      scrollToBottomRef.current = false;
      node.scrollTop = node.scrollHeight;
    }
  }, [threadMessages]);

  useEffect(() => {
    const onRefresh = () => {
      loadUnread();
      if (tab === 0) {
        void load(0);
        if (thread) void openThread(thread);
      } else {
        void load(1);
      }
    };
    window.addEventListener('o11a1:refresh', onRefresh);
    return () => window.removeEventListener('o11a1:refresh', onRefresh);
    // openThread is intentionally omitted: it is recreated on every render.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [load, loadUnread, tab, thread]);

  const loadMoreNotices = async () => {
    if (loading || !noticeHasMore) return;
    setLoading(true);
    try {
      await fetchNotices(false);
    } catch (reason: any) {
      toast(reason?.message || String(reason), true);
    } finally {
      setLoading(false);
    }
  };

  if (!account) {
    return (
      <>
        <PageHead eyebrow="社区" title="消息" sub="私信 / 通知" />
        <div className="empty"><strong>请先登录</strong><button className="btn primary" onClick={() => navigate('member')}>去登录</button></div>
      </>
    );
  }

  // The boot screen owns the whole content area: no tabs, no shell, no empty
  // states, just the loading line until the first screen has data.
  if (showLoading) {
    return <div className="messages-boot">{tab === 0 ? '正在加载消息' : '正在加载通知'}</div>;
  }

  const threadImages = threadMessages
    .map((message) => dmMessageImage(message))
    .filter((url): url is string => Boolean(url));

  const noticeUnread = unread
    ? Math.max(0, Number(unread.reply) || 0)
      + Math.max(0, Number(unread.at) || 0)
      + Math.max(0, Number(unread.like) || 0)
    : 0;
  const tabLabels = [
    dmUnread > 0 ? `私信 ${dmUnread > 99 ? '99+' : dmUnread}` : '私信',
    noticeUnread > 0 ? `通知 ${noticeUnread > 99 ? '99+' : noticeUnread}` : '通知',
  ];

  const refreshActive = () => {
    loadUnread();
    if (tab === 0) {
      void load(0);
      if (thread) void openThread(thread);
    } else {
      void load(1);
    }
  };

  const sendMessage = async () => {
    const text = draft.trim();
    if (!account || !thread || !text || sending) return;
    const talker = thread.talker_id;
    const tempSeqno = -Date.now();
    const temp: DmMessage = {
      sender_uid: account.mid,
      text,
      timestamp: Math.floor(Date.now() / 1000),
      seqno: tempSeqno,
      msg_type: 1,
      msg_status: 0,
      image: '',
    };
    setDraft('');
    setSending(true);
    setThreadMessages((current) => [...current, temp]);
    scrollToBottomRef.current = true;
    try {
      await call('messages.dm.send', { talker, text });
      if (account) {
        readMapRef.current[String(talker)] = Math.max(
          temp.timestamp,
          readMapRef.current[String(talker)] || 0,
        );
        saveReadMap(account.mid, readMapRef.current);
      }
      setSessions((current) => current.map((row) => row.talker_id === talker
        ? { ...row, preview: text, at_time: temp.timestamp, unread: 0 }
        : row));
    } catch (reason: any) {
      setThreadMessages((current) => current.filter((message) => message.seqno !== tempSeqno));
      setDraft(text);
      toast(reason?.message || String(reason), true);
    } finally {
      setSending(false);
    }
  };

  const noticeGroups: Array<{ key: string; label: string; items: NoticeItem[] }> = [];
  const noticeCounts: Record<NoticeKind, number> = { reply: 0, at: 0, like: 0 };
  for (const item of notices) {
    noticeCounts[item.kind] += 1;
    const key = dmDayKey(item.time);
    let group = noticeGroups[noticeGroups.length - 1];
    if (!group || group.key !== key) {
      group = { key, label: dmDayLabel(item.time), items: [] };
      noticeGroups.push(group);
    }
    group.items.push(item);
  }

  return (
    <>
      <PageHead eyebrow="社区" title="消息" sub="私信 / 通知">
        <Tabs
          tabs={tabLabels}
          active={tab}
          onChange={(next) => {
            if (next !== tab) setLoading(true);
            setTab(next);
          }}
        />
        <button
          type="button"
          className="dmx-tab-refresh"
          onClick={refreshActive}
          disabled={loading}
          title={tab === 0 ? '刷新私信' : '刷新通知'}
        >
          <IconRefresh size={14} className={loading ? 'dmx-spin' : undefined} />
        </button>
      </PageHead>

      {error ? <ErrorBox error={error} onRetry={() => load(tab)} /> : null}

      {!error ? (tab === 0 ? (
        <div className="dmx-shell">
          <aside className="dmx-side">
            <div className="dmx-sessions">
              {sessions.map((session) => {
                const active = thread?.talker_id === session.talker_id;
                return (
                  <button
                    type="button"
                    className={`dmx-session${active ? ' active' : ''}`}
                    key={session.talker_id}
                    onClick={() => { void openThread(session); }}
                  >
                    <span className="dmx-session-avatar">
                      {session.face ? (
                        <img src={cover(session.face)} alt="" referrerPolicy="no-referrer" />
                      ) : dmInitial(session)}
                    </span>
                    <span className="dmx-session-main">
                      <span className="dmx-session-line">
                        <span className="dmx-session-name">{dmDisplayName(session)}</span>
                        <span className="dmx-session-time">{session.at_time ? relativeTime(session.at_time) : ''}</span>
                      </span>
                      <span className="dmx-session-preview-line">
                        <span className="dmx-session-preview">{session.preview || '暂无消息'}</span>
                        {session.unread ? (
                          <span className="dmx-session-unread">{session.unread > 99 ? '99+' : session.unread}</span>
                        ) : null}
                      </span>
                    </span>
                  </button>
                );
              })}
              {!sessions.length && !loading ? <div className="dmx-empty">还没有私信会话</div> : null}
            </div>
          </aside>

          <section className="dmx-chat">
            {thread ? (
              <>
                <div className="dmx-thread" ref={chatRef}>
                  {threadMore ? <button type="button" className="dmx-load-earlier" onClick={loadEarlier}>加载更早的消息</button> : null}
                  {threadError ? <div className="dmx-system">{threadError}</div> : null}
                  {!threadError && loading && !threadMessages.length ? <div className="dmx-thread-empty">正在加载…</div> : null}
                  {!threadError ? threadMessages.map((message, index) => {
                    const mine = message.sender_uid === account.mid;
                    const previous = index > 0 ? threadMessages[index - 1] : null;
                    const next = index + 1 < threadMessages.length ? threadMessages[index + 1] : null;
                    const firstOfGroup = !previous
                      || previous.sender_uid !== message.sender_uid
                      || message.timestamp - previous.timestamp > 300;
                    const lastOfGroup = !next
                      || next.sender_uid !== message.sender_uid
                      || next.timestamp - message.timestamp > 300;
                    const showDay = index === 0 || dmDayKey(previous?.timestamp || 0) !== dmDayKey(message.timestamp);
                    const image = dmMessageImage(message);
                    const imageIndex = image
                      ? threadMessages.slice(0, index).filter((row) => dmMessageImage(row)).length
                      : -1;
                    const recalled = message.msg_status === 1 || message.msg_status === 2;
                    const system = message.msg_type === 18;
                    return (
                      <React.Fragment key={message.seqno}>
                        {showDay && message.timestamp ? <div className="dmx-day">{dmDayLabel(message.timestamp)}</div> : null}
                        {recalled || system ? (
                          <div className="dmx-system">{dmMessageText(message)}</div>
                        ) : (
                          <div className={`dmx-line ${mine ? 'mine' : 'theirs'}${firstOfGroup ? ' first' : ''}`}>
                            <div className="dmx-bubble">
                              {!mine && firstOfGroup ? <div className="dmx-who">{dmDisplayName(thread)}</div> : null}
                              {image ? (
                                <button
                                  type="button"
                                  className="dmx-image"
                                  onClick={() => setViewer({ images: threadImages, index: imageIndex })}
                                  aria-label="查看图片"
                                >
                                  <img src={image} alt="" loading="lazy" referrerPolicy="no-referrer" draggable={false} />
                                </button>
                              ) : (
                                <div className="dmx-text">{dmMessageText(message)}</div>
                              )}
                              {lastOfGroup ? <div className="dmx-time">{dmClock(message.timestamp)}</div> : null}
                            </div>
                          </div>
                        )}
                      </React.Fragment>
                    );
                  }) : null}
                  {!threadError && !loading && !threadMessages.length ? <div className="dmx-thread-empty">这个会话还没有消息</div> : null}
                </div>

                <footer className="dmx-composer">
                  <input
                    className="dmx-composer-input"
                    value={draft}
                    onChange={(event) => setDraft(event.target.value)}
                    onKeyDown={(event) => {
                      if (event.key === 'Enter' && !event.nativeEvent.isComposing) {
                        event.preventDefault();
                        void sendMessage();
                      }
                    }}
                    placeholder="输入私信…"
                    maxLength={500}
                  />
                  <button
                    type="button"
                    className="dmx-composer-send"
                    onClick={() => { void sendMessage(); }}
                    disabled={!draft.trim() || sending}
                  >
                    {sending ? '发送中…' : '发送'}
                  </button>
                </footer>
              </>
            ) : (
              <div className="dmx-chat-empty">
                <span className="dmx-empty-icon"><IconBubble size={24} /></span>
                <div className="dmx-empty-title">选择一个会话</div>
                <div className="dmx-empty-detail">
                  左侧列出最近的私信会话。未读消息会显示在「私信」标签上，并每 45 秒在后台同步一次。
                </div>
              </div>
            )}
          </section>
        </div>
      ) : (
        <div className="notice-page">
          <div className="notice-summary">
            <div className="notice-summary-title">全部通知</div>
            <div className="notice-summary-counts">
              <span>回复 <strong>{noticeCounts.reply}</strong></span>
              <span>@我 <strong>{noticeCounts.at}</strong></span>
              <span>赞 <strong>{noticeCounts.like}</strong></span>
            </div>
          </div>
          {notices.length ? (
            <div className="notice-list">
              {noticeGroups.map((group) => (
                <section className="notice-day" key={group.key}>
                  <div className="notice-day-head">{group.label}</div>
                  {group.items.map((item) => {
                    const title = item.title?.trim() || '';
                    const detail = item.detail?.trim() || '';
                    return (
                      <div className={`notice-row ${item.kind}`} key={`${item.kind}-${item.id}`}>
                        <span className="notice-avatar">
                          {item.avatar ? (
                            <img src={cover(item.avatar)} alt="" referrerPolicy="no-referrer" />
                          ) : (item.nickname || '?').trim().slice(0, 1).toUpperCase()}
                        </span>
                        <div className="notice-main">
                          <div className="notice-line">
                            <span className="notice-name">{item.nickname || 'Bilibili'}</span>
                            <span className={`notice-kind ${item.kind}`}>{NOTICE_LABELS[item.kind]}</span>
                            <span className="notice-time">{item.time ? dmClock(item.time) : ''}</span>
                          </div>
                          {title ? <div className="notice-title">{title}</div> : null}
                          {detail && detail !== title ? <div className="notice-detail">{detail}</div> : null}
                          {item.count > 1 ? <div className="notice-count">共 {item.count} 条</div> : null}
                        </div>
                      </div>
                    );
                  })}
                </section>
              ))}
              {noticeHasMore ? (
                <div className="notice-more">
                  <button type="button" className="btn" onClick={() => { void loadMoreNotices(); }} disabled={loading}>
                    {loading ? '加载中…' : '加载更多通知'}
                  </button>
                </div>
              ) : (
                <div className="notice-end">没有更多通知了</div>
              )}
            </div>
          ) : (
            <Empty title="还没有通知" hint="回复、@ 和赞会合并显示在这里" />
          )}
        </div>
      )) : null}

      {viewer ? (
        <ImageViewer
          images={viewer.images}
          initialIndex={viewer.index}
          onClose={() => setViewer(null)}
        />
      ) : null}
    </>
  );
}
