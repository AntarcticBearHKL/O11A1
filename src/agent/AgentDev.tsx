import React, { useCallback, useEffect, useRef, useState } from 'react';
import { call, formatCount } from '../api';
import { AgentTrace } from '../components/AgentTrace';
import { IconClose, IconList, IconMax, IconMin, IconRestore } from '../components/Icons';
import { WindowResizeGrip } from '../components/WindowResizeGrip';
import { useToast } from '../hooks';
import { createDemoState } from './demo';
import { WatchCompanion } from './WatchCompanion';
import type { FishAgent, FishChatList, FishChatMeta, FishState } from '../types';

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

function MemoryIcon() {
  return (
    <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
      <path d="M9 4a3 3 0 0 0-3 3v1a3 3 0 0 0 0 6v1a3 3 0 0 0 3 3" />
      <path d="M15 4a3 3 0 0 1 3 3v1a3 3 0 0 1 0 6v1a3 3 0 0 1-3 3" />
      <path d="M12 4v16" />
      <path d="M9 9h3M12 15h3" />
    </svg>
  );
}

function TraceIcon() {
  return (
    <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
      <path d="M4 6h16" />
      <path d="M4 12h9" />
      <path d="M4 18h13" />
      <circle cx="18" cy="12" r="1.4" fill="currentColor" stroke="none" />
      <circle cx="20" cy="18" r="1.4" fill="currentColor" stroke="none" />
    </svg>
  );
}

function TrashIcon() {
  return (
    <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
      <path d="M4 7h16" />
      <path d="M10 11v6M14 11v6" />
      <path d="M6 7l1 13h10l1-13" />
      <path d="M9 7V4h6v3" />
    </svg>
  );
}

function WatchIcon() {
  return (
    <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
      <rect x="2.5" y="5" width="15" height="12" rx="3" />
      <path d="M17.5 9.2 21 7.5v9l-3.5-1.7" />
      <circle cx="8.5" cy="16" r="2.6" fill="currentColor" stroke="none" />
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

function FindingCard({
  finding,
  onOpen,
  onAsk,
  onFeedback,
}: {
  finding: any;
  onOpen: (bvid: string) => void;
  onAsk: (finding: any) => void;
  onFeedback: (id: number, status: 'saved' | 'ignored') => void;
}) {
  const score = Number(finding?.score || 0);
  const highlights = Array.isArray(finding?.highlights) ? finding.highlights : [];
  const status = String(finding?.status || 'new');
  return (
    <article className={`agent-finding${status === 'ignored' ? ' ignored' : ''}`}>
      <div className="agent-finding-score">
        <strong>{score.toFixed(1)}</strong>
        <span>{finding?.verdict || '可以看'}</span>
      </div>
      <div className="agent-finding-body">
        <div className="agent-finding-top">
          <span>{finding?.up_name || 'UP'}</span>
          {finding?.time_cost_min ? <span>约 {finding.time_cost_min} 分钟</span> : null}
          {finding?.best_segment ? <span>建议 {finding.best_segment}</span> : null}
        </div>
        <h3>{finding?.title || finding?.bvid}</h3>
        <p className="agent-finding-line">{finding?.one_line}</p>
        {finding?.why_you ? <p className="agent-finding-why">{finding.why_you}</p> : null}
        {highlights.length ? (
          <div className="agent-finding-highlights">
            {highlights.slice(0, 4).map((point: any, index: number) => (
              <span key={`${point.at}-${index}`}>
                {point.at ? <b>{point.at}</b> : null}
                {point.title}
              </span>
            ))}
          </div>
        ) : null}
        <div className="agent-finding-actions">
          <button type="button" className="agent-finding-primary" onClick={() => onOpen(finding.bvid)}>
            去看
          </button>
          <button type="button" onClick={() => onAsk(finding)}>
            让 Agent 深挖
          </button>
          <button
            type="button"
            disabled={status === 'saved'}
            onClick={() => onFeedback(Number(finding.id), 'saved')}
          >
            {status === 'saved' ? '已保存' : '保存'}
          </button>
          <button
            type="button"
            disabled={status === 'ignored'}
            onClick={() => onFeedback(Number(finding.id), 'ignored')}
          >
            {status === 'ignored' ? '已忽略' : '不感兴趣'}
          </button>
        </div>
      </div>
    </article>
  );
}

function ActivePane({
  snapshot,
  findings,
  busy,
  onStart,
  onStop,
  onRefresh,
  onOpen,
  onAsk,
  onFeedback,
}: {
  snapshot: any;
  findings: any[];
  busy: boolean;
  onStart: () => void;
  onStop: () => void;
  onRefresh: () => void;
  onOpen: (bvid: string) => void;
  onAsk: (finding: any) => void;
  onFeedback: (id: number, status: 'saved' | 'ignored') => void;
}) {
  const running = Boolean(snapshot?.active_running);
  const note = String(snapshot?.active_note || '');
  const current = snapshot?.active_current;
  const found = Number(snapshot?.active_found || 0);
  const skipped = Number(snapshot?.active_skipped || 0);
  const tokensUsed =
    Number(snapshot?.active_tokens_in || 0) + Number(snapshot?.active_tokens_out || 0);
  const costCny = Number(snapshot?.active_cost_cny || 0);
  const stage = note.includes('找候选')
    ? 0
    : note.includes('正在看')
      ? 2
      : note.includes('提炼')
        ? 3
        : note.includes('发现')
          ? 4
          : running
            ? 1
            : -1;
  const stages = ['找候选', '粗筛', '精看', '挖重点', '判断'];
  const visible = findings.filter((finding) => finding?.status !== 'ignored');
  return (
    <main className="agent-active">
      <section className="agent-active-control">
        <div className="agent-active-head">
          <span className={`agent-active-dot${running ? ' on' : ''}`} />
          <span className="agent-active-state">{running ? '巡逻中' : '未开启'}</span>
          <span className="agent-active-note">{note || (running ? '准备中…' : '开启后会持续找视频')}</span>
          <button type="button" className={running ? 'agent-active-stop' : 'agent-active-start'} onClick={running ? onStop : onStart} disabled={busy}>
            {running ? '停止' : '开始巡逻'}
          </button>
        </div>
        <div className="agent-active-meta">
          <span>巡游 · 首页推荐</span>
          <span>低频持续</span>
          <span>自动学口味</span>
          <span className="agent-active-count">
            发现 {found} · 跳过 {skipped}
            {tokensUsed > 0 ? ` · ${formatCount(tokensUsed)} tok · ¥${costCny.toFixed(4)}` : ''}
          </span>
        </div>
        <div className="agent-active-stages" aria-hidden="true">
          {stages.map((label, index) => (
            <span key={label} className={index === stage ? 'on' : index < stage ? 'done' : ''}>
              {label}
            </span>
          ))}
        </div>
        {current ? (
          <div className="agent-active-current">
            <span>正在看</span>
            <strong>{current[1]}</strong>
            <code>{current[0]}</code>
          </div>
        ) : null}
      </section>
      <section className="agent-active-findings">
        <div className="agent-active-findings-head">
          <span>今日发现</span>
          <span>{visible.length}</span>
          <button type="button" onClick={onRefresh} disabled={busy}>
            {busy ? '读取中…' : '刷新'}
          </button>
        </div>
        {visible.length ? (
          visible.map((finding) => (
            <FindingCard
              key={finding.id || finding.bvid}
              finding={finding}
              onOpen={onOpen}
              onAsk={onAsk}
              onFeedback={onFeedback}
            />
          ))
        ) : (
          <div className="agent-active-empty">
            <p>{running ? '正在找第一个值得看的视频。' : '主动模式还没开启。'}</p>
            <p>它会自己找候选、看内容、提炼重点，然后把值得花时间的东西放进这里。</p>
            {!running ? (
              <button type="button" className="agent-active-start" onClick={onStart} disabled={busy}>
                开始巡逻
              </button>
            ) : null}
          </div>
        )}
      </section>
    </main>
  );
}

/// Shared chrome for the three inspector windows. Each is a frameless
/// BrowserWindow; the titlebar drag is forwarded to the main process and the
/// window remembers its own bounds in `agent-<panel>-window.json`.
function usePanelWindow(title: string) {
  const [maximized, setMaximized] = useState(false);
  useEffect(() => {
    document.title = `O11A1 · ${title}`;
    call<any>('settings.get').then(applyTheme).catch(() => {});
  }, [title]);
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
  const toggleMaximize = async () => {
    try {
      setMaximized(await window.o11a1.window.maximize());
    } catch {
      /* bridge unavailable in a plain browser preview */
    }
  };
  const titlebarPointerDown = (event: React.PointerEvent<HTMLDivElement>) => {
    if (event.button !== 0) return;
    const target = event.target as Element | null;
    if (target?.closest('button, a, input, textarea, select, option, [role="button"], [contenteditable="true"]')) return;
    event.preventDefault();
    window.o11a1?.window?.startDrag?.().catch?.(() => {});
  };
  return { maximized, toggleMaximize, titlebarPointerDown };
}

function PanelFrame({ title, children }: { title: string; children: React.ReactNode }) {
  const { maximized, toggleMaximize, titlebarPointerDown } = usePanelWindow(title);
  return (
    <>
      <div className={`app agent-dev-app agent-panel-app${maximized ? ' maximized' : ''}`}>
        <div className="agent-dev-shell agent-panel-shell">
          <header className="agent-dev-titlebar agent-panel-titlebar" onPointerDown={titlebarPointerDown}>
            <span className="agent-dev-dot live" aria-hidden="true" />
            <span className="agent-dev-brand">{title}</span>
            <div className="agent-dev-controls">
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
          {children}
        </div>
      </div>
      <WindowResizeGrip hidden={maximized} />
    </>
  );
}

function findingPrompt(finding: any) {
  const title = String(finding?.title || finding?.bvid || '');
  const bvid = String(finding?.bvid || '');
  return `深挖《${title}》（${bvid}）：先判断值不值得看，再用字幕和分段画面给出至少 3 个具体时间点，说明每个点新在哪、能用来做什么。`;
}

function InboxPanel() {
  const { toast, show } = useToast();
  const [findings, setFindings] = useState<any[]>([]);
  const [busy, setBusy] = useState(false);
  const load = useCallback(async (quiet = false) => {
    if (!quiet) setBusy(true);
    try {
      const data = await call<any[]>('fish.agent.active.findings', { limit: 100 });
      setFindings(Array.isArray(data) ? data : []);
    } catch (reason: any) {
      if (!quiet) show(reason?.message || String(reason), true);
    } finally {
      if (!quiet) setBusy(false);
    }
  }, [show]);
  useEffect(() => {
    void load();
    const timer = setInterval(() => void load(true), 5000);
    const focus = () => void load(true);
    window.addEventListener('focus', focus);
    return () => {
      clearInterval(timer);
      window.removeEventListener('focus', focus);
    };
  }, [load]);
  const feedback = async (id: number, status: 'saved' | 'ignored' | 'new') => {
    try {
      await call('fish.agent.active.feedback', { id, status });
      setFindings((current) => current.map((finding) => (finding.id === id ? { ...finding, status } : finding)));
    } catch (reason: any) {
      show(reason?.message || String(reason), true);
    }
  };
  const open = (bvid: string) => {
    if (!bvid) return;
    window.o11a1?.shell?.open?.(`https://www.bilibili.com/video/${bvid}`)?.catch?.(() => {});
  };
  const ask = (finding: any) => {
    if (!finding?.bvid) return;
    window.o11a1?.window?.openAgentChat?.(findingPrompt(finding))?.catch?.(() => {});
  };
  const visible = findings.filter((finding) => finding?.status !== 'ignored');
  return (
    <PanelFrame title="发现收件箱">
      <div className="agent-window-head">
        <span>全部发现</span>
        <span className="agent-window-count">{visible.length}</span>
        <button type="button" onClick={() => void load()} disabled={busy}>
          {busy ? '读取中…' : '刷新'}
        </button>
      </div>
      <div className="agent-window-body">
        {visible.length ? (
          visible.map((finding) => (
            <FindingCard
              key={finding.id || finding.bvid}
              finding={finding}
              onOpen={open}
              onAsk={ask}
              onFeedback={(id, status) => void feedback(id, status)}
            />
          ))
        ) : (
          <div className="agent-active-empty">
            <p>还没有发现。</p>
            <p>开启主动巡逻后会出现在这里。</p>
          </div>
        )}
      </div>
      {toast ? <div className={`toast ${toast.error ? 'toast-error' : ''}`}>{toast.text}</div> : null}
    </PanelFrame>
  );
}

function MemoryPanel() {
  const { toast, show } = useToast();
  const [likes, setLikes] = useState('');
  const [dislikes, setDislikes] = useState('');
  const [notes, setNotes] = useState('');
  const [saving, setSaving] = useState(false);
  const load = useCallback(async () => {
    try {
      const data = await call<any>('fish.agent.taste.get');
      setLikes(Array.isArray(data?.likes) ? data.likes.join('\n') : '');
      setDislikes(Array.isArray(data?.dislikes) ? data.dislikes.join('\n') : '');
      setNotes(String(data?.notes || ''));
    } catch {
      /* engine may still be booting; focus will retry */
    }
  }, []);
  useEffect(() => {
    void load();
    const focus = () => void load();
    window.addEventListener('focus', focus);
    return () => window.removeEventListener('focus', focus);
  }, [load]);
  const save = async () => {
    setSaving(true);
    try {
      const split = (text: string) =>
        text
          .split(/[\n,，]/)
          .map((item) => item.trim())
          .filter(Boolean)
          .slice(0, 30);
      await call('fish.agent.taste.set', {
        value: { likes: split(likes), dislikes: split(dislikes), notes: notes.trim() },
      });
      show('口味已保存');
    } catch (reason: any) {
      show(reason?.message || String(reason), true);
    } finally {
      setSaving(false);
    }
  };
  return (
    <PanelFrame title="口味记忆">
      <div className="agent-window-body agent-memory-window">
        <label className="agent-memory-field">
          <span>我喜欢</span>
          <textarea value={likes} onChange={(event) => setLikes(event.target.value)} placeholder="一行一个，例如：Rust、纪录片、长教程" />
        </label>
        <label className="agent-memory-field">
          <span>我不喜欢</span>
          <textarea value={dislikes} onChange={(event) => setDislikes(event.target.value)} placeholder="一行一个，例如：标题党、超过 40 分钟" />
        </label>
        <label className="agent-memory-field">
          <span>备注</span>
          <textarea value={notes} onChange={(event) => setNotes(event.target.value)} placeholder="例如：通勤时看 20 分钟以内；晚上可以看长视频。" />
        </label>
        <p className="agent-memory-hint">保存或不感兴趣时，发现的标签会自动写进口味。</p>
        <button type="button" className="agent-memory-save" onClick={save} disabled={saving}>
          {saving ? '保存中…' : '保存口味'}
        </button>
      </div>
      {toast ? <div className={`toast ${toast.error ? 'toast-error' : ''}`}>{toast.text}</div> : null}
    </PanelFrame>
  );
}

function TracePanel() {
  const [snapshot, setSnapshot] = useState<any>(null);
  const load = useCallback(async () => {
    try {
      const data = await call<FishState>('fish.state');
      setSnapshot(data?.snapshot || null);
    } catch {
      /* engine may still be booting; focus will retry */
    }
  }, []);
  useEffect(() => {
    void load();
    const timer = setInterval(() => void load(), 1000);
    const focus = () => void load();
    window.addEventListener('focus', focus);
    return () => {
      clearInterval(timer);
      window.removeEventListener('focus', focus);
    };
  }, [load]);
  const activeAgent = (snapshot?.active_agent || null) as FishAgent | null;
  const tokensIn = Number(snapshot?.active_tokens_in || 0);
  const tokensOut = Number(snapshot?.active_tokens_out || 0);
  const tokensCached = Number(snapshot?.active_tokens_cached || 0);
  const cost = Number(snapshot?.active_cost_cny || 0);
  return (
    <PanelFrame title="本轮过程">
      <div className="agent-trace-stats">
        <span>{activeAgent?.model || 'deepseek-v4.1-flash'}</span>
        <span>输入 {formatCount(tokensIn)}</span>
        <span>输出 {formatCount(tokensOut)}</span>
        <span>缓存 {formatCount(tokensCached)}</span>
        <b>{formatCount(tokensIn + tokensOut)} tok · ¥{cost.toFixed(4)}</b>
      </div>
      <div className="agent-trace-body agent-window-trace">
        {activeAgent ? (
          <AgentTrace
            key={`${activeAgent.bvid}-${activeAgent.started_at}`}
            agent={activeAgent}
            full
            systemPrompt={activeAgent.system_prompt}
            promptsOpen
            userPromptOpen={false}
            rawTools
            startAtTop
          />
        ) : (
          <div className="agent-active-empty">
            <p>还没有过程。</p>
            <p>开启主动巡逻后，每一步工具、系统提示词和 token 都会出现在这里。</p>
          </div>
        )}
      </div>
    </PanelFrame>
  );
}

/// The standalone Agent entry. `?tools=1` opens the tool catalogue in its own
/// window; `?panel=inbox|memory|trace` opens one remembered inspector window;
/// everything else is the conversation column.
export default function AgentDev() {
  const params = new URLSearchParams(window.location.search);
  if (params.has('tools')) return <AgentTools />;
  const panel = params.get('panel');
  if (panel === 'inbox') return <InboxPanel />;
  if (panel === 'memory') return <MemoryPanel />;
  if (panel === 'trace') return <TracePanel />;
  return <AgentChat />;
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
  const [deleteConfirmId, setDeleteConfirmId] = useState('');
  const [mode, setMode] = useState<'active' | 'chat' | 'watch'>(() => {
    const saved = localStorage.getItem('o11a1:agent-mode');
    return saved === 'active' || saved === 'watch' ? saved : 'chat';
  });
  const [watchStarting, setWatchStarting] = useState(false);
  const [watchError, setWatchError] = useState('');
  const [findings, setFindings] = useState<any[]>([]);
  const [findingsBusy, setFindingsBusy] = useState(false);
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

  const loadFindings = useCallback(async () => {
    if (demoMode) return;
    setFindingsBusy(true);
    try {
      const data = await call<any[]>('fish.agent.active.findings', { limit: 50 });
      setFindings(Array.isArray(data) ? data : []);
    } catch {
      /* the patrol loop may not have written anything yet */
    } finally {
      setFindingsBusy(false);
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
    const running =
      state?.snapshot?.state === 'Running' ||
      state?.snapshot?.state === 'Waiting' ||
      Boolean(state?.snapshot?.active_running);
    const timer = setInterval(() => load(true), running ? 1000 : 3000);
    return () => clearInterval(timer);
  }, [load, state?.snapshot?.state, state?.snapshot?.active_running]);

  useEffect(() => {
    if (mode !== 'active') return;
    void loadFindings();
  }, [mode, loadFindings]);

  useEffect(() => {
    if (mode !== 'active' || !state?.snapshot?.active_running) return;
    const timer = setInterval(() => void loadFindings(), 5000);
    return () => clearInterval(timer);
  }, [mode, state?.snapshot?.active_running, loadFindings]);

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
  const activeRunning = Boolean(snapshot?.active_running);
  const status = mode === 'active'
    ? (activeRunning ? 'running' : 'idle')
    : agentBusy ? 'running' : agentWaiting ? 'waiting' : isLive ? 'live' : 'idle';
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
    setDeleteConfirmId('');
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

  const deleteChat = async (id: string) => {
    if (!id || agentBusy || switchingChat) return;
    setSwitchingChat(true);
    try {
      await call('fish.agent.chat.delete', { id });
      setChatText('');
      setDeleteConfirmId('');
      await loadChats();
      await load(true);
      show('对话已删除');
    } catch (reason: any) {
      show(reason?.message || String(reason), true);
    } finally {
      setSwitchingChat(false);
    }
  };

  const switchMode = (next: 'active' | 'chat' | 'watch') => {
    setMode(next);
    try {
      localStorage.setItem('o11a1:agent-mode', next);
    } catch {
      /* mode still applies for this window */
    }
    setChatsOpen(false);
  };

  useEffect(() => {
    const off = window.o11a1?.on?.('agent:prefill', (prompt: string) => {
      const text = String(prompt || '').trim();
      if (!text) return;
      setMode('chat');
      try {
        localStorage.setItem('o11a1:agent-mode', 'chat');
      } catch {
        /* mode still applies for this window */
      }
      setChatsOpen(false);
      setChatText(text);
      window.setTimeout(() => inputRef.current?.focus(), 60);
    });
    return () => {
      if (typeof off === 'function') off();
    };
  }, []);

  const startActive = async () => {
    if (findingsBusy) return;
    try {
      await call('fish.agent.active.start');
      await load(true);
      await loadFindings();
    } catch (reason: any) {
      show(reason?.message || String(reason), true);
    }
  };

  const stopActive = async () => {
    try {
      await call('fish.agent.active.stop');
      await load(true);
    } catch (reason: any) {
      show(reason?.message || String(reason), true);
    }
  };

  const feedbackFinding = async (id: number, status: 'saved' | 'ignored' | 'new') => {
    try {
      await call('fish.agent.active.feedback', { id, status });
      setFindings((current) => current.map((finding) => (finding.id === id ? { ...finding, status } : finding)));
    } catch (reason: any) {
      show(reason?.message || String(reason), true);
    }
  };

  const openBvid = (bvid: string) => {
    if (!bvid) return;
    window.o11a1?.shell?.open?.(`https://www.bilibili.com/video/${bvid}`)?.catch?.(() => {});
  };

  const askAboutFinding = (finding: any) => {
    const title = String(finding?.title || finding?.bvid || '');
    const bvid = String(finding?.bvid || '');
    if (!bvid) return;
    switchMode('chat');
    setChatText(
      `深挖《${title}》（${bvid}）：先判断值不值得看，再用字幕和分段画面给出至少 3 个具体时间点，说明每个点新在哪、能用来做什么。`,
    );
    window.setTimeout(() => inputRef.current?.focus(), 0);
  };

  const cancelChat = async () => {
    try {
      await call('fish.agent.cancel');
      await load(true);
    } catch (reason: any) {
      show(reason?.message || String(reason), true);
    }
  };

  const watchClock = (seconds: number) => {
    const total = Math.max(0, Math.floor(Number(seconds) || 0));
    const h = Math.floor(total / 3600);
    const m = Math.floor((total % 3600) / 60);
    const s = total % 60;
    return h > 0
      ? `${h}:${String(m).padStart(2, '0')}:${String(s).padStart(2, '0')}`
      : `${String(m).padStart(2, '0')}:${String(s).padStart(2, '0')}`;
  };

  const waitAgentIdle = async (timeout = 15000) => {
    const deadline = Date.now() + timeout;
    for (;;) {
      const state = await call<any>('fish.state');
      if (!state?.snapshot?.chat_busy) return;
      if (Date.now() > deadline) throw new Error('Agent 正在忙，稍后再开始一起看');
      await new Promise((resolve) => window.setTimeout(resolve, 500));
    }
  };

  const startWatch = async (raw: string) => {
    setWatchStarting(true);
    setWatchError('');
    try {
      const match = raw.match(/BV[0-9A-Za-z]{10}/i);
      if (!match) throw new Error('请输入有效的 BV 号或视频链接');
      const bvid = `BV${match[0].slice(2)}`;
      const meta = await call<any>('fish.video.meta', { bvid });
      const durationS = Number(meta?.duration_s || 0);
      const title = String(meta?.title || bvid);
      await window.o11a1.player.launch({
        bvid,
        cid: meta?.cid,
        aid: meta?.aid,
        title,
        owner: meta?.up_name || '',
        cover: meta?.cover || '',
        duration: durationS,
        reportHistory: true,
      }, true);
      let playerId = '';
      for (let attempt = 0; attempt < 20 && !playerId; attempt += 1) {
        await new Promise((resolve) => window.setTimeout(resolve, 300));
        const rows = await window.o11a1?.player?.nativeList?.();
        const row = (Array.isArray(rows) ? rows : []).find((item: any) => item.bvid === bvid);
        if (row?.playerId) playerId = String(row.playerId);
      }
      if (!playerId) throw new Error('播放窗口没有出现，请重试');
      await call('fish.agent.watch.bind', {
        playerId,
        bvid,
        title,
        duration: durationS * 1000,
      });
      let currentS = 0;
      try {
        const state = await call<any>('player.status', { playerId });
        currentS = Math.max(0, Math.round(Number(state?.position || 0) / 1000));
      } catch {
        /* start from the beginning if the first status read is late */
      }
      switchMode('watch');
      await waitAgentIdle();
      // A watch session gets its own clean transcript, so the process panel
      // only shows this video instead of the previous chat.
      await call('fish.agent.chat.new');
      await call('fish.agent.chat', {
        text:
          `一起看开始：player_id=${playerId}，bvid=${bvid}《${title}》，总时长 ${watchClock(durationS)}，` +
          `当前播放头 ${watchClock(currentS)}。` +
          `第一步只调用 watch_bootstrap：start_s=${currentS}，interval_s=5。它会一次返回视频信息、当前窗口字幕、弹幕和 30 帧拼图。` +
          '拿到礼包后立刻用 cue_plan 把这一窗口的 comment / ask / skip_offer / highlight append 到同一个 player_id，不要先调用 player_now / open_video / subtitles / danmaku / watch_clip。' +
          '然后继续下一个 150 秒窗口，每看完一个窗口立即 cue_plan，不要等全部看完才输出；先处理接下来的 2–3 个窗口，后续由「继续预看」接力。' +
          '不要直接控制播放器，skip_offer 只提案。',
      });
      await load(true);
    } catch (reason: any) {
      setWatchError(reason?.message || String(reason));
    } finally {
      setWatchStarting(false);
    }
  };

  const extendWatch = async (positionS: number) => {
    if (agentBusy) return;
    try {
      await call('fish.agent.chat', {
        text:
          `继续一起看：当前播放到 ${watchClock(positionS)}。不要重复已有打点；` +
          '从当前播放头继续往后滚动预看，优先用 5 秒间隔、每个窗口 150 秒。' +
          '每看完一个窗口立即用 cue_plan append 该窗口的 comment / ask / skip_offer / highlight，再继续下一窗口；' +
          '先补接下来的 2–3 个窗口即可。继续使用同一个 player_id，不要直接控制播放器。',
      });
      await load(true);
    } catch (reason: any) {
      setWatchError(reason?.message || String(reason));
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
            <div className="agent-dev-modes" role="tablist" aria-label="Agent 模式">
              <button
                type="button"
                role="tab"
                aria-selected={mode === 'active'}
                className={mode === 'active' ? 'on' : ''}
                onClick={() => switchMode('active')}
              >
                主动
              </button>
              <button
                type="button"
                role="tab"
                aria-selected={mode === 'chat'}
                className={mode === 'chat' ? 'on' : ''}
                onClick={() => switchMode('chat')}
              >
                对话
              </button>
              <button
                type="button"
                role="tab"
                aria-selected={mode === 'watch'}
                className={mode === 'watch' ? 'on' : ''}
                onClick={() => switchMode('watch')}
              >
                一起看
              </button>
            </div>
            {mode === 'chat' && tokensTotal > 0 ? (
              <span className="agent-dev-usage" title={usageTitle}>
                {formatCount(tokensTotal)} tok · ¥{costCny.toFixed(4)}
              </span>
            ) : null}
            <div className="agent-dev-controls">
              {mode === 'active' ? (
                <>
                  <button
                    type="button"
                    className="agent-dev-icon"
                    title="本轮过程"
                    onClick={() => window.o11a1?.window?.openAgentPanel?.('trace')?.catch?.(() => {})}
                  >
                    <TraceIcon />
                  </button>
                  <button
                    type="button"
                    className="agent-dev-icon"
                    title="发现收件箱"
                    onClick={() => window.o11a1?.window?.openAgentPanel?.('inbox')?.catch?.(() => {})}
                  >
                    <HistoryIcon />
                  </button>
                  <button
                    type="button"
                    className="agent-dev-icon"
                    title="口味记忆"
                    onClick={() => window.o11a1?.window?.openAgentPanel?.('memory')?.catch?.(() => {})}
                  >
                    <MemoryIcon />
                  </button>
                </>
              ) : mode === 'chat' ? (
                <>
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
                </>
              ) : null}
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
              {mode === 'chat' ? (
                <button
                  type="button"
                  className="agent-dev-icon"
                  title="新对话"
                  onClick={resetChat}
                  disabled={agentBusy || switchingChat}
                >
                  <PlusIcon />
                </button>
              ) : null}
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

          {mode === 'chat' ? (
            <>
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
                    <div className="agent-dev-chat-row" key={chat.id}>
                      <button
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
                      <button
                        type="button"
                        className={`agent-dev-chat-delete${deleteConfirmId === chat.id ? ' confirm' : ''}`}
                        title={deleteConfirmId === chat.id ? '再点一次确认删除' : '删除对话'}
                        aria-label={deleteConfirmId === chat.id ? '确认删除对话' : '删除对话'}
                        onPointerDown={(event) => event.stopPropagation()}
                        onClick={(event) => {
                          event.stopPropagation();
                          if (deleteConfirmId === chat.id) {
                            void deleteChat(chat.id);
                            return;
                          }
                          setDeleteConfirmId(chat.id);
                          window.setTimeout(() => {
                            setDeleteConfirmId((current) => (current === chat.id ? '' : current));
                          }, 3000);
                        }}
                        disabled={agentBusy || switchingChat}
                      >
                        {deleteConfirmId === chat.id ? '确认' : <TrashIcon />}
                      </button>
                    </div>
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
                  ['稍后再看', '看看我的稍后再看，按值得看的顺序排列。'],
                  ['我的动态', '看看我关注的人最近发了什么。'],
                  ['整理收藏夹', '帮我审计收藏夹：列出分类和数量，找出重复、失效和长期未分类的视频，先给我整理方案，不要执行。'],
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
            </>
          ) : mode === 'watch' ? (
            <WatchCompanion
              onStart={(raw) => void startWatch(raw)}
              starting={watchStarting}
              startError={watchError}
              agentBusy={agentBusy}
              agentNote={agent?.note || ''}
              agent={agent}
              agentWaiting={agentWaiting}
              systemPrompt={systemPrompt}
              onExtend={(positionS) => void extendWatch(positionS)}
              onOpenChat={() => switchMode('chat')}
            />
          ) : (
            <ActivePane
              snapshot={state?.snapshot}
              findings={findings}
              busy={findingsBusy}
              onStart={() => void startActive()}
              onStop={() => void stopActive()}
              onRefresh={() => void loadFindings()}
              onOpen={openBvid}
              onAsk={askAboutFinding}
              onFeedback={(id, status) => void feedbackFinding(id, status)}
            />
          )}

        </div>

        {toast ? <div className={`toast ${toast.error ? 'toast-error' : ''}`}>{toast.text}</div> : null}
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
            {tools.length ? (
              <div className="agent-dev-tool-list">
                {tools.map((tool) => {
                  const functionSchema = schemaFor(tool.name);
                  return (
                    <div className="agent-tool-row" key={tool.name}>
                      <details className="agent-dev-tool">
                        <summary>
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
