import React, { useCallback, useEffect, useRef, useState } from 'react';
import { call, formatCount } from '../api';
import { AgentTrace } from '../components/AgentTrace';
import { IconList } from '../components/Icons';
import { useApp } from '../context';
import { useToast } from '../hooks';
import { WatchCompanion } from './WatchCompanion';
import type { FishAgent, FishChatList, FishChatMeta, FishState } from '../types';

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

function usageDuration(ms: number): string {
  const value = Math.max(0, Number(ms) || 0);
  if (value <= 0) return '0s';
  if (value < 1_000) return `${Math.round(value)}ms`;
  const seconds = value / 1_000;
  if (seconds < 60) return `${seconds < 10 ? seconds.toFixed(1) : Math.round(seconds)}s`;
  const totalMinutes = Math.floor(seconds / 60);
  const restSeconds = Math.round(seconds % 60);
  if (totalMinutes < 60) {
    return restSeconds ? `${totalMinutes}m ${restSeconds}s` : `${totalMinutes}m`;
  }
  const hours = Math.floor(totalMinutes / 60);
  const minutes = totalMinutes % 60;
  return minutes ? `${hours}h ${minutes}m` : `${hours}h`;
}

function chatElapsed(chat: FishChatMeta): number {
  const span = Math.max(0, Number(chat.updated_at || 0) - Number(chat.created_at || 0)) * 1000;
  return Number(chat.model_ms || 0) > 0 ? Number(chat.model_ms) : span;
}

function chatUsageTitle(chat: FishChatMeta): string {
  const tokensIn = Number(chat.tokens_in || 0);
  const tokensOut = Number(chat.tokens_out || 0);
  const cached = Number(chat.tokens_cached || 0);
  const total = tokensIn + tokensOut;
  return [
    `输入 ${formatCount(tokensIn)}（缓存命中 ${formatCount(cached)} / 未命中 ${formatCount(Math.max(0, tokensIn - cached))}）`,
    `输出 ${formatCount(tokensOut)} · 合计 ${formatCount(total)} tokens`,
    `用时 ${usageDuration(chatElapsed(chat))}${Number(chat.model_ms || 0) > 0 ? '（模型调用累计）' : '（对话跨度）'}`,
    `DeepSeek V4.1 Flash 官网价（峰/闲）估算：¥${Number(chat.cost_cny || 0).toFixed(4)}`,
    '未扣法定节假日。',
  ].join('\n');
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

/// The 主动 tab owns the one-second heartbeat and the single-BV analysis.
/// Paste one BV, click once: the trace starts at the system prompt and shows
/// every tool row, the model's reasoning and the final report.
function ActiveLoopPane({
  snapshot,
  onRefresh,
}: {
  snapshot: any;
  onRefresh: () => void;
}) {
  const [tick, setTick] = useState(0);
  const [lastTick, setLastTick] = useState('');
  const [bvid, setBvid] = useState(() => localStorage.getItem('o11a1:agent-bv') || '');
  const [mode, setMode] = useState<'fast' | 'agent'>(() =>
    localStorage.getItem('o11a1:active-mode') === 'agent' ? 'agent' : 'fast',
  );
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [history, setHistory] = useState<any[]>([]);
  const [historyOpen, setHistoryOpen] = useState(false);
  const [historyBusy, setHistoryBusy] = useState(false);
  const wasRunning = useRef(false);
  useEffect(() => {
    const timer = window.setInterval(() => {
      setTick((value) => value + 1);
      setLastTick(new Date().toLocaleTimeString('zh-CN', { hour12: false }));
    }, 1000);
    return () => window.clearInterval(timer);
  }, []);
  const running = Boolean(snapshot?.active_running);
  const note = String(snapshot?.active_note || '');
  const report = String(snapshot?.active_report || '');
  const activeMode = String(snapshot?.active_mode || '');
  const fastMode = activeMode === 'fast';
  const agent = (snapshot?.active_agent || null) as FishAgent | null;
  const current = Array.isArray(snapshot?.active_current) ? snapshot.active_current : null;
  const tokensIn = Number(agent?.tokens_in || 0);
  const tokensOut = Number(agent?.tokens_out || 0);
  const cost = Number(agent?.cost_cny || 0);

  const loadHistory = useCallback(async () => {
    try {
      const rows = await call<any[]>('fish.agent.active.history', { limit: 1000 });
      setHistory(Array.isArray(rows) ? rows : []);
    } catch {
      /* engine may still be booting */
    }
  }, []);
  useEffect(() => {
    void loadHistory();
  }, [loadHistory]);
  useEffect(() => {
    if (wasRunning.current && !running) void loadHistory();
    wasRunning.current = running;
  }, [running, loadHistory]);

  const chooseMode = (next: 'fast' | 'agent') => {
    if (running) return;
    setMode(next);
    localStorage.setItem('o11a1:active-mode', next);
  };

  const loadRun = async (run: any) => {
    if (running || historyBusy) return;
    setHistoryBusy(true);
    setError('');
    try {
      await call('fish.agent.active.history.load', { id: Number(run.id) });
      if (run.mode === 'fast' || run.mode === 'agent') chooseMode(run.mode);
      if (run.bvid) {
        setBvid(run.bvid);
        localStorage.setItem('o11a1:agent-bv', run.bvid);
      }
      onRefresh();
    } catch (reason: any) {
      setError(reason?.message || String(reason));
    } finally {
      setHistoryBusy(false);
    }
  };

  const start = async () => {
    if (running || busy) return;
    const matched = bvid.trim().match(/BV[0-9A-Za-z]{10}/);
    if (!matched) {
      setError('请输入有效的 BV 号，例如 BV1xx411c7mD');
      return;
    }
    setBusy(true);
    setError('');
    try {
      const id = matched[0];
      setBvid(id);
      localStorage.setItem('o11a1:agent-bv', id);
      await call('fish.agent.active.video.start', { bvid: id, mode });
      onRefresh();
    } catch (reason: any) {
      setError(reason?.message || String(reason));
    } finally {
      setBusy(false);
    }
  };

  const stop = async () => {
    setBusy(true);
    try {
      await call('fish.agent.active.stop');
      onRefresh();
    } catch (reason: any) {
      setError(reason?.message || String(reason));
    } finally {
      setBusy(false);
    }
  };

  const copyReport = () => {
    if (!report) return;
    const pending = navigator.clipboard?.writeText(report);
    if (pending) void pending.catch(() => {});
  };

  return (
    <main className="agent-active">
      <section className="agent-active-control">
        <div className="agent-active-head">
          <span className={`agent-active-dot ${running ? 'on' : ''}`} />
          <span className="agent-active-state">
            {running ? '分析中' : agent ? '已完成' : '循环中'}
          </span>
          <span className="agent-active-note">
            {note || (running ? '准备中…' : '待命 · 每秒 tick 一次')}
          </span>
          <span className="agent-active-tick" aria-label={`已运行 ${tick} 次`}>
            TICK {tick.toString().padStart(4, '0')}
          </span>
        </div>
        <div className="agent-active-meta">
          <span>视频分析</span>
          <span>1000 ms</span>
          <span>{running ? '分析中' : agent ? '上次分析' : '未开始'}</span>
          {agent ? (
            <span>
              输入 {formatCount(tokensIn)} · 输出 {formatCount(tokensOut)} · ¥{cost.toFixed(4)}
            </span>
          ) : null}
          <span className="agent-active-count">上次 {lastTick || '等待第一次 tick'}</span>
        </div>
        <div className="agent-active-config">
          <label className="agent-active-bv">
            BV 号
            <input
              value={bvid}
              disabled={running}
              spellCheck={false}
              placeholder="BV1xx411c7mD"
              onChange={(event) => setBvid(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === 'Enter') void start();
              }}
            />
          </label>
          <button
            type="button"
            className="agent-active-start"
            disabled={running || busy}
            onClick={() => void start()}
          >
            {running ? '分析中…' : mode === 'fast' ? '开始快速分析' : '开始进阶分析'}
          </button>
          {running ? (
            <button
              type="button"
              className="agent-active-stop"
              disabled={busy}
              onClick={() => void stop()}
            >
              停止
            </button>
          ) : null}
        </div>
        <div className="agent-active-modes">
          <button
            type="button"
            className={mode === 'fast' ? 'on' : ''}
            disabled={running}
            onClick={() => chooseMode('fast')}
          >
            快速分析
          </button>
          <button
            type="button"
            className={mode === 'agent' ? 'on' : ''}
            disabled={running}
            onClick={() => chooseMode('agent')}
          >
            进阶分析
          </button>
          <span className="agent-active-mode-note">
            {mode === 'fast'
              ? '一次模型调用：字幕 / 评论 / 弹幕合并，直接出时间推荐列表；信息不够返回空列表。'
              : 'Agent 自己调用工具看细节，适合长视频、纯画面或需要反复查证据的视频。'}
          </span>
        </div>
        {error ? <div className="agent-active-error">{error}</div> : null}
        {running || report ? (
          <div className="agent-active-progress">
            <span>{note || '分析中…'}</span>
            {current ? (
              <span className="agent-active-current">
                《{String(current[1] || current[0])}》
              </span>
            ) : null}
          </div>
        ) : null}
      </section>
      <section className="agent-active-history">
        <button
          type="button"
          className="agent-active-history-toggle"
          onClick={() => {
            if (!historyOpen) void loadHistory();
            setHistoryOpen((value) => !value);
          }}
        >
          <span>历史记录</span>
          <span className="agent-active-history-count">{history.length}</span>
          <span className="agent-active-history-chevron">{historyOpen ? '收起' : '展开'}</span>
        </button>
        {historyOpen ? (
          <div className="agent-active-history-list">
            {history.length ? (
              history.map((run) => {
                const status =
                  run.state === 'empty'
                    ? '材料不足'
                    : run.state === 'error'
                      ? '分析失败'
                      : String(run.verdict || '');
                return (
                  <button
                    type="button"
                    key={run.id}
                    className={`agent-active-history-item ${run.state === 'empty' ? 'empty' : ''}`}
                    disabled={running || historyBusy}
                    onClick={() => void loadRun(run)}
                  >
                    <span className={`agent-active-history-mode ${run.mode === 'agent' ? 'agent' : 'fast'}`}>
                      {run.mode === 'agent' ? '进阶' : '快速'}
                    </span>
                    <span className="agent-active-history-title">{run.title || run.bvid}</span>
                    <span className="agent-active-history-meta">
                      {run.bvid}
                      {run.created_at
                        ? ` · ${new Date(run.created_at * 1000).toLocaleString('zh-CN', {
                            month: 'numeric',
                            day: 'numeric',
                            hour: '2-digit',
                            minute: '2-digit',
                          })}`
                        : ''}
                      {status ? ` · ${status}` : ''}
                    </span>
                  </button>
                );
              })
            ) : (
              <div className="agent-active-history-empty">还没有分析记录。</div>
            )}
          </div>
        ) : null}
      </section>
      <section className="agent-active-findings">
        {agent ? (
          <div className="agent-active-process">
            <div className="agent-active-process-head">
              <span>模型过程</span>
              <span>
                {agent.model || 'deepseek-v4.1-flash'} · 输入 {formatCount(tokensIn)} · 输出{' '}
                {formatCount(tokensOut)} · ¥{cost.toFixed(4)}
              </span>
            </div>
            <div className="agent-trace-body agent-active-trace">
              <AgentTrace
                key={`${agent.bvid || 'video'}-${agent.started_at}`}
                agent={agent}
                systemPrompt={agent.system_prompt}
                userPrompt={agent.user_prompt}
                foldAll
                startAtTop
                full
                rawTools
              />
            </div>
          </div>
        ) : (
          <div className="agent-active-empty">
            <p>{running ? '正在读取视频…' : '输入一个 BV 号，选择快速或进阶分析。'}</p>
            <p>
              快速分析：一次模型调用，把字幕、评论、弹幕合并成时间推荐列表；信息不够返回空列表。
              进阶分析：Agent 自己调用工具看细节，适合长视频、纯画面或需要反复查证据的视频。不会自动播放。
            </p>
          </div>
        )}
        {report && !fastMode ? (
          <div className="agent-active-report">
            <div className="agent-active-report-head">
              <span>{running ? '最终报告（实时更新）' : '最终报告'}</span>
              <button type="button" onClick={copyReport}>复制</button>
            </div>
            <pre>{report}</pre>
          </div>
        ) : null}
      </section>
    </main>
  );
}

/// Shared chrome for the in-page inspector sheets: title, live dot and a close
/// action. No OS window, no remembered bounds.
function PanelFrame({
  title,
  onClose,
  children,
}: {
  title: string;
  onClose: () => void;
  children: React.ReactNode;
}) {
  return (
    <section className="agent-sheet-card" role="dialog" aria-label={title}>
      <header className="agent-sheet-head">
        <span className="agent-dev-dot live" aria-hidden="true" />
        <span className="agent-dev-brand">{title}</span>
        <button type="button" className="agent-dev-icon" title="关闭" onClick={onClose}>
          ×
        </button>
      </header>
      <div className="agent-sheet-body">{children}</div>
    </section>
  );
}

function findingPrompt(finding: any) {
  const title = String(finding?.title || finding?.bvid || '');
  const bvid = String(finding?.bvid || '');
  return `深挖《${title}》（${bvid}）：先判断值不值得看，再用字幕和分段画面给出至少 3 个具体时间点，说明每个点新在哪、能用来做什么。`;
}

function InboxPanel({
  onClose,
  onAsk,
}: {
  onClose: () => void;
  onAsk: (prompt: string) => void;
}) {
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
    onAsk(findingPrompt(finding));
  };
  const visible = findings.filter((finding) => finding?.status !== 'ignored');
  return (
    <PanelFrame title="发现收件箱" onClose={onClose}>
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

function MemoryPanel({ onClose }: { onClose: () => void }) {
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
    <PanelFrame title="口味记忆" onClose={onClose}>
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

function TracePanel({ onClose }: { onClose: () => void }) {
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
    <PanelFrame title="本轮过程" onClose={onClose}>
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

/// Main-app Agent page. This is the former standalone conversation column,
/// now rendered inside the shell: one header, one transcript, one composer,
/// with tools and inspector panels opening as sheets over the page.
export default function AgentPage() {
  return <AgentChat />;
}

/// The Agent conversation column now runs inside the main shell. It is still
/// a single flat column: no page chrome, no helper copy, no empty-state
/// instructions. Window chrome lives on the shell, not here.
function AgentChat() {
  const { toast, show } = useToast();
  const [state, setState] = useState<FishState | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');
  const [chatText, setChatText] = useState('');
  const [sending, setSending] = useState(false);
  const [menuOpen, setMenuOpen] = useState(false);
  const [info, setInfo] = useState<any>(null);
  const [chats, setChats] = useState<FishChatMeta[]>([]);
  const [currentChatId, setCurrentChatId] = useState('');
  const [chatsOpen, setChatsOpen] = useState(false);
  const [switchingChat, setSwitchingChat] = useState(false);
  const [deleteConfirmId, setDeleteConfirmId] = useState('');
  const [panel, setPanel] = useState<'tools' | 'inbox' | 'memory' | 'trace' | null>(null);
  const [mode, setMode] = useState<'active' | 'chat' | 'watch' | 'lake' | 'knowledge'>(() => {
    const saved = localStorage.getItem('o11a1:agent-mode');
    return saved === 'active' || saved === 'watch' || saved === 'lake' || saved === 'knowledge'
      ? saved
      : 'chat';
  });
  const [watchStarting, setWatchStarting] = useState(false);
  const [watchError, setWatchError] = useState('');
  const [posterId, setPosterId] = useState('');
  const autoSelected = useRef(false);
  const inputRef = useRef<HTMLTextAreaElement>(null);

  const load = useCallback(async (quiet = false) => {
    if (!quiet) setLoading(true);
    try {
      setState(await call<FishState>('fish.state'));
      setError('');
    } catch (reason: any) {
      if (!quiet) setError(reason?.message || String(reason));
    } finally {
      if (!quiet) setLoading(false);
    }
  }, []);

  const loadInfo = useCallback(async () => {
    try {
      setInfo(await call('fish.agent.info'));
    } catch {
      /* engine may still be booting; the next load retries */
    }
  }, []);

  const loadChats = useCallback(async () => {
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
  }, [load]);

  // The engine is spawned in parallel, so wait for its socket instead of
  // flashing the connection error for the first second.
  useEffect(() => {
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
  }, [load, loadChats, loadInfo]);

  useEffect(() => {
    const activeJob = Boolean(state?.snapshot?.active_running);
    const posterJob = Boolean(state?.snapshot?.poster?.running);
    const running =
      state?.snapshot?.state === 'Running' ||
      state?.snapshot?.state === 'Waiting' ||
      activeJob ||
      posterJob;
    const timer = setInterval(() => load(true), running ? 1000 : 3000);
    return () => clearInterval(timer);
  }, [
    load,
    state?.snapshot?.state,
    state?.snapshot?.active_running,
    state?.snapshot?.poster?.running,
  ]);

  // No unconditional active.stop: the 主动 tab can now own a legitimate
  // ranking job. A stale patrol from an old build dies with its process.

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
  const posterJob = snapshot?.poster?.job || null;
  const posterJobId = String(posterJob?.id || '');
  const lastPosterNotice = useRef('');
  useEffect(() => {
    if (!posterJobId || posterJobId === lastPosterNotice.current) return;
    lastPosterNotice.current = posterJobId;
    const created = Number(posterJob?.created_at || 0);
    if (created && Date.now() / 1000 - created > 600) return;
    show(`画报已生成：${posterJob?.title || '赛博画报'}`);
  }, [posterJobId, posterJob?.title, posterJob?.created_at, show]);
  const tokensIn = Number(agent?.tokens_in || 0);
  const tokensOut = Number(agent?.tokens_out || 0);
  const tokensCached = Number(agent?.tokens_cached || 0);
  const tokensTotal = tokensIn + tokensOut;
  const costCny = Number(agent?.cost_cny || 0);
  const chatTotals = chats.reduce(
    (totals, chat) => ({
      tokens: totals.tokens + Number(chat.tokens_in || 0) + Number(chat.tokens_out || 0),
      cost: totals.cost + Number(chat.cost_cny || 0),
      elapsed: totals.elapsed + chatElapsed(chat),
    }),
    { tokens: 0, cost: 0, elapsed: 0 },
  );
  const usageTitle = tokensTotal > 0
    ? `本对话累计：输入 ${tokensIn}（缓存命中 ${tokensCached} / 未命中 ${Math.max(0, tokensIn - tokensCached)}） · 输出 ${tokensOut} · 合计 ${tokensTotal} tokens\n按 DeepSeek V4.1 Flash 官网价（峰/闲）估算，未扣法定节假日。`
    : '';
  const name = stateLabel(snapshot?.state);
  const workerAlive = Boolean(snapshot?.worker_alive);
  const isLive = workerAlive && (name === 'Running' || name === 'Waiting');
  const agentWaiting = Boolean(snapshot?.agent_waiting);
  const agentBusy = Boolean(snapshot?.chat_busy || agent?.state === 'running');
  const errorText = stateError(snapshot?.state) || (agent?.state === 'error' ? agent?.note || '' : '');
  const status = mode === 'active'
    ? 'live'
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

  const switchMode = (next: 'active' | 'chat' | 'watch' | 'lake' | 'knowledge') => {
    if (next === 'lake') setPosterId('');
    setMode(next);
    try {
      localStorage.setItem('o11a1:agent-mode', next);
    } catch {
      /* mode still applies for this window */
    }
    setChatsOpen(false);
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



  return (
    <>
      <div className="agent-dev-app agent-dev-embedded">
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
              <button
                type="button"
                role="tab"
                aria-selected={mode === 'lake'}
                className={mode === 'lake' ? 'on' : ''}
                onClick={() => switchMode('lake')}
              >
                画报
              </button>
              <button
                type="button"
                role="tab"
                aria-selected={mode === 'knowledge'}
                className={mode === 'knowledge' ? 'on' : ''}
                onClick={() => switchMode('knowledge')}
              >
                知识库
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
                    onClick={() => setPanel('trace')}
                  >
                    <TraceIcon />
                  </button>
                  <button
                    type="button"
                    className="agent-dev-icon"
                    title="发现收件箱"
                    onClick={() => setPanel('inbox')}
                  >
                    <HistoryIcon />
                  </button>
                  <button
                    type="button"
                    className="agent-dev-icon"
                    title="口味记忆"
                    onClick={() => setPanel('memory')}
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
                  setPanel('tools');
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
              {chats.length ? (
                <div
                  className="agent-dev-chats-summary"
                  title="按每个对话累计的模型调用用时、token 和 DeepSeek 官网价估算"
                >
                  {chats.length} 个对话 · 用时 {usageDuration(chatTotals.elapsed)} ·{' '}
                  {formatCount(chatTotals.tokens)} tok · ¥{chatTotals.cost.toFixed(4)}
                </div>
              ) : null}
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
                        <span className="agent-dev-chat-usage" title={chatUsageTitle(chat)}>
                          {usageDuration(chatElapsed(chat))} ·{' '}
                          {formatCount(Number(chat.tokens_in || 0) + Number(chat.tokens_out || 0))}{' '}
                          tok · ¥{Number(chat.cost_cny || 0).toFixed(4)}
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
                  <AgentTrace key={`agent-${currentChatId || 'live'}`} agent={agent} full parked={agentWaiting} systemPrompt={systemPrompt} rawTools />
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
          ) : mode === 'lake' ? (
            posterId ? (
              <PosterPage id={posterId} onBack={() => setPosterId('')} />
            ) : (
              <LakePane onOpen={(id) => setPosterId(id)} status={snapshot?.poster} />
            )
          ) : mode === 'knowledge' ? (
            <KnowledgePane />
          ) : (
            <ActiveLoopPane
              snapshot={snapshot}
              onRefresh={() => void load(true)}
            />
          )}

        </div>

        {panel ? (
          <div
            className="agent-sheet-backdrop"
            onPointerDown={(event) => {
              if (event.target === event.currentTarget) setPanel(null);
            }}
          >
            {panel === 'inbox' ? (
              <InboxPanel
                onClose={() => setPanel(null)}
                onAsk={(prompt) => {
                  setPanel(null);
                  switchMode('chat');
                  setChatText(prompt);
                  window.setTimeout(() => inputRef.current?.focus(), 0);
                }}
              />
            ) : panel === 'memory' ? (
              <MemoryPanel onClose={() => setPanel(null)} />
            ) : panel === 'trace' ? (
              <TracePanel onClose={() => setPanel(null)} />
            ) : (
              <ToolsPanel onClose={() => setPanel(null)} />
            )}
          </div>
        ) : null}

        {toast ? <div className={`toast ${toast.error ? 'toast-error' : ''}`}>{toast.text}</div> : null}
      </div>
    </>
  );
}

function posterClock(value: number): string {
  const total = Math.max(0, Math.round(Number(value) || 0));
  const m = Math.floor(total / 60);
  const s = total % 60;
  return `${String(m).padStart(2, '0')}:${String(s).padStart(2, '0')}`;
}

function posterDate(value: number): string {
  const seconds = Number(value) || 0;
  if (!seconds) return '';
  return new Date(seconds * 1000).toLocaleDateString('zh-CN', {
    year: 'numeric',
    month: 'long',
    day: 'numeric',
  });
}

function posterMediaUrl(path?: string): string {
  const text = String(path || '').trim();
  if (!text) return '';
  if (/^(?:https?|data|blob|o11a1-media):/i.test(text)) return text;
  const parts = text.replace(/\\/g, '/').split('/');
  return `o11a1-media://local/${parts
    .map((part, index) => (index === 0 ? part : encodeURIComponent(part)))
    .join('/')}`;
}

type PosterBlock = {
  type: 'text' | 'clip' | 'image';
  title?: string;
  text?: string;
  caption?: string;
  path?: string;
  thumb?: string;
  duration_s?: number;
};

type PosterAction = {
  title?: string;
  note?: string;
  items?: string[];
};

type PosterSummary = {
  id: string;
  bvid?: string;
  title?: string;
  author?: string;
  summary?: string;
  cover?: string;
  tags?: string[];
  content_type?: string;
  value_note?: string;
  take?: string;
  created_at?: number;
  block_count?: number;
  clip_count?: number;
  image_count?: number;
};

type PosterFeedback = {
  verdict?: string;
  rating?: number;
  likes?: string[];
  dislikes?: string[];
  comment?: string;
  created_at?: number;
  updated_at?: number;
};

type PosterDetail = PosterSummary & {
  blocks?: PosterBlock[];
  takeaways?: string[];
  actionables?: PosterAction[];
  appreciation?: string;
  next_question?: string;
  next_options?: string[];
  next_choice?: string;
  next_choice_at?: number;
  source_url?: string;
  feedback?: PosterFeedback;
};

const CONTENT_TYPE_LABELS: Record<string, string> = {
  knowledge: '知识',
  recipe: '菜谱',
  game: '游戏',
  story: '故事',
  lifestyle: '生活',
  performance: '欣赏',
  news: '资讯',
  other: '画报',
};

function contentLabel(value?: string): string {
  return CONTENT_TYPE_LABELS[String(value || 'other')] || '画报';
}

const FEEDBACK_VERDICTS = [
  { value: 'like', label: '喜欢' },
  { value: 'neutral', label: '一般' },
  { value: 'dislike', label: '不喜欢' },
];

const FEEDBACK_LIKES = ['有信息量', '观点认同', '讲得清楚', '选题感兴趣'];
const FEEDBACK_DISLIKES = ['太啰嗦', '标题党', '观点不认同', '早就知道'];

function feedbackLabel(verdict?: string): string {
  return FEEDBACK_VERDICTS.find((item) => item.value === verdict)?.label || '未评价';
}

type PosterJobStatus = {
  running?: boolean;
  progress?: number;
  note?: string;
  error?: string;
  job?: PosterSummary | null;
};

function PosterText({ text }: { text?: string }) {
  const parts = String(text || '')
    .split(/\n{2,}/)
    .map((part) => part.trim())
    .filter(Boolean);
  if (!parts.length) return null;
  return (
    <>
      {parts.map((part, index) => (
        <p key={index}>{part}</p>
      ))}
    </>
  );
}

function PosterClip({ block }: { block: PosterBlock }) {
  const [playing, setPlaying] = useState(false);
  const media = posterMediaUrl(block.path);
  const thumb = posterMediaUrl(block.thumb);
  return (
    <figure className="agent-poster-clip">
      <div className="agent-poster-clip-frame">
        {playing && media ? (
          <video
            className="agent-poster-video"
            src={media}
            poster={thumb || undefined}
            controls
            autoPlay
            playsInline
          />
        ) : (
          <button
            type="button"
            className="agent-poster-clip-cover"
            onClick={() => media && setPlaying(true)}
            aria-label="播放关键片段"
          >
            {thumb ? (
              <img src={thumb} alt="" loading="lazy" />
            ) : (
              <span className="agent-poster-clip-blank" />
            )}
            <span className="agent-poster-play" aria-hidden="true">▶</span>
            {block.duration_s ? (
              <span className="agent-poster-duration">{posterClock(block.duration_s)}</span>
            ) : null}
          </button>
        )}
      </div>
      <figcaption>
        {block.title ? <h3>{block.title}</h3> : null}
        {block.text ? <PosterText text={block.text} /> : null}
      </figcaption>
    </figure>
  );
}

function PosterImage({ block }: { block: PosterBlock }) {
  const media = posterMediaUrl(block.path);
  if (!media) return null;
  return (
    <figure className="agent-poster-image">
      <img src={media} alt={block.caption || block.title || '关键画面'} loading="lazy" />
      {block.title || block.caption ? (
        <figcaption>
          {block.title ? <strong>{block.title}</strong> : null}
          {block.caption ? <span>{block.caption}</span> : null}
        </figcaption>
      ) : null}
    </figure>
  );
}

function PosterFeedbackCard({
  poster,
  onSaved,
}: {
  poster: PosterDetail;
  onSaved: (feedback: PosterFeedback) => void;
}) {
  const initial = poster.feedback || {};
  const [verdict, setVerdict] = useState(String(initial.verdict || ''));
  const [rating, setRating] = useState(Number(initial.rating || 0));
  const [likes, setLikes] = useState<string[]>(Array.isArray(initial.likes) ? initial.likes : []);
  const [dislikes, setDislikes] = useState<string[]>(
    Array.isArray(initial.dislikes) ? initial.dislikes : [],
  );
  const [comment, setComment] = useState(String(initial.comment || ''));
  const [saving, setSaving] = useState(false);
  const [notice, setNotice] = useState(
    initial.verdict ? '已记录，可以继续修改。' : '',
  );
  const [error, setError] = useState('');

  const toggle = (setItems: React.Dispatch<React.SetStateAction<string[]>>, tag: string) => {
    setItems((items) =>
      items.includes(tag) ? items.filter((item) => item !== tag) : [...items, tag],
    );
  };

  const submit = async () => {
    if (!verdict || saving) return;
    setSaving(true);
    setError('');
    try {
      const data = await call<{
        feedback?: PosterFeedback;
        facts?: Array<{ title?: string; fact?: string; note?: string }>;
        warnings?: string[];
      }>(
        'poster.feedback',
        {
          id: poster.id,
          verdict,
          rating,
          likes,
          dislikes,
          comment: comment.trim(),
        },
      );
      const feedback = data?.feedback || {
        verdict,
        rating,
        likes,
        dislikes,
        comment: comment.trim(),
        updated_at: Math.floor(Date.now() / 1000),
      };
      onSaved(feedback);
      const warnings = Array.isArray(data?.warnings) ? data.warnings : [];
      const factCount = Array.isArray(data?.facts) ? data.facts.length : 0;
      setNotice(
        warnings.length
          ? `已保存；${warnings.join('；')}`
          : factCount > 0
            ? `已记录，并提取了 ${factCount} 条事实知识，会用于之后的推荐。`
            : '已记录，会用于之后的推荐。',
      );
    } catch (reason: any) {
      setError(reason?.message || String(reason));
    } finally {
      setSaving(false);
    }
  };

  const last = Number(initial.updated_at || 0);
  return (
    <section className="agent-poster-feedback">
      <span className="agent-poster-kicker">评价这份画报</span>
      <h2>这些信息你喜欢吗？</h2>
      <p>你的选择会写进口味记忆，并由模型提取成事实知识放进知识库，用来调整之后的推荐。</p>
      {last > 0 ? (
        <p className="agent-poster-feedback-last">
          上次评价：{feedbackLabel(initial.verdict)}
          {Number(initial.rating || 0) > 0 ? ` · ${initial.rating} 星` : ''} ·{' '}
          {new Date(last * 1000).toLocaleString('zh-CN', { hour12: false })}
        </p>
      ) : null}

      <div className="agent-poster-feedback-verdicts">
        {FEEDBACK_VERDICTS.map((item) => (
          <button
            key={item.value}
            type="button"
            className={verdict === item.value ? 'on' : ''}
            onClick={() => setVerdict(item.value)}
          >
            {item.label}
          </button>
        ))}
      </div>

      <div className="agent-poster-feedback-stars">
        {[1, 2, 3, 4, 5].map((star) => (
          <button
            key={star}
            type="button"
            className={rating >= star ? 'on' : ''}
            aria-label={`${star} 星`}
            onClick={() => setRating(rating === star ? 0 : star)}
          >
            ★
          </button>
        ))}
        <span>{rating > 0 ? `${rating} 星` : '可选评分'}</span>
      </div>

      <div className="agent-poster-feedback-group">
        <span>好在哪里（可多选）</span>
        <div className="agent-poster-feedback-chips">
          {FEEDBACK_LIKES.map((tag) => (
            <button
              key={tag}
              type="button"
              className={likes.includes(tag) ? 'on' : ''}
              onClick={() => toggle(setLikes, tag)}
            >
              {tag}
            </button>
          ))}
        </div>
      </div>

      <div className="agent-poster-feedback-group">
        <span>哪里不好（可多选）</span>
        <div className="agent-poster-feedback-chips">
          {FEEDBACK_DISLIKES.map((tag) => (
            <button
              key={tag}
              type="button"
              className={dislikes.includes(tag) ? 'on' : ''}
              onClick={() => toggle(setDislikes, tag)}
            >
              {tag}
            </button>
          ))}
        </div>
      </div>

      <textarea
        value={comment}
        maxLength={2000}
        placeholder="再说两句：哪些信息有用、哪里不认同、希望以后多推什么…"
        onChange={(event) => setComment(event.target.value)}
      />

      {error ? <div className="agent-lake-error">{error}</div> : null}

      <div className="agent-poster-feedback-foot">
        <button
          type="button"
          className="agent-poster-feedback-submit"
          onClick={() => void submit()}
          disabled={!verdict || saving}
        >
          {saving ? '正在提取知识…' : initial.verdict ? '更新评价' : '保存评价'}
        </button>
        {notice ? <span className="agent-poster-feedback-note">{notice}</span> : null}
      </div>
    </section>
  );
}

function PosterNextQuestion({
  poster,
  onChosen,
}: {
  poster: PosterDetail;
  onChosen: (choice: string) => void;
}) {
  const options = Array.isArray(poster.next_options)
    ? poster.next_options.map((option) => String(option || '').trim()).filter(Boolean)
    : [];
  const [choice, setChoice] = useState(String(poster.next_choice || ''));
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState('');
  if (!poster.next_question || !options.length) return null;

  const choose = async (option: string) => {
    if (saving) return;
    setSaving(true);
    setError('');
    try {
      await call('poster.prefer', { id: poster.id, option });
      setChoice(option);
      onChosen(option);
    } catch (reason: any) {
      setError(reason?.message || String(reason));
    } finally {
      setSaving(false);
    }
  };

  return (
    <section className="agent-poster-next">
      <span className="agent-poster-kicker">下一条推荐</span>
      <h2>{poster.next_question}</h2>
      <div className="agent-poster-next-options">
        {options.map((option) => (
          <button
            key={option}
            type="button"
            className={choice === option ? 'on' : ''}
            onClick={() => void choose(option)}
            disabled={saving}
          >
            {option}
          </button>
        ))}
      </div>
      {choice ? (
        <p className="agent-poster-next-note">已记录：{choice}。下一条会参考这个方向。</p>
      ) : null}
      {error ? <div className="agent-lake-error">{error}</div> : null}
    </section>
  );
}

function PosterPage({ id, onBack }: { id: string; onBack: () => void }) {
  const [poster, setPoster] = useState<PosterDetail | null>(null);
  const [error, setError] = useState('');
  const [loading, setLoading] = useState(true);

  useEffect(() => {
    let alive = true;
    setLoading(true);
    setError('');
    call<PosterDetail>('poster.get', { id })
      .then((data) => {
        if (alive) setPoster(data);
      })
      .catch((reason: any) => {
        if (alive) setError(reason?.message || String(reason));
      })
      .finally(() => {
        if (alive) setLoading(false);
      });
    return () => {
      alive = false;
    };
  }, [id]);

  const blocks = Array.isArray(poster?.blocks) ? poster.blocks : [];
  const clips = blocks.filter((block) => block.type === 'clip').length;
  const images = blocks.filter((block) => block.type === 'image').length;
  const takeaways = Array.isArray(poster?.takeaways)
    ? poster.takeaways.map((item) => String(item || '').trim()).filter(Boolean)
    : [];
  const actionables = Array.isArray(poster?.actionables)
    ? poster.actionables.filter((item) => item && (item.title || item.note || item.items?.length))
    : [];
  const appreciation = String(poster?.appreciation || '').trim();

  return (
    <main className="agent-poster">
      <div className="agent-poster-nav">
        <button type="button" className="agent-poster-back" onClick={onBack}>
          ← 返回画报
        </button>
        {poster?.source_url ? (
          <a className="agent-poster-source" href={poster.source_url} target="_blank" rel="noreferrer">
            原视频
          </a>
        ) : null}
      </div>

      {loading ? (
        <div className="agent-poster-loading">正在打开画报…</div>
      ) : error ? (
        <div className="agent-lake-error">{error}</div>
      ) : poster ? (
        <article className="agent-poster-sheet">
          {poster.cover ? (
            <img className="agent-poster-hero" src={posterMediaUrl(poster.cover)} alt="" />
          ) : (
            <div className="agent-poster-hero agent-poster-hero-empty" />
          )}
          <header className="agent-poster-head">
            <div className="agent-poster-type-row">
              <span className="agent-poster-kicker">赛博画报</span>
              <span className="agent-poster-type">{contentLabel(poster.content_type)}</span>
            </div>
            <h1>{poster.title || '未命名画报'}</h1>
            <p className="agent-poster-byline">
              {[
                poster.author,
                posterDate(Number(poster.created_at || 0)),
                clips ? `${clips} 段视频` : '',
                images ? `${images} 张图` : '',
              ]
                .filter(Boolean)
                .join(' · ')}
            </p>
            {poster.value_note ? <p className="agent-poster-value-note">{poster.value_note}</p> : null}
            {poster.summary ? <p className="agent-poster-summary">{poster.summary}</p> : null}
            {poster.take ? <blockquote className="agent-poster-take">{poster.take}</blockquote> : null}
            {poster.tags?.length ? (
              <div className="agent-poster-tags">
                {poster.tags.map((tag, index) => (
                  <span key={`${tag}-${index}`}>{tag}</span>
                ))}
              </div>
            ) : null}
          </header>

          {takeaways.length ? (
            <section className="agent-poster-takeaways">
              <span className="agent-poster-kicker">关键收获</span>
              <ul>
                {takeaways.map((item, index) => (
                  <li key={`takeaway-${index}`}>{item}</li>
                ))}
              </ul>
            </section>
          ) : null}

          {actionables.length ? (
            <section className="agent-poster-actionables">
              <span className="agent-poster-kicker">直接可用</span>
              {actionables.map((action, index) => (
                <div className="agent-poster-actionable" key={`actionable-${index}`}>
                  <h3>{action.title || '操作清单'}</h3>
                  {action.note ? <p>{action.note}</p> : null}
                  {action.items?.length ? (
                    <ol>
                      {action.items.map((item, itemIndex) => (
                        <li key={`actionable-${index}-${itemIndex}`}>{item}</li>
                      ))}
                    </ol>
                  ) : null}
                </div>
              ))}
            </section>
          ) : null}

          {appreciation ? (
            <section className="agent-poster-appreciation">
              <span className="agent-poster-kicker">欣赏提示</span>
              <p>{appreciation}</p>
            </section>
          ) : null}

          <div className="agent-poster-body">
            {blocks.map((block, index) => {
              if (block.type === 'clip') {
                return <PosterClip key={`block-${index}`} block={block} />;
              }
              if (block.type === 'image') {
                return <PosterImage key={`block-${index}`} block={block} />;
              }
              return (
                <section className="agent-poster-text" key={`block-${index}`}>
                  {block.title ? <h2>{block.title}</h2> : null}
                  <PosterText text={block.text} />
                </section>
              );
            })}
          </div>
          <PosterFeedbackCard
            key={poster.id}
            poster={poster}
            onSaved={(feedback) =>
              setPoster((current) => (current ? { ...current, feedback } : current))
            }
          />
          <PosterNextQuestion
            poster={poster}
            onChosen={(choice) =>
              setPoster((current) => (current ? { ...current, next_choice: choice } : current))
            }
          />
        </article>
      ) : null}
    </main>
  );
}

function LakePane({ onOpen, status }: { onOpen: (id: string) => void; status?: PosterJobStatus }) {
  const { show } = useToast();
  const [posters, setPosters] = useState<PosterSummary[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');
  const [deleteId, setDeleteId] = useState('');
  const [liveJob, setLiveJob] = useState<PosterJobStatus>({});
  const job = liveJob.running
    ? liveJob
    : status?.running
      ? status
      : liveJob.error
        ? liveJob
        : status || liveJob;

  const load = useCallback(async (quiet = false) => {
    if (!quiet) setLoading(true);
    try {
      const data = await call<PosterSummary[]>('poster.list');
      setPosters(Array.isArray(data) ? data : []);
      setError('');
    } catch (reason: any) {
      if (!quiet) setError(reason?.message || String(reason));
    } finally {
      if (!quiet) setLoading(false);
    }
    try {
      const live = await call<PosterJobStatus>('poster.status');
      setLiveJob(live || {});
    } catch {
      /* the snapshot fallback can still show the banner */
    }
  }, []);

  useEffect(() => {
    void load();
    const timer = window.setInterval(() => void load(true), 3000);
    return () => window.clearInterval(timer);
  }, [load]);

  const cancel = async () => {
    try {
      await call('poster.cancel');
      await load(true);
    } catch (reason: any) {
      show(reason?.message || String(reason), true);
    }
  };

  const remove = async (poster: PosterSummary) => {
    if (deleteId !== poster.id) {
      setDeleteId(poster.id);
      window.setTimeout(() => setDeleteId((current) => (current === poster.id ? '' : current)), 3000);
      return;
    }
    try {
      await call('poster.delete', { id: poster.id });
      setDeleteId('');
      await load(true);
    } catch (reason: any) {
      show(reason?.message || String(reason), true);
    }
  };

  return (
    <main className="agent-lake">
      <section className="agent-lake-head">
        <div>
          <h2>画报</h2>
          <p>Agent 把视频整理成画报收在这里。每份画报单独成页：文字总结里穿插可播放的关键片段和关键画面。</p>
        </div>
        <span className="agent-lake-count">{posters.length} 份</span>
      </section>

      {error ? <div className="agent-lake-error">{error}</div> : null}

      {job.running ? (
        <section className="agent-poster-job">
          <div className="agent-poster-job-head">
            <span>正在生成画报</span>
            <span>{Math.round(Number(job.progress || 0))}%</span>
          </div>
          <div className="agent-poster-job-bar">
            <i style={{ width: `${Math.max(2, Math.min(100, Number(job.progress || 0)))}%` }} />
          </div>
          <div className="agent-poster-job-foot">
            <span>{job.note || '准备素材…'}</span>
            <button type="button" onClick={() => void cancel()}>取消</button>
          </div>
        </section>
      ) : job.error ? (
        <div className="agent-lake-error">{job.error}</div>
      ) : null}

      <section className="agent-lake-list">
        <div className="agent-lake-section-head">
          <span>画报</span>
          <span>{loading ? '读取中…' : `${posters.length} 份`}</span>
        </div>
        {posters.length ? (
          <div className="agent-poster-cards">
            {posters.map((poster) => (
              <article className="agent-poster-card" key={poster.id}>
                <button type="button" className="agent-poster-card-main" onClick={() => onOpen(poster.id)}>
                  <span className="agent-poster-card-cover">
                    {poster.cover ? <img src={posterMediaUrl(poster.cover)} alt="" loading="lazy" /> : null}
                  </span>
                  <span className="agent-poster-card-copy">
                    <span className="agent-poster-card-kicker">
                      {contentLabel(poster.content_type)}
                      {poster.clip_count ? ` · ${poster.clip_count} 段视频` : ''}
                      {poster.image_count ? ` · ${poster.image_count} 张图` : ''}
                    </span>
                    <strong>{poster.title || '未命名画报'}</strong>
                    {poster.value_note || poster.summary ? (
                      <span className="agent-poster-card-summary">
                        {poster.value_note || poster.summary}
                      </span>
                    ) : null}
                    <span className="agent-poster-card-meta">
                      {[poster.author, posterDate(Number(poster.created_at || 0))].filter(Boolean).join(' · ')}
                    </span>
                  </span>
                </button>
                <button
                  type="button"
                  className={`agent-poster-delete${deleteId === poster.id ? ' confirm' : ''}`}
                  title={deleteId === poster.id ? '确认删除' : '删除画报'}
                  onClick={() => void remove(poster)}
                >
                  {deleteId === poster.id ? '确认' : <TrashIcon />}
                </button>
              </article>
            ))}
          </div>
        ) : (
          <div className="agent-lake-empty">
            <p>还没有画报。</p>
            <p>在对话里让 Agent 把这个视频做成画报，文字总结和关键片段会自动收进来。</p>
          </div>
        )}
      </section>
    </main>
  );
}

function knowledgeValue(value: any): any {
  if (typeof value !== 'string') return value;
  const text = value.trim();
  if (
    (text.startsWith('{') && text.endsWith('}')) ||
    (text.startsWith('[') && text.endsWith(']'))
  ) {
    try {
      return JSON.parse(text);
    } catch {
      return value;
    }
  }
  return value;
}

function KnowledgeValueView({ value, depth = 0 }: { value: any; depth?: number }) {
  if (depth > 6) return <span className="agent-knowledge-scalar">…</span>;
  if (value === null || value === undefined) {
    return <span className="agent-knowledge-scalar">空</span>;
  }
  if (typeof value === 'string') {
    return <div className="agent-knowledge-text">{value}</div>;
  }
  if (typeof value === 'number' || typeof value === 'boolean') {
    return <span className="agent-knowledge-scalar">{String(value)}</span>;
  }
  if (Array.isArray(value)) {
    return (
      <ul className="agent-knowledge-array">
        {value.map((item, index) => (
          <li key={index}>
            <KnowledgeValueView value={item} depth={depth + 1} />
          </li>
        ))}
      </ul>
    );
  }
  return (
    <div className="agent-knowledge-object">
      {Object.entries(value).map(([key, item]) => (
        <div className="agent-knowledge-row" key={key}>
          <span className="agent-knowledge-field">{key}</span>
          <div className="agent-knowledge-value">
            <KnowledgeValueView value={item} depth={depth + 1} />
          </div>
        </div>
      ))}
    </div>
  );
}

type KnowledgeFactView = {
  title: string;
  fact: string;
  note: string;
  posterTitle: string;
};

/// Poster feedback is stored as extracted facts (`type: "fact"`). Render those
/// as title + fact + note cards; older entries still use the generic JSON view.
function knowledgeFact(value: any): KnowledgeFactView | null {
  if (!value || typeof value !== 'object' || value.type !== 'fact') return null;
  const title = String(value.title || '').trim();
  const fact = String(value.fact || '').trim();
  if (!title && !fact) return null;
  return {
    title,
    fact,
    note: String(value.note || '').trim(),
    posterTitle: String(value.poster_title || '').trim(),
  };
}

/// 养鱼 › 知识库: a read-only, parsed view of the JSON knowledge file. The
/// Agent owns add/update/delete; this page never exposes raw JSON.
function KnowledgePane() {
  const [items, setItems] = useState<any[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');
  const [filter, setFilter] = useState('');

  const load = useCallback(async (quiet = false) => {
    if (!quiet) setLoading(true);
    try {
      const data = await call<any[]>('knowledge.list');
      setItems(Array.isArray(data) ? data : []);
      setError('');
    } catch (reason: any) {
      if (!quiet) setError(reason?.message || String(reason));
    } finally {
      if (!quiet) setLoading(false);
    }
  }, []);

  useEffect(() => {
    void load();
    const timer = window.setInterval(() => void load(true), 5000);
    return () => window.clearInterval(timer);
  }, [load]);

  const term = filter.trim().toLowerCase();
  const visible = term
    ? items.filter((item) => {
        if (String(item.key || '').toLowerCase().includes(term)) return true;
        try {
          return JSON.stringify(item.value || '').toLowerCase().includes(term);
        } catch {
          return false;
        }
      })
    : items;

  return (
    <main className="agent-knowledge">
      <section className="agent-lake-head">
        <div>
          <h2>知识库</h2>
          <p>Agent 维护的事实知识；每条显示标题、事实和注释。</p>
        </div>
        <span className="agent-lake-count">{items.length} 条</span>
      </section>

      <section className="agent-knowledge-toolbar">
        <input
          className="input"
          value={filter}
          placeholder="按标题、事实或内容筛选…"
          onChange={(event) => setFilter(event.target.value)}
        />
        <button type="button" onClick={() => void load()}>
          {loading ? '刷新中…' : '刷新'}
        </button>
      </section>

      {error ? <div className="agent-lake-error">{error}</div> : null}

      <section className="agent-knowledge-list">
        {visible.length ? (
          visible.map((item) => {
            const fact = knowledgeFact(item.value);
            const updated = item.updated_at
              ? new Date(Number(item.updated_at) * 1000).toLocaleString('zh-CN', {
                  hour12: false,
                })
              : '';
            if (fact) {
              return (
                <article className="agent-knowledge-card agent-knowledge-fact" key={item.key}>
                  <header>
                    <span className="agent-knowledge-fact-kicker">事实知识</span>
                    <span>{updated}</span>
                  </header>
                  <h3>{fact.title || fact.fact}</h3>
                  {fact.title && fact.fact ? <p>{fact.fact}</p> : null}
                  {fact.note ? <div className="agent-knowledge-fact-note">{fact.note}</div> : null}
                  {fact.posterTitle ? (
                    <span className="agent-knowledge-fact-source">来源：{fact.posterTitle}</span>
                  ) : null}
                </article>
              );
            }
            return (
              <article className="agent-knowledge-card" key={item.key}>
                <header>
                  <code>{item.key}</code>
                  <span>{updated}</span>
                </header>
                <div className="agent-knowledge-body">
                  <KnowledgeValueView value={knowledgeValue(item.value)} />
                </div>
              </article>
            );
          })
        ) : (
          <div className="agent-lake-empty">
            <p>{term ? '没有匹配的知识。' : '知识库还是空的。'}</p>
            <p>{term ? '换个关键词试试。' : '让 Agent 用 knowledge_add 新增第一条知识。'}</p>
          </div>
        )}
      </section>
    </main>
  );
}

/// In-page tool catalogue and the only remaining Agent settings surface.
/// The old standalone tools window and Settings tab are gone; the API key,
/// model, and tool schemas now live in the same sheet opened from the header.
function ToolsPanel({ onClose }: { onClose: () => void }) {
  const [info, setInfo] = useState<any>(null);
  const [error, setError] = useState('');

  useEffect(() => {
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

  const tools: any[] = Array.isArray(info?.tools) ? info.tools : [];
  const schema: any[] = Array.isArray(info?.schema) ? info.schema : [];
  const schemaFor = (name: string) => schema.find((item) => item?.function?.name === name)?.function;

  return (
    <PanelFrame title="工具与设置" onClose={onClose}>
      <div className="agent-tools-body">
        <AgentSettings />
        <div className="agent-tools-section">
          <div className="agent-tools-section-head">
            <span>工具</span>
            <span>{tools.length ? `${tools.length} 个` : error || '读取中…'}</span>
          </div>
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
          ) : null}
        </div>
      </div>
    </PanelFrame>
  );
}

function AgentSettings() {
  const { settings, saveSettings, toast } = useApp();
  const [key, setKey] = useState('');
  const [saving, setSaving] = useState(false);
  const [keySet, setKeySet] = useState(false);

  useEffect(() => {
    let alive = true;
    call<any>('fish.state')
      .then((data) => {
        if (!alive) return;
        setKeySet(Boolean(data?.settings?.deepseek_key_set));
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, []);

  const saveKey = async () => {
    const value = key.trim();
    if (!value || saving) return;
    setSaving(true);
    try {
      await saveSettings({ deepseek_key: value });
      setKey('');
      setKeySet(true);
      toast('Key 已保存');
    } catch (reason: any) {
      toast(reason?.message || String(reason), true);
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="agent-settings">
      <div className="agent-tools-section-head"><span>Agent 设置</span><span>只保存在本机</span></div>
      <label className="agent-settings-row">
        <span>OpenCode Go API Key</span>
        <div className="agent-settings-line">
          <input
            type="password"
            className="input"
            value={key}
            placeholder={keySet ? '已设置（留空保持）' : 'oc_s…'}
            onChange={(event) => setKey(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === 'Enter') void saveKey();
            }}
          />
          <button type="button" className="btn sm primary" disabled={!key.trim() || saving} onClick={() => void saveKey()}>
            {saving ? '保存中…' : '保存'}
          </button>
        </div>
      </label>
      <label className="agent-settings-row">
        <span>模型</span>
        <select
          className="select"
          value={settings.fish_model || 'deepseek-v4.1-flash'}
          onChange={(event) => void saveSettings({ fish_model: event.target.value })}
        >
          <option value="deepseek-v4.1-flash">deepseek-v4.1-flash</option>
        </select>
      </label>
    </div>
  );
}
