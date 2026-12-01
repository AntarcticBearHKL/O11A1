import React, { useCallback, useEffect, useRef, useState } from 'react';
import { call, formatCount } from '../api';
import { AgentTrace } from '../components/AgentTrace';
import { IconClose, IconList, IconMax, IconMin, IconRestore } from '../components/Icons';
import { WindowResizeGrip } from '../components/WindowResizeGrip';
import { useToast } from '../hooks';
import { createDemoState } from './demo';
import type { FishAgent, FishState } from '../types';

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

/// Standalone Agent view used by `agent.html` and the `O11A1 Agent` shortcut.
///
/// The window is intentionally a single flat conversation column: no page
/// chrome, no helper copy, no empty-state instructions. The titlebar drag is
/// forwarded to the main process instead of using a native app region, which
/// is what previously swallowed the window buttons.
export default function AgentDev() {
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
  const [inspectorOpen, setInspectorOpen] = useState(false);
  const [debugStep, setDebugStep] = useState(false);
  const [stepping, setStepping] = useState(false);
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
      }
    };
    boot();
    return () => {
      alive = false;
      window.clearTimeout(timer);
    };
  }, [demoMode, load, loadInfo]);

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
  const tools: any[] = Array.isArray(info?.tools) ? info.tools : [];
  const schema: any[] = Array.isArray(info?.schema) ? info.schema : [];
  const schemaFor = (name: string) => schema.find((item) => item?.function?.name === name)?.function;

  const sendChat = async () => {
    const text = chatText.trim();
    if (!text || sending || agentBusy) return;
    setSending(true);
    try {
      await call('fish.agent.chat', { text, step: debugStep });
      setChatText('');
      await load(true);
    } catch (reason: any) {
      show(reason?.message || String(reason), true);
    } finally {
      setSending(false);
    }
  };

  const nextStep = async () => {
    if (stepping || !agentWaiting) return;
    setStepping(true);
    try {
      await call('fish.agent.stepChat');
      await load(true);
    } catch (reason: any) {
      show(reason?.message || String(reason), true);
    } finally {
      setStepping(false);
    }
  };

  const toggleDebugStep = async (enabled: boolean) => {
    setDebugStep(enabled);
    try {
      await call('fish.agent.debug', { enabled });
      await load(true);
    } catch (reason: any) {
      show(reason?.message || String(reason), true);
    }
  };

  const resetChat = async () => {
    try {
      await call('fish.agent.reset');
      setChatText('');
      await load(true);
    } catch (reason: any) {
      show(reason?.message || String(reason), true);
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
    if (target.closest('button, a, input, textarea, select, option, [role="button"], [contenteditable="true"], .agent-dev-thread, .agent-dev-composer, .agent-dev-inspector')) return;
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
        className={`app agent-dev-app${maximized ? ' maximized' : ''}${inspectorOpen ? ' inspector-open' : ''}`}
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
              {debugStep || agentWaiting ? (
                <button
                  type="button"
                  className="agent-dev-step"
                  title="执行下一轮模型请求"
                  onClick={nextStep}
                  disabled={!agentWaiting || stepping}
                >
                  下一步
                </button>
              ) : null}
              <button
                type="button"
                className={`agent-dev-icon${inspectorOpen ? ' active' : ''}`}
                title="检查器"
                onClick={() => setInspectorOpen((open) => !open)}
              >
                <IconList />
              </button>
              <button
                type="button"
                className="agent-dev-icon"
                title="新对话"
                onClick={resetChat}
                disabled={agentBusy}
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
                  <AgentTrace key={`agent-${demoMode ? 'demo' : 'live'}`} agent={agent} full parked={agentWaiting} systemPrompt={systemPrompt} promptsOpen rawTools />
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

          {inspectorOpen ? (
            <aside className="agent-dev-inspector">
              <div className="agent-dev-inspector-head">
                <span>检查器</span>
                <button type="button" className="agent-dev-icon" title="关闭检查器" onClick={() => setInspectorOpen(false)}>
                  <IconClose size={13} />
                </button>
              </div>
              <div className="agent-dev-debug">
                <span>单步调试</span>
                <button
                  type="button"
                  className={`agent-dev-switch${debugStep ? ' on' : ''}`}
                  role="switch"
                  aria-checked={debugStep}
                  title="单步调试"
                  onClick={() => toggleDebugStep(!debugStep)}
                >
                  <i />
                </button>
                <button type="button" className="agent-dev-step" onClick={nextStep} disabled={!agentWaiting || stepping}>
                  下一步
                </button>
              </div>
              <div className="agent-dev-inspector-scroll">
                <details className="agent-dev-api-tools">
                  <summary>API 工具 {tools.length}</summary>
                  {tools.map((tool) => {
                    const functionSchema = schemaFor(tool.name);
                    return (
                      <details className="agent-dev-tool" key={tool.name}>
                        <summary>
                          <span>{tool.label || tool.name}</span>
                          <code>{tool.name}</code>
                        </summary>
                        <p>{tool.description}</p>
                        {functionSchema ? (
                          <pre>{JSON.stringify(functionSchema.parameters || {}, null, 2)}</pre>
                        ) : null}
                      </details>
                    );
                  })}
                </details>
              </div>
            </aside>
          ) : null}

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
