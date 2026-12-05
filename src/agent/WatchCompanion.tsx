import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { call, formatCount } from '../api';
import { AgentTrace } from '../components/AgentTrace';

type WatchBinding = {
  player_id: string;
  bvid: string;
  title: string;
  position_ms: number;
  duration_ms: number;
  paused: boolean;
  updated_at?: number;
};

type WatchCue = {
  id: string;
  player_id: string;
  at_s: number;
  kind: 'comment' | 'ask' | 'skip_offer' | 'highlight' | string;
  text: string;
  start_s: number;
  end_s: number;
  confidence?: number;
  status: string;
};

type PlayerStatus = {
  id?: string;
  open?: boolean;
  playing?: boolean;
  position?: number;
  duration?: number;
  ended?: boolean;
};

function mmss(seconds: number): string {
  const total = Math.max(0, Math.floor(Number(seconds) || 0));
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  return h > 0
    ? `${h}:${String(m).padStart(2, '0')}:${String(s).padStart(2, '0')}`
    : `${String(m).padStart(2, '0')}:${String(s).padStart(2, '0')}`;
}

function cueLabel(kind: string): string {
  if (kind === 'skip_offer') return '跳过提议';
  if (kind === 'ask') return '提问';
  if (kind === 'highlight') return '高能点';
  return '提醒';
}

function cueStatus(status: string): string {
  if (status === 'fired') return '已提示';
  if (status === 'accepted') return '已执行';
  if (status === 'dismissed') return '已忽略';
  if (status === 'expired') return '已过期';
  return '待触发';
}

const KIND_TONE: Record<string, string> = {
  skip_offer: 'skip',
  ask: 'ask',
  highlight: 'highlight',
  comment: 'comment',
};

export function WatchCompanion({
  onStart,
  starting,
  startError,
  agentBusy,
  agentNote,
  agent,
  agentWaiting,
  systemPrompt,
  onExtend,
  onOpenChat,
}: {
  onStart: (raw: string) => void;
  starting: boolean;
  startError: string;
  agentBusy: boolean;
  agentNote: string;
  agent: any;
  agentWaiting: boolean;
  systemPrompt: string;
  onExtend: (positionS: number) => void;
  onOpenChat: () => void;
}) {
  const [draft, setDraft] = useState('');
  const [binding, setBinding] = useState<WatchBinding | null>(null);
  const [cues, setCues] = useState<WatchCue[]>([]);
  const [status, setStatus] = useState<PlayerStatus | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [notice, setNotice] = useState('');
  const lastExtend = useRef(0);
  const sentCues = useRef<Set<string>>(new Set());

  const loadWatch = useCallback(async () => {
    try {
      const state = await call<any>('fish.agent.watch.state');
      setBinding(state?.binding || null);
      setCues(Array.isArray(state?.cues) ? state.cues : []);
    } catch (reason: any) {
      setError(reason?.message || String(reason));
    }
  }, []);

  useEffect(() => {
    void loadWatch();
    const timer = window.setInterval(() => void loadWatch(), 2500);
    return () => window.clearInterval(timer);
  }, [loadWatch]);

  // Give the initial prewatch run room to finish before auto-extension.
  useEffect(() => {
    lastExtend.current = Date.now();
  }, [binding?.player_id]);

  // Mirror the native player's playhead into the engine. The engine never
  // sleeps on a timestamp; this window is the clock that fires the cues.
  useEffect(() => {
    if (!binding) {
      setStatus(null);
      return;
    }
    let alive = true;
    let timer = 0;
    const tick = async () => {
      if (!alive) return;
      try {
        const state = await call<PlayerStatus>('player.status', { playerId: binding.player_id });
        if (!alive) return;
        setStatus(state || null);
        if (state?.open === false) {
          setNotice('播放窗口已关闭');
        } else {
          await call('fish.agent.watch.tick', {
            playerId: binding.player_id,
            position: Number(state?.position || 0),
            duration: Number(state?.duration || 0),
            paused: !state?.playing,
          });
        }
      } catch {
        /* the window may be closing; the next tick retries */
      }
      if (alive) timer = window.setTimeout(tick, 800);
    };
    void tick();
    return () => {
      alive = false;
      window.clearTimeout(timer);
    };
  }, [binding?.player_id]);

  useEffect(() => {
    if (!notice) return;
    const timer = window.setTimeout(() => setNotice(''), 2600);
    return () => window.clearTimeout(timer);
  }, [notice]);

  const positionMs = Number(status?.position ?? binding?.position_ms ?? 0);
  const durationMs = Number(status?.duration ?? binding?.duration_ms ?? 0);
  const positionS = positionMs / 1000;
  const progress = durationMs > 0 ? Math.min(100, (positionMs / durationMs) * 100) : 0;
  const tokensIn = Number(agent?.tokens_in || 0);
  const tokensOut = Number(agent?.tokens_out || 0);
  const tokensCached = Number(agent?.tokens_cached || 0);
  const tokensTotal = tokensIn + tokensOut;
  const costCny = Number(agent?.cost_cny || 0);

  const playerCues = useMemo(
    () => cues.filter((cue) => binding && cue.player_id === binding.player_id),
    [binding, cues],
  );
  const actionable = useMemo(
    () => playerCues
      .filter((cue) => ['pending', 'fired'].includes(cue.status))
      .filter((cue) => cue.at_s * 1000 <= positionMs + 1600)
      .filter((cue) => cue.at_s * 1000 >= positionMs - 20_000)
      .sort((a, b) => a.at_s - b.at_s),
    [playerCues, positionMs],
  );
  const upcoming = useMemo(
    () => playerCues
      .filter((cue) => ['pending', 'fired'].includes(cue.status))
      .filter((cue) => cue.at_s * 1000 > positionMs + 1600)
      .sort((a, b) => a.at_s - b.at_s)
      .slice(0, 5),
    [playerCues, positionMs],
  );

  // Mirror due cues into the native player window. Skip offers become a
  // click-to-seek toast; normal comments just pop in the video and fade.
  useEffect(() => {
    if (!binding) return;
    for (const cue of actionable) {
      if (sentCues.current.has(cue.id)) continue;
      sentCues.current.add(cue.id);
      const text = cue.text;
      void call('player.command', {
        playerId: binding.player_id,
        cmd: 'cue',
        cueId: cue.id,
        kind: cue.kind,
        at: Math.round(cue.at_s * 1000),
        end: Math.round(cue.end_s * 1000),
        value: cue.kind === 'skip_offer' ? Math.round(cue.end_s * 1000) : 0,
        text,
      }).catch(() => {});
      void call('fish.agent.watch.ack', {
        playerId: binding.player_id,
        cueId: cue.id,
        status: 'fired',
      }).catch(() => {});
    }
  }, [actionable, binding?.player_id]);

  // Proactive loop: once the current plan is used up, ask the Agent to extend
  // it from the live playhead. The Agent decides whether there is anything
  // worth adding; the cooldown prevents a stream of duplicate requests.
  useEffect(() => {
    if (!binding || agentBusy || !playerCues.length) return;
    if (upcoming.length > 0) return;
    if (Date.now() - lastExtend.current < 60_000) return;
    if (durationMs > 0 && positionMs >= durationMs - 15_000) return;
    lastExtend.current = Date.now();
    onExtend(positionS);
  }, [agentBusy, binding?.player_id, durationMs, onExtend, playerCues.length, positionMs, positionS, upcoming.length]);

  const ack = async (cue: WatchCue, next: 'accepted' | 'dismissed' | 'expired') => {
    if (!binding) return;
    try {
      const state = await call<any>('fish.agent.watch.ack', {
        playerId: binding.player_id,
        cueId: cue.id,
        status: next,
      });
      setCues(Array.isArray(state?.cues) ? state.cues : []);
    } catch (reason: any) {
      setError(reason?.message || String(reason));
    }
  };

  const skip = async (cue: WatchCue) => {
    if (!binding) return;
    setBusy(true);
    try {
      await call('player.command', {
        playerId: binding.player_id,
        cmd: 'seek',
        value: Math.max(0, Math.round(cue.end_s * 1000)),
      });
      await ack(cue, 'accepted');
      setNotice(`已跳过 ${mmss(cue.start_s)} – ${mmss(cue.end_s)}`);
    } catch (reason: any) {
      setError(reason?.message || String(reason));
    } finally {
      setBusy(false);
    }
  };

  const unbind = async () => {
    setBusy(true);
    try {
      await call('fish.agent.watch.unbind');
      setBinding(null);
      setCues([]);
      setStatus(null);
    } catch (reason: any) {
      setError(reason?.message || String(reason));
    } finally {
      setBusy(false);
    }
  };

  const start = () => {
    const text = draft.trim();
    if (!text) {
      setError('输入 BV 号或视频链接');
      return;
    }
    setError('');
    onStart(text);
  };

  return (
    <section className="agent-watch-page" aria-label="一起看">
      <header className="agent-watch-page-head">
        <div>
          <div className="agent-watch-eyebrow">WATCH TOGETHER</div>
          <h2>一起看</h2>
        </div>
        <div className={`agent-watch-live ${binding ? 'on' : ''}`}>
          <span className="agent-watch-dot" />
          {binding ? (agentBusy ? '预看中' : status?.playing ? '跟随中' : '已暂停') : '未开始'}
        </div>
      </header>

      {!binding ? (
        <div className="agent-watch-start">
          <p>给 Agent 一个视频 ID，它会打开播放器，先替你快速看一遍，再把要说的话、要跳过的位置排进时间轴。</p>
          <div className="agent-watch-inputrow">
            <input
              value={draft}
              onChange={(event) => setDraft(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === 'Enter' && !event.nativeEvent.isComposing) {
                  event.preventDefault();
                  start();
                }
              }}
              placeholder="BV1xxxxxxxxx 或 bilibili.com/video/BV…"
              disabled={starting}
              spellCheck={false}
            />
            <button type="button" className="agent-watch-startbtn" onClick={start} disabled={starting || !draft.trim()}>
              {starting ? '正在打开…' : '开始一起看'}
            </button>
          </div>
          {startError ? <div className="agent-watch-error">{startError}</div> : null}
          {error ? <div className="agent-watch-error">{error}</div> : null}
          <div className="agent-watch-start-note">
            Agent 不会自动暂停或跳转；跳过建议会先弹确认。
            <button type="button" onClick={onOpenChat}>有问题也可以去对话里问</button>
          </div>
        </div>
      ) : (
        <>
          <div className="agent-watch-page-video">
            <div className="agent-watch-page-title">
              <strong title={binding.title}>{binding.title || binding.bvid}</strong>
              <span>{binding.bvid} · {binding.player_id}</span>
            </div>
            <div className="agent-watch-clock">
              <span>{mmss(positionS)}</span>
              <span>{mmss(durationMs / 1000)}</span>
            </div>
            <div className="agent-watch-progress">
              <i style={{ width: `${progress}%` }} />
            </div>
          </div>

          <div className="agent-watch-page-actions">
            <button type="button" className="agent-watch-primary" onClick={() => {
              lastExtend.current = Date.now();
              onExtend(positionS);
            }} disabled={busy || agentBusy}>
              {agentBusy ? agentNote || 'Agent 正在预看…' : '继续预看'}
            </button>
            <button type="button" className="agent-watch-action" onClick={() => void loadWatch()}>刷新</button>
            <button type="button" className="agent-watch-action" onClick={() => void unbind()} disabled={busy}>断开</button>
          </div>

          <div
            className="agent-watch-cost"
            title={`输入 ${tokensIn} · 输出 ${tokensOut} · 缓存命中 ${tokensCached} tokens；按 DeepSeek 官方峰/闲时价格估算`}
          >
            <div className="agent-watch-cost-main">
              <span>本场消耗</span>
              <strong>{formatCount(tokensTotal)} <em>tokens</em></strong>
              <b>¥{costCny.toFixed(4)}</b>
            </div>
            <div className="agent-watch-cost-detail">
              <span>输入 {formatCount(tokensIn)}</span>
              <span>输出 {formatCount(tokensOut)}</span>
              <span>缓存命中 {formatCount(tokensCached)}</span>
              <span className="agent-watch-cost-currency">人民币计价</span>
            </div>
          </div>

          {agentBusy ? (
            <div className="agent-watch-agent-status"><i /><span>{agentNote || 'Agent 正在预看视频，稍后会把打点放进来。'}</span></div>
          ) : null}

          {actionable.length ? (
            <div className="agent-watch-page-cues">
              {actionable.map((cue) => (
                <div className={`agent-watch-cue ${KIND_TONE[cue.kind] || 'comment'}`} key={cue.id}>
                  <div className="agent-watch-cue-head">
                    <span>{cueLabel(cue.kind)}</span>
                    <time>{mmss(cue.at_s)}</time>
                  </div>
                  <p>{cue.text}</p>
                  {cue.kind === 'skip_offer' ? (
                    <div className="agent-watch-cue-actions">
                      <button type="button" onClick={() => void skip(cue)} disabled={busy}>跳过到 {mmss(cue.end_s)}</button>
                      <button type="button" className="ghost" onClick={() => void ack(cue, 'dismissed')}>继续看</button>
                    </div>
                  ) : (
                    <div className="agent-watch-cue-actions">
                      <button type="button" className="ghost" onClick={() => void ack(cue, 'dismissed')}>知道了</button>
                    </div>
                  )}
                </div>
              ))}
            </div>
          ) : null}

          <div className="agent-watch-upcoming">
            <div className="agent-watch-section-head">
              <span>接下来的打点</span>
              {playerCues.length ? (
                <button type="button" onClick={async () => {
                  await call('fish.agent.watch.clear', { playerId: binding.player_id });
                  await loadWatch();
                }}>清除</button>
              ) : null}
            </div>
            {upcoming.length ? upcoming.map((cue) => (
              <div className="agent-watch-row" key={cue.id}>
                <time>{mmss(cue.at_s)}</time>
                <span className={`agent-watch-tag ${KIND_TONE[cue.kind] || 'comment'}`}>{cueLabel(cue.kind)}</span>
                <p>{cue.text}</p>
              </div>
            )) : (
              <div className="agent-watch-hint">
                暂无待触发的打点。Agent 预看后会自动排进来；播放超过当前计划时，它会继续往后补。
              </div>
            )}
          </div>

          <div className="agent-watch-history">
            <div className="agent-watch-section-head">
              <span>打点记录</span>
              <span>{playerCues.length} 条</span>
            </div>
            {playerCues.length ? [...playerCues].sort((a, b) => a.at_s - b.at_s).map((cue) => (
              <div
                className={`agent-watch-history-row${cue.at_s * 1000 < positionMs ? ' past' : ''}${cue.status !== 'pending' ? ` ${cue.status}` : ''}`}
                key={cue.id}
              >
                <time>{mmss(cue.at_s)}</time>
                <span className={`agent-watch-tag ${KIND_TONE[cue.kind] || 'comment'}`}>{cueLabel(cue.kind)}</span>
                <p>{cue.text}</p>
                <em>{cueStatus(cue.status)}</em>
              </div>
            )) : (
              <div className="agent-watch-hint">还没有打点记录。Agent 预看后会边看边从这里追加。</div>
            )}
          </div>

          {agent ? (
            <div className="agent-watch-trace">
              <div className="agent-watch-section-head">
                <span>Agent 过程</span>
                <span className="agent-watch-trace-state">
                  {agent?.state === 'running' ? '正在思考 / 调用工具' : agent?.note || '已完成'}
                </span>
              </div>
              <div className="agent-watch-trace-body">
                <AgentTrace
                  agent={agent}
                  full
                  parked={agentWaiting}
                  systemPrompt={systemPrompt}
                  promptsOpen={false}
                  rawTools
                />
              </div>
            </div>
          ) : null}
        </>
      )}

      {error && binding ? <div className="agent-watch-error">{error}</div> : null}
      {notice ? <div className="agent-watch-notice">{notice}</div> : null}
    </section>
  );
}
