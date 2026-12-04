import React, { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { call, cover, relativeTime } from '../api';
import { useApp } from '../context';
import type { DmMessage, DmPage, DmSession, MsgPage } from '../types';
import { Empty, ErrorBox, LoadingText, PageHead, Tabs } from '../components/Common';
import { ImageViewer } from '../components/ImageViewer';
import { IconBubble, IconLink, IconRefresh } from '../components/Icons';

const TABS = ['回复我的', '@我的', '收到的赞', '私信'];
const KINDS = ['reply', 'at', 'like', 'dm'];

function dmDisplayName(session: DmSession | null): string {
  return session?.name?.trim() || '未知用户';
}

function dmInitial(session: DmSession | null): string {
  const name = dmDisplayName(session).trim();
  return name ? name.slice(0, 1).toUpperCase() : '?';
}

function dmMessageText(message: DmMessage): string {
  if (message.msg_status === 1 || message.msg_status === 2) return '消息已撤回';
  if (message.msg_status === 50) return '[图片已失效]';
  if (message.text) return message.text;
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
  if (!ts) return '';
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

function dmWebUrl(talkerId?: number): string {
  return talkerId && talkerId > 0
    ? `https://message.bilibili.com/#/whisper/mid${talkerId}`
    : 'https://message.bilibili.com/';
}

export default function Messages() {
  const { account, navigate, toast } = useApp();
  const [tab, setTab] = useState(0);
  const [unread, setUnread] = useState<any>(null);
  const [items, setItems] = useState<any[]>([]);
  const [cursor, setCursor] = useState<any>(null);
  const [hasMore, setHasMore] = useState(false);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');
  const [sessions, setSessions] = useState<DmSession[]>([]);
  const [dmUnread, setDmUnread] = useState(0);
  const [dmRefreshing, setDmRefreshing] = useState(false);
  const [thread, setThread] = useState<DmSession | null>(null);
  const [threadMessages, setThreadMessages] = useState<DmMessage[]>([]);
  const [threadMore, setThreadMore] = useState(false);
  const [threadError, setThreadError] = useState('');
  const [minSeqno, setMinSeqno] = useState(0);
  const [viewer, setViewer] = useState<{ images: string[]; index: number } | null>(null);

  const chatRef = useRef<HTMLDivElement>(null);
  const scrollToBottomRef = useRef(false);
  const prependRef = useRef<{ height: number; top: number } | null>(null);
  const threadRequestRef = useRef(0);
  const autoDmRef = useRef(false);

  const applySessions = useCallback((rows: DmSession[]) => {
    setSessions(rows);
    setDmUnread(rows.reduce((sum, row) => sum + Math.max(0, row.unread), 0));
    setThread((current) => {
      if (!current) return current;
      return rows.find((row) => row.talker_id === current.talker_id) || current;
    });
  }, []);

  const loadUnread = useCallback(() => {
    call('messages.unread').then(setUnread).catch(() => {});
  }, []);

  const loadDmSessions = useCallback(async (silent = false) => {
    if (!account) return;
    if (!silent) setDmRefreshing(true);
    try {
      const rows = await call<DmSession[]>('messages.dm.sessions');
      applySessions(rows);
    } catch (reason: any) {
      if (!silent) toast(reason?.message || String(reason), true);
    } finally {
      if (!silent) setDmRefreshing(false);
    }
  }, [account, applySessions, toast]);

  const load = useCallback(async (nextTab: number, pageCursor: any = null, append = false) => {
    if (!account) return;
    setLoading(true);
    setError('');
    try {
      if (nextTab === 3) {
        const rows = await call<DmSession[]>('messages.dm.sessions');
        applySessions(rows);
      } else {
        const page = pageCursor
          ? await call<MsgPage>('messages.page', { kind: KINDS[nextTab], cursor: pageCursor })
          : await call<MsgPage>('messages.list', { kind: KINDS[nextTab] });
        setItems((current) => append ? [...current, ...page.items] : page.items);
        setCursor(page.cursor);
        setHasMore(!page.is_end);
      }
    } catch (reason: any) { setError(reason?.message || String(reason)); }
    finally { setLoading(false); }
  }, [account, applySessions]);

  useEffect(() => {
    loadUnread();
  }, [loadUnread]);

  // Preload the DM sessions on entering Messages so the private tab can carry
  // an unread count even before the user opens it. This is what makes a DM
  // visible when the page would otherwise land on an empty reply list.
  useEffect(() => {
    if (!account) return;
    let cancelled = false;
    call<DmSession[]>('messages.dm.sessions')
      .then((rows) => { if (!cancelled) applySessions(rows); })
      .catch(() => {});
    return () => { cancelled = true; };
  }, [account, applySessions]);

  // Keep the session list fresh while the Messages page is mounted. The
  // endpoint is cheap after the first pass because user cards are cached.
  useEffect(() => {
    if (!account) return;
    const timer = window.setInterval(() => {
      if (document.visibilityState === 'visible') void loadDmSessions(true);
    }, 45000);
    return () => window.clearInterval(timer);
  }, [account, loadDmSessions]);

  useEffect(() => {
    setItems([]);
    setThread(null);
    setThreadMessages([]);
    setThreadError('');
    setViewer(null);
    setCursor(null);
    setHasMore(false);
    load(tab);
  }, [tab, load]);

  // If there are unread DMs and no reply/@/like unread, open the private tab
  // directly instead of showing an empty "no new messages" list.
  useEffect(() => {
    if (autoDmRef.current || !account || !unread) return;
    if (tab !== 0) { autoDmRef.current = true; return; }
    const other = Math.max(0, Number(unread.reply) || 0)
      + Math.max(0, Number(unread.at) || 0)
      + Math.max(0, Number(unread.like) || 0);
    if (dmUnread > 0 && other === 0) {
      autoDmRef.current = true;
      setTab(3);
    }
  }, [account, dmUnread, tab, unread]);

  const openThread = async (session: DmSession) => {
    const token = ++threadRequestRef.current;
    prependRef.current = null;
    setViewer(null);
    setThread(session);
    setThreadMessages([]);
    setThreadMore(false);
    setThreadError('');
    setMinSeqno(0);
    setLoading(true);
    try {
      const page = await call<DmPage>('messages.dm.messages', { talker: session.talker_id });
      if (token !== threadRequestRef.current) return;
      scrollToBottomRef.current = true;
      setThreadMessages(page.messages);
      setThreadMore(page.has_more);
      setMinSeqno(page.min_seqno);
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
      void loadDmSessions(true);
      if (tab === 3 && thread) openThread(thread);
      else load(tab);
    };
    window.addEventListener('o11a1:refresh', onRefresh);
    return () => window.removeEventListener('o11a1:refresh', onRefresh);
    // openThread is intentionally omitted: it is recreated on every render.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [load, loadDmSessions, loadUnread, tab, thread]);

  if (!account) {
    return (
      <>
        <PageHead eyebrow="社区" title="消息" sub="回复 / @ / 收到的赞 / 私信" />
        <div className="empty"><strong>请先登录</strong><button className="btn primary" onClick={() => navigate('member')}>去登录</button></div>
      </>
    );
  }

  const threadImages = threadMessages
    .map((message) => dmMessageImage(message))
    .filter((url): url is string => Boolean(url));

  const tabLabels = TABS.map((label, index) => {
    if (index === 3) {
      return dmUnread > 0 ? `${label} ${dmUnread > 99 ? '99+' : dmUnread}` : label;
    }
    const count = unread && [unread.reply, unread.at, unread.like][index];
    return count ? `${label} ${count}` : label;
  });

  const openWebDm = () => {
    void window.o11a1?.shell?.open(dmWebUrl(thread?.talker_id));
  };

  const showLoading = loading && (tab === 3 ? !sessions.length : !items.length);

  return (
    <>
      <PageHead eyebrow="社区" title="消息" sub={unread ? `未读 ${unread.total}` : '回复 / @ / 收到的赞 / 私信'}>
        <Tabs
          tabs={tabLabels}
          active={tab}
          onChange={(next) => {
            if (next !== tab) setLoading(true);
            setTab(next);
          }}
        />
      </PageHead>

      {showLoading ? <LoadingText label={tab === 3 ? '正在加载私信' : '正在加载消息'} /> : error ? <ErrorBox error={error} onRetry={() => load(tab)} /> : null}

      {!error ? (tab === 3 ? (
        <div className="dmx-shell">
          <aside className="dmx-side">
            <div className="dmx-side-head">
              <div>
                <div className="dmx-side-title">私信</div>
                <div className="dmx-side-sub">
                  {sessions.length} 个会话{dmUnread > 0 ? ` · ${dmUnread > 99 ? '99+' : dmUnread} 条未读` : ''}
                </div>
              </div>
              <button
                type="button"
                className="dmx-icon-btn"
                onClick={() => void loadDmSessions(false)}
                disabled={dmRefreshing}
                title="刷新私信"
              >
                <IconRefresh size={15} className={dmRefreshing ? 'dmx-spin' : undefined} />
              </button>
            </div>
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
                <header className="dmx-chat-head">
                  <span className="dmx-chat-avatar">
                    {thread.face ? (
                      <img src={cover(thread.face)} alt="" referrerPolicy="no-referrer" />
                    ) : dmInitial(thread)}
                  </span>
                  <div className="dmx-chat-identity">
                    <span className="dmx-chat-name">{dmDisplayName(thread)}</span>
                    <span className="dmx-chat-meta">UID {thread.talker_id} · 私信</span>
                  </div>
                  <div className="dmx-chat-actions">
                    <button type="button" className="dmx-ghost-btn" onClick={() => { void openThread(thread); }} disabled={loading}>刷新</button>
                    <button type="button" className="dmx-ghost-btn primary" onClick={openWebDm}>
                      <IconLink size={12} /> 在 B 站回复
                    </button>
                  </div>
                </header>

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
                    return (
                      <React.Fragment key={message.seqno}>
                        {showDay && message.timestamp ? <div className="dmx-day">{dmDayLabel(message.timestamp)}</div> : null}
                        {recalled ? (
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
                  <input className="dmx-composer-input" readOnly placeholder="当前版本只读同步，发送请到 B 站" />
                  <button type="button" className="dmx-composer-send" onClick={openWebDm}>在 B 站回复</button>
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
        <div className={`msg-list${!items.length && !loading ? ' msg-list-empty' : ''}`}>
          {items.map((item: any) => (
            <div className="msg-row" key={item.id} onClick={() => item.title && window.o11a1.shell.open(item.title.startsWith('http') ? item.title : '')}>
              <img className="avatar" src={cover(item.avatar)} referrerPolicy="no-referrer" alt="" onError={(event) => { (event.target as HTMLImageElement).style.display = 'none'; }} />
              <div className="msg-main">
                <div className="msg-line1">
                  <span className="msg-name">{item.nickname}</span>
                  <span className="msg-time">{relativeTime(item.time)}</span>
                  {item.count > 1 ? <span className="msg-count">{item.count}</span> : null}
                </div>
                <div className="detail">{item.title || item.detail}</div>
              </div>
            </div>
          ))}
          {!items.length && !loading ? <Empty title="今天没有新消息" /> : null}
          {hasMore ? <div className="page-more"><button className="btn" onClick={() => load(tab, cursor, true)}>加载更多</button></div> : null}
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
