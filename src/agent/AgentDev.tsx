import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { call, formatCount } from '../api';
import { AgentTrace } from '../components/AgentTrace';
import { IconClose, IconList, IconMax, IconMin, IconRestore } from '../components/Icons';
import { WindowResizeGrip } from '../components/WindowResizeGrip';
import { useToast } from '../hooks';
import { createDemoState } from './demo';
import type { FishAgent, FishChatList, FishChatMeta, FishState } from '../types';

const TOOL_ORDER_KEY = 'o11a1:agent-tool-order:v1';

function applyTheme(settings: any) {
  const dark = settings?.theme === 2;
  document.documentElement.dataset.theme = dark ? 'dark' : 'light';
  const alpha = Math.max(0.58, 0.62 + (1 - Number(settings?.glass_transparency || 0) / 100) * 0.36);
  const rgb = dark ? '38, 40, 46' : '255, 252, 246';
  document.documentElement.style.setProperty('--card', `rgba(${rgb}, ${alpha})`);
  document.documentElement.style.setProperty('--glass-blur', `${Math.max(0, Number(settings?.glass_blur || 0)) * 0.18}px`);
  document.documentElement.style.setProperty('--wallpaper-blur', `${Math.max(0, Number(settings?.backdrop_blur || 0))}px`);
}

function stateLabel(value: any): string {
  if (typeof value === 'string') return value;
  if (value && typeof value === 'object') return Object.keys(value)[0] || '';
  return '';
}

function stateError(value: any): string {
  if (!value || typeof value !== 'object') return '';
  return String(value.Error || '');
}

function SendIcon() {
  return (
    <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2.2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
      <path d="M12 19V5" />
      <path d="M6 11l6-6 6 6" />
    </svg>
  );
}

function PlusIcon() {
  return (
    <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" aria-hidden="true">
      <path d="M12 5v14" />
      <path d="M5 12h14" />
    </svg>
  );
}

function StopIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
      <rect x="6" y="6" width="12" height="12" rx="2" />
    </svg>
  );
}

function HistoryIcon() {
  return (
    <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
      <path d="M3 12a9 9 0 1 0 3-6.7L3 8" />
      <path d="M3 3v5h5" />
      <path d="M12 7v5l3 2" />
    </svg>
  );
}

function chatTime(ts: number): string {
  if (!ts) return '';
  const date = new Date(ts * 1000);
  const now = new Date();
  const sameDay = date.toDateString() === now.toDateString();
  return sameDay
    ? date.toLocaleTimeString('zh-CN', { hour: '2-digit', minute: '2-digit' })
    : date.toLocaleDateString('zh-CN', { month: 'numeric', day: 'numeric' });
}

/// The standalone Agent entry. `?tools=1` opens the tool catalogue in its own
/// window; everything else is the conversation column.
export default function AgentDev() {
  const toolsMode = new URLSearchParams(window.location.search).has('tools');
  return toolsMode ? <AgentTools /> : <AgentChat />;
}

/// Standalone Agent view used by `agent.html` and the `O11A1 Agent` shortcut.
///
/// The window is intentionally a single flat conversation column: no page
/// chrome, no helper copy, no empty-state instructions. The titlebar drag is
/// forwarded to the main process instead of using a native app region, which
/// is what previously swallowed the window buttons.
function AgentChat() {
  const { toast, show } = useToast();
  const demoMode = new URLSearchParams(window.location.search).has('demo');
  const demoRef = useRef<FishState | null>(null);
  if (demoMode && !demoRef.current) demoRef.current = createDemoState();
  const [state, setState] = useState<FishState | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');
  const [maximized, setMaximized] = useState(false);
  const [chatText, setChatText] = useState('');
  const [sending, setSending] = useState(false);
  const [menuOpen, setMenuOpen] = useState(false);
  const [info, setInfo] = useState<any>(null);
  const [chats, setChats] = useState<FishChatMeta[]>([]);
  const [currentChatId, setCurrentChatId] = useState('');
  const [chatsOpen, setChatsOpen] = useState(false);
  const [switchingChat, setSwitchingChat] = useState(false);
  const autoSelected = useRef(false);
  const themeApplied = useRef(false);
  const inputRef = useRef<HTMLTextAreaElement>(null);

  const load = useCallback(async (quiet = false) => {
    if (demoMode) {
      setState(demoRef.current);
      setLoading(false);
      setError('');
      applyTheme(null);
      return;
    }
    if (!quiet) setLoading(true);
    try {
      setState(await call<FishState>('fish.state'));
      setError('');
      if (!themeApplied.current) {
        themeApplied.current = true;
        call<any>('settings.get')
          .then(applyTheme)
          .catch(() => { themeApplied.current = false; });
      }
    } catch (reason: any) {
      if (!quiet) setError(reason?.message || String(reason));
    } finally {
      if (!quiet) setLoading(false);
    }
  }, []);

  const loadInfo = useCallback(async () => {
    if (demoMode) return;
    try {
      setInfo(await call('fish.agent.info'));
    } catch {
      /* engine may still be booting; the next load retries */
    }
  }, [demoMode]);

  const loadChats = useCallback(async () => {
    if (demoMode) return;
    try {
      const data = await call<FishChatList>('fish.agent.chats');
      const items = Array.isArray(data?.items) ? data.items : [];
      setChats(items);
      setCurrentChatId(String(data?.current || ''));
      if (!data?.current && items.length > 0 && !autoSelected.current) {
        autoSelected.current = true;
        await call('fish.agent.chat.select', { id: items[0].id });
        await load(true);
        setCurrentChatId(items[0].id);
      }
    } catch {
      /* engine may still be booting; the next load retries */
    }
  }, [demoMode, load]);

  useEffect(() => {
    let alive = true;
    const sync = () => {
      window.o11a1?.window
        ?.isMaximized?.()
        .then((value: boolean) => {
          if (alive) setMaximized(!!value);
        })
        .catch(() => {});
    };
    sync();
    window.addEventListener('resize', sync);
    return () => {
      alive = false;
      window.removeEventListener('resize', sync);
    };
  }, []);

  // The Agent shortcut can be the first thing that starts the app. The engine
  // is spawned in parallel, so wait for its socket instead of flashing the
  // connection error for the first second.
  useEffect(() => {
    if (demoMode) {
      load();
      return;
    }
    let alive = true;
    let timer = 0;
    const boot = async () => {
      if (!alive) return;
      try {
        const status = await window.o11a1?.engineStatus?.();
        if (!alive) return;
        if (status && !status.ready) {
          timer = window.setTimeout(boot, 400);
          return;
        }
      } catch {
        /* No preload bridge (plain browser preview); fall through to load. */
      }
      if (alive) {
        load();
        loadInfo();
        loadChats();
      }
    };
    boot();
    return () => {
      alive = false;
      window.clearTimeout(timer);
    };
  }, [demoMode, load, loadChats, loadInfo]);

  useEffect(() => {
    const running = state?.snapshot?.state === 'Running' || state?.snapshot?.state === 'Waiting';
    const timer = setInterval(() => load(true), running ? 1000 : 3000);
    return () => clearInterval(timer);
  }, [load, state?.snapshot?.state]);

  useEffect(() => {
    const node = inputRef.current;
    if (!node) return;
    node.style.height = '0px';
    node.style.height = `${Math.min(node.scrollHeight, 148)}px`;
  }, [chatText]);

  useEffect(() => {
    if (!menuOpen) return;
    const close = () => setMenuOpen(false);
    window.addEventListener('pointerdown', close);
    return () => window.removeEventListener('pointerdown', close);
  }, [menuOpen]);

  useEffect(() => {
    if (!chatsOpen) return;
    const close = () => setChatsOpen(false);
    window.addEventListener('pointerdown', close);
    return () => window.removeEventListener('pointerdown', close);
  }, [chatsOpen]);

  const snapshot = state?.snapshot;
  const agent = (snapshot?.agent || null) as FishAgent | null;
  const tokensIn = Number(agent?.tokens_in || 0);
  const tokensOut = Number(agent?.tokens_out || 0);
  const tokensCached = Number(agent?.tokens_cached || 0);
  const tokensTotal = tokensIn + tokensOut;
  const costCny = Number(agent?.cost_cny || 0);
  const usageTitle = tokensTotal > 0
    ? `本对话累计：输入 ${tokensIn}（缓存命中 ${tokensCached} / 未命中 ${Math.max(0, tokensIn - tokensCached)}） · 输出 ${tokensOut} · 合计 ${tokensTotal} tokens\n按 DeepSeek V4.1 Flash 官网价（峰/闲）估算，未扣法定节假日。`
    : '';
  const name = stateLabel(snapshot?.state);
  const workerAlive = Boolean(snapshot?.worker_alive);
  const isLive = workerAlive && (name === 'Running' || name === 'Waiting');
  const agentWaiting = Boolean(snapshot?.agent_waiting);
  const agentBusy = Boolean(snapshot?.chat_busy || agent?.state === 'running');
  const errorText = stateError(snapshot?.state) || (agent?.state === 'error' ? agent?.note || '' : '');
  const status = agentBusy ? 'running' : agentWaiting ? 'waiting' : isLive ? 'live' : 'idle';
  const systemPrompt = String(agent?.system_prompt || info?.system_prompt || '');

  const wasBusy = useRef(false);
  useEffect(() => {
    if (wasBusy.current && !agentBusy) void loadChats();
    wasBusy.current = agentBusy;
  }, [agentBusy, loadChats]);

  const sendChat = async () => {
    const text = chatText.trim();
    if (!text || sending || agentBusy) return;
    setSending(true);
    try {
      await call('fish.agent.chat', { text });
      setChatText('');
      await load(true);
      await loadChats();
    } catch (reason: any) {
      show(reason?.message || String(reason), true);
    } finally {
      setSending(false);
    }
  };

  const resetChat = async () => {
    if (agentBusy || switchingChat) return;
    try {
      autoSelected.current = true;
      setChatsOpen(false);
      await call('fish.agent.chat.new');
      setChatText('');
      await load(true);
      await loadChats();
    } catch (reason: any) {
      show(reason?.message || String(reason), true);
    }
  };

  const selectChat = async (id: string) => {
    if (!id || agentBusy || switchingChat) return;
    if (id === currentChatId) {
      setChatsOpen(false);
      return;
    }
    setSwitchingChat(true);
    try {
      await call('fish.agent.chat.select', { id });
      setChatsOpen(false);
      setChatText('');
      setMenuOpen(false);
      await load(true);
      await loadChats();
    } catch (reason: any) {
      show(reason?.message || String(reason), true);
    } finally {
      setSwitchingChat(false);
    }
  };

  const cancelChat = async () => {
    try {
      await call('fish.agent.cancel');
      await load(true);
    } catch (reason: any) {
      show(reason?.message || String(reason), true);
    }
  };

  const shellPointerDown = (event: React.PointerEvent<HTMLDivElement>) => {
    if (event.button !== 0) return;
    const target = event.target as Element | null;
    if (!target) return;
    if (target.closest('button, a, input, textarea, select, option, [role="button"], [contenteditable="true"], .agent-dev-thread, .agent-dev-composer, .agent-dev-chats')) return;
    event.preventDefault();
    window.o11a1?.window?.startDrag?.().catch?.(() => {});
  };

  const toggleMaximize = async () => {
    try {
      setMaximized(await window.o11a1.window.maximize());
    } catch {
      /* window bridge unavailable in a plain browser preview */
    }
  };

  return (
    <>
      <div
        className={`app agent-dev-app${maximized ? ' maximized' : ''}`}
        onPointerDown={shellPointerDown}
      >
        <div className="agent-dev-shell">
          <header className="agent-dev-titlebar">
            <span className={`agent-dev-dot ${status}`} aria-hidden="true" />
            <span className="agent-dev-brand">Agent</span>
            {tokensTotal > 0 ? (
              <span className="agent-dev-usage" title={usageTitle}>
                {formatCount(tokensTotal)} tok · ¥{costCny.toFixed(4)}
              </span>
            ) : null}
            <div className="agent-dev-controls">
              <button
                type="button"
                className={`agent-dev-icon${chatsOpen ? ' active' : ''}`}
                title="对话记录"
                onPointerDown={(event) => event.stopPropagation()}
                onClick={(event) => {
                  event.stopPropagation();
                  setMenuOpen(false);
                  setChatsOpen((open) => !open);
                }}
                disabled={switchingChat}
              >
                <HistoryIcon />
              </button>
              <button
                type="button"
                className="agent-dev-icon"
                title="工具"
                onClick={() => {
                  setChatsOpen(false);
                  window.o11a1?.window?.openAgentTools?.()?.catch?.(() => {});
                }}
              >
                <IconList />
              </button>
              <button
                type="button"
                className="agent-dev-icon"
                title="新对话"
                onClick={resetChat}
                disabled={agentBusy || switchingChat}
              >
                <PlusIcon />
              </button>
              <button type="button" className="agent-dev-icon" title="最小化" onClick={() => window.o11a1.window.minimize()}>
                <IconMin />
              </button>
              <button
                type="button"
                className="agent-dev-icon"
                title={maximized ? '还原' : '最大化'}
                onClick={toggleMaximize}
              >
                {maximized ? <IconRestore /> : <IconMax />}
              </button>
              <button type="button" className="agent-dev-icon close" title="关闭" onClick={() => window.o11a1.window.close()}>
                <IconClose />
              </button>
            </div>
          </header>

          {chatsOpen ? (
            <div className="agent-dev-chats" onPointerDown={(event) => event.stopPropagation()}>
              <div className="agent-dev-chats-head">
                <span>对话</span>
                <button
                  type="button"
                  className="agent-dev-chats-new"
                  onClick={resetChat}
                  disabled={agentBusy || switchingChat}
                >
                  新对话
                </button>
              </div>
              <div className="agent-dev-chats-list">
                {chats.length ? (
                  chats.map((chat) => (
                    <button
                      key={chat.id}
                      type="button"
                      className={`agent-dev-chat${chat.id === currentChatId ? ' active' : ''}`}
                      onClick={() => selectChat(chat.id)}
                      disabled={agentBusy || switchingChat}
                    >
                      <span className="agent-dev-chat-title">{chat.title || '新对话'}</span>
                      <span className="agent-dev-chat-meta">
                        {chat.message_count} 条 · {chatTime(chat.updated_at)}
                      </span>
                    </button>
                  ))
                ) : (
                  <div className="agent-dev-chats-empty">还没有对话记录</div>
                )}
              </div>
            </div>
          ) : null}

          <main className="agent-dev-main">
            <div className="agent-dev-thread">
              {loading && !state ? (
                <div className="agent-dev-loading" role="status" aria-label="loading"><i /><i /><i /></div>
              ) : error ? (
                <div className="agent-dev-error">
                  <span>{error}</span>
                  <button type="button" className="agent-dev-icon" title="重试" onClick={() => load()}><PlusIcon /></button>
                </div>
              ) : state ? (
                <>
                  <AgentTrace key={`agent-${demoMode ? 'demo' : currentChatId || 'live'}`} agent={agent} full parked={agentWaiting} systemPrompt={systemPrompt} promptsOpen rawTools />
                  {errorText ? (
                    <div className="agent-dev-error">
                      <span>{errorText}</span>
                      <button type="button" className="agent-dev-icon" title="复制" onClick={() => navigator.clipboard.writeText(errorText).then(() => show('已复制')).catch(() => show('复制失败', true))}>⧉</button>
                    </div>
                  ) : null}
                </>
              ) : null}
            </div>
          </main>

          <footer className="agent-dev-composer">
            <button
              type="button"
              className="agent-dev-icon composer-plus"
              title="功能"
              aria-expanded={menuOpen}
              onClick={(event) => { event.stopPropagation(); setMenuOpen((open) => !open); }}
            >
              <PlusIcon />
            </button>
            {menuOpen ? (
              <div className="agent-dev-menu" role="menu" onPointerDown={(event) => event.stopPropagation()}>
                {[
                  ['今日推荐', '从首页推荐里挑 3 个值得看的视频，各给一句话理由。'],
                  ['全站排行', '看看全站排行榜，挑 3 个值得看的视频。'],
                  ['热门直播', '列出当前热门直播，按人气排序。'],
                  ['今日番剧', '看看今天更新的番剧，挑 3 部值得看的。'],
                  ['稍后再看', '看看我的稍后再看，按值得看的顺序排列。'],
                  ['我的动态', '看看我关注的人最近发了什么。'],
                ].map(([label, prompt]) => (
                  <button
                    key={label}
                    type="button"
                    role="menuitem"
                    onClick={(event) => {
                      event.stopPropagation();
                      setMenuOpen(false);
                      if (agentBusy) return;
                      setChatText(prompt);
                      window.setTimeout(() => inputRef.current?.focus(), 0);
                    }}
                  >
                    {label}
                  </button>
                ))}
              </div>
            ) : null}
            <textarea
              ref={inputRef}
              className="agent-dev-input"
              rows={1}
              value={chatText}
              onChange={(event) => setChatText(event.target.value)}
              onKeyDown={(event) => {
                if (event.key !== 'Enter' || event.shiftKey) return;
                if (event.nativeEvent.isComposing) return;
                event.preventDefault();
                if (!agentBusy) void sendChat();
              }}
              onPointerDown={(event) => event.stopPropagation()}
              spellCheck={false}
            />
            {agentBusy ? (
              <button type="button" className="agent-dev-send" title="停止" onClick={cancelChat}>
                <StopIcon />
              </button>
            ) : (
              <button type="button" className="agent-dev-send" title="发送" disabled={!chatText.trim() || sending} onClick={sendChat}>
                <SendIcon />
              </button>
            )}
          </footer>
        </div>

        {toast ? <div className={`toast ${toast.error ? 'error' : ''}`}>{toast.text}</div> : null}
      </div>
      <WindowResizeGrip hidden={maximized} />
    </>
  );
}

/// The tool catalogue in its own window (`agent.html?tools=1`). It has no
/// chat state and no composer: just the current API tools and their schemas.
function AgentTools() {
  const [info, setInfo] = useState<any>(null);
  const [error, setError] = useState('');
  const [maximized, setMaximized] = useState(false);
  const [toolOrder, setToolOrder] = useState<string[]>(() => {
    try {
      const parsed = JSON.parse(localStorage.getItem(TOOL_ORDER_KEY) || '[]');
      return Array.isArray(parsed) ? parsed.filter((name: unknown): name is string => typeof name === 'string') : [];
    } catch {
      return [];
    }
  });
  const [dragTool, setDragTool] = useState<string | null>(null);
  const [dropTool, setDropTool] = useState<string | null>(null);

  useEffect(() => {
    document.title = 'O11A1 · 工具';
    call<any>('settings.get').then(applyTheme).catch(() => {});
    let alive = true;
    let timer = 0;
    const load = async () => {
      try {
        const data = await call('fish.agent.info');
        if (!alive) return;
        setInfo(data);
        setError('');
      } catch (reason: any) {
        if (!alive) return;
        setError(reason?.message || String(reason));
        timer = window.setTimeout(load, 600);
      }
    };
    load();
    return () => {
      alive = false;
      window.clearTimeout(timer);
    };
  }, []);

  useEffect(() => {
    let alive = true;
    const sync = () => {
      window.o11a1?.window
        ?.isMaximized?.()
        .then((value: boolean) => {
          if (alive) setMaximized(!!value);
        })
        .catch(() => {});
    };
    sync();
    window.addEventListener('resize', sync);
    return () => {
      alive = false;
      window.removeEventListener('resize', sync);
    };
  }, []);

  const tools: any[] = Array.isArray(info?.tools) ? info.tools : [];
  const schema: any[] = Array.isArray(info?.schema) ? info.schema : [];
  const schemaFor = (name: string) => schema.find((item) => item?.function?.name === name)?.function;
  const orderedTools = useMemo(() => {
    const rank = new Map(toolOrder.map((name, index) => [name, index]));
    return [...tools].sort(
      (a, b) =>
        (rank.get(a.name) ?? Number.MAX_SAFE_INTEGER) -
        (rank.get(b.name) ?? Number.MAX_SAFE_INTEGER),
    );
  }, [tools, toolOrder]);

  useEffect(() => {
    if (!dragTool) return;
    const clear = () => {
      setDragTool(null);
      setDropTool(null);
    };
    window.addEventListener('dragend', clear);
    window.addEventListener('drop', clear);
    return () => {
      window.removeEventListener('dragend', clear);
      window.removeEventListener('drop', clear);
    };
  }, [dragTool]);

  const moveTool = (from: string, to: string) => {
    const names = orderedTools.map((tool) => tool.name);
    const fromIndex = names.indexOf(from);
    const toIndex = names.indexOf(to);
    if (fromIndex < 0 || toIndex < 0 || fromIndex === toIndex) return;
    const next = [...names];
    const [moved] = next.splice(fromIndex, 1);
    next.splice(toIndex, 0, moved);
    setToolOrder(next);
    try {
      localStorage.setItem(TOOL_ORDER_KEY, JSON.stringify(next));
    } catch {
      /* order still applies for this window even if storage is unavailable */
    }
  };

  const titlebarPointerDown = (event: React.PointerEvent<HTMLDivElement>) => {
    if (event.button !== 0) return;
    const target = event.target as Element | null;
    if (target?.closest('button, a, input, textarea, select, option, [role="button"]')) return;
    event.preventDefault();
    window.o11a1?.window?.startDrag?.().catch?.(() => {});
  };

  const toggleMaximize = async () => {
    try {
      setMaximized(await window.o11a1.window.maximize());
    } catch {
      /* window bridge unavailable in a plain browser preview */
    }
  };

  return (
    <>
      <div className={`app agent-tools-app${maximized ? ' maximized' : ''}`}>
        <div className="agent-tools-shell">
          <header className="agent-tools-titlebar" onPointerDown={titlebarPointerDown}>
            <span className="agent-tools-brand">工具</span>
            <div className="agent-tools-controls">
              <button type="button" className="agent-dev-icon" title="最小化" onClick={() => window.o11a1.window.minimize()}>
                <IconMin />
              </button>
              <button
                type="button"
                className="agent-dev-icon"
                title={maximized ? '还原' : '最大化'}
                onClick={toggleMaximize}
              >
                {maximized ? <IconRestore /> : <IconMax />}
              </button>
              <button type="button" className="agent-dev-icon close" title="关闭" onClick={() => window.o11a1.window.close()}>
                <IconClose />
              </button>
            </div>
          </header>
          <main className="agent-tools-body">
            {orderedTools.length ? (
              <div className="agent-dev-tool-list">
                {orderedTools.map((tool) => {
                  const functionSchema = schemaFor(tool.name);
                  return (
                    <div
                      className={`agent-tool-row${dragTool === tool.name ? ' dragging' : ''}${dropTool === tool.name ? ' drop' : ''}`}
                      key={tool.name}
                      onDragOver={(event) => {
                        if (!dragTool) return;
                        event.preventDefault();
                        if (dragTool !== tool.name) setDropTool(tool.name);
                      }}
                      onDrop={(event) => {
                        event.preventDefault();
                        if (dragTool) moveTool(dragTool, tool.name);
                        setDragTool(null);
                        setDropTool(null);
                      }}
                      onDragEnd={() => {
                        setDragTool(null);
                        setDropTool(null);
                      }}
                    >
                      <details className="agent-dev-tool">
                        <summary>
                          <span
                            className="agent-tool-drag"
                            title="拖动排序"
                            draggable
                            onClick={(event) => event.preventDefault()}
                            onDragStart={(event) => {
                              event.dataTransfer.effectAllowed = 'move';
                              event.dataTransfer.setData('text/plain', tool.name);
                              setDragTool(tool.name);
                            }}
                            onDragEnd={() => {
                              setDragTool(null);
                              setDropTool(null);
                            }}
                          >
                            ⠿
                          </span>
                          <span className="agent-dev-tool-label">{tool.label || tool.name}</span>
                          <code>{tool.name}</code>
                        </summary>
                        <p>{tool.description}</p>
                        {functionSchema ? (
                          <pre>{JSON.stringify(functionSchema.parameters || {}, null, 2)}</pre>
                        ) : null}
                      </details>
                    </div>
                  );
                })}
              </div>
            ) : (
              <div className="agent-tools-status">{error || '正在读取工具…'}</div>
            )}
          </main>
        </div>
      </div>
      <WindowResizeGrip hidden={maximized} />
    </>
  );
}
