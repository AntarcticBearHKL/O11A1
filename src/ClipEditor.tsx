import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { call } from './api';

type PlayerSnapshot = {
  id?: string;
  open?: boolean;
  playing?: boolean;
  position?: number;
  duration?: number;
  clipExporting?: boolean;
  clipProgress?: number;
  clipStatus?: string;
  clipSaved?: string;
  clipStartFrame?: string;
  clipEndFrame?: string;
  interp?: number;
  enhance?: number;
};

type NativePlayer = {
  playerId: string;
  bvid?: string;
  title?: string;
  cid?: number;
  cover?: string;
};

type Settings = {
  theme?: number;
  interp_mode?: number;
  interp_hz?: number;
  player_enhance?: number;
};

const RESOLUTIONS = [0, 2160, 1080, 720, 480];
const FPSS = [24, 30, 60, 120];
const RESOLUTION_LABELS = ['原始', '2160P', '1080P', '720P', '480P'];
const SCOPES = ['全部', '滚动', '顶部', '底部'];

function fmt(ms: number): string {
  const value = Math.max(0, Math.round(Number(ms) || 0));
  const hours = Math.floor(value / 3_600_000);
  const minutes = Math.floor((value % 3_600_000) / 60_000);
  const seconds = Math.floor((value % 60_000) / 1000);
  const millis = value % 1000;
  const base = `${String(minutes).padStart(2, '0')}:${String(seconds).padStart(2, '0')}.${String(millis).padStart(3, '0')}`;
  return hours > 0 ? `${hours}:${base}` : base;
}

function fmtShort(ms: number): string {
  const value = Math.max(0, Math.round(Number(ms) || 0));
  const minutes = Math.floor(value / 60_000);
  const seconds = Math.floor((value % 60_000) / 1000);
  return `${String(minutes).padStart(2, '0')}:${String(seconds).padStart(2, '0')}.${Math.floor((value % 1000) / 100)}`;
}

function parseTime(text: string): number | null {
  const clean = text.trim();
  if (!clean) return null;
  if (/^\d+(?:\.\d+)?$/.test(clean)) return Math.round(Number(clean) * 1000);
  const parts = clean.split(':').map(Number);
  if (parts.some((part) => !Number.isFinite(part) || part < 0)) return null;
  if (parts.length === 2) return Math.round((parts[0] * 60 + parts[1]) * 1000);
  if (parts.length === 3) return Math.round((parts[0] * 3600 + parts[1] * 60 + parts[2]) * 1000);
  return null;
}

function clamp(value: number, min: number, max: number): number {
  return Math.max(min, Math.min(max, value));
}

function near(value: number, target: number, slop: number): boolean {
  return Math.abs(value - target) <= slop;
}

function frameUrl(path: string): string {
  const text = String(path || '').trim();
  if (!text) return '';
  if (/^(?:https?|data|blob|o11a1-media):/i.test(text)) return text;
  const parts = text.replace(/\\/g, '/').split('/');
  return `o11a1-media://local/${parts
    .map((part, index) => (index === 0 ? part : encodeURIComponent(part)))
    .join('/')}`;
}

export default function ClipEditor() {
  const hash = window.location.hash || '';
  const playerId = useMemo(() => {
    const query = hash.includes('?') ? hash.slice(hash.indexOf('?') + 1) : '';
    return new URLSearchParams(query).get('playerId') || '';
  }, [hash]);

  const [snapshot, setSnapshot] = useState<PlayerSnapshot>({});
  const [info, setInfo] = useState<NativePlayer | null>(null);
  const [settings, setSettings] = useState<Settings>({});
  const [startMs, setStartMs] = useState(0);
  const [endMs, setEndMs] = useState(15_000);
  const [startFrame, setStartFrame] = useState('');
  const [endFrame, setEndFrame] = useState('');
  const [startFrameBusy, setStartFrameBusy] = useState(false);
  const [endFrameBusy, setEndFrameBusy] = useState(false);
  const [zoom, setZoom] = useState(1);
  const [viewStart, setViewStart] = useState(0);
  const [dragMs, setDragMs] = useState<number | null>(null);
  const [error, setError] = useState('');
  const [resolution, setResolution] = useState(0);
  const [interp, setInterp] = useState(true);
  const [fps, setFps] = useState(120);
  const [danmaku, setDanmaku] = useState(true);
  const [scope, setScope] = useState(0);
  const [danmakuPercent, setDanmakuPercent] = useState(100);
  const [enhance, setEnhance] = useState(0);
  const [format, setFormat] = useState<'mp4' | 'gif' | 'webm'>('mp4');
  const [algorithm, setAlgorithm] = useState(0);
  const [quality, setQuality] = useState(1);
  const [startText, setStartText] = useState('00:00.000');
  const [endText, setEndText] = useState('00:15.000');
  const initialized = useRef(false);
  const timelineRef = useRef<HTMLDivElement>(null);
  const dragRef = useRef<{ mode: 'start' | 'end' | 'select'; anchor: number; moved: boolean } | null>(null);
  const seekTimer = useRef<number | null>(null);

  const duration = Math.max(1, Number(snapshot.duration || 0));
  const position = Number(snapshot.position || 0);
  const viewMs = Math.max(500, duration / zoom);
  const viewMax = Math.max(0, duration - viewMs);
  const currentViewStart = clamp(viewStart, 0, viewMax);

  const cmd = useCallback(
    (command: string, value?: any) => {
      if (!playerId) return Promise.resolve(null);
      return (window as any).o11a1?.player?.commandFor?.(playerId, command, value) ?? Promise.resolve(null);
    },
    [playerId],
  );

  const focusVideo = () => {
    void cmd('focus').catch(() => {});
  };

  useEffect(() => {
    if (!playerId) {
      setError('没有收到播放器标识，无法打开剪辑窗口。');
      return;
    }
    let alive = true;
    const loadInfo = async () => {
      try {
        const rows = await (window as any).o11a1?.player?.nativeList?.();
        const row = (Array.isArray(rows) ? rows : []).find((item: NativePlayer) => item.playerId === playerId);
        if (alive && row) setInfo(row);
      } catch {
        /* player may still be opening */
      }
    };
    const loadSettings = async () => {
      try {
        const value = await call<Settings>('settings.get');
        if (alive) setSettings(value || {});
      } catch {
        /* keep light theme */
      }
    };
    void loadInfo();
    void loadSettings();
    const infoTimer = window.setInterval(loadInfo, 1500);
    return () => {
      alive = false;
      window.clearInterval(infoTimer);
    };
  }, [playerId]);

  useEffect(() => {
    if (settings.theme === 2) document.documentElement.dataset.theme = 'dark';
    else document.documentElement.dataset.theme = 'light';
  }, [settings.theme]);

  useEffect(() => {
    if (!settings.interp_mode) return;
    const target = Number(settings.interp_hz || 60) || 60;
    const nearest = FPSS.reduce((a, b) => (Math.abs(b - target) < Math.abs(a - target) ? b : a), 30);
    setFps(nearest);
    setInterp(true);
    setEnhance(Number(settings.player_enhance || 0) || 0);
  }, [settings.interp_mode, settings.interp_hz, settings.player_enhance]);

  useEffect(() => {
    if (!playerId) return;
    let alive = true;
    const poll = async () => {
      try {
        const value = await call<PlayerSnapshot>('player.status', { playerId });
        if (alive && value) setSnapshot(value);
      } catch {
        /* player may be closing */
      }
    };
    void poll();
    const timer = window.setInterval(poll, 350);
    return () => {
      alive = false;
      window.clearInterval(timer);
    };
  }, [playerId]);

  useEffect(() => {
    if (!snapshot.duration || initialized.current) return;
    initialized.current = true;
    const total = snapshot.duration;
    const begin = clamp(Number(snapshot.position || 0), 0, Math.max(0, total - 500));
    const finish = Math.min(begin + 15_000, total);
    setStartMs(begin);
    setEndMs(Math.max(begin + 500, finish));
    setStartText(fmt(begin));
    setEndText(fmt(finish));
    setViewStart(clamp(begin - 5000, 0, Math.max(0, total - total / zoom)));
  }, [snapshot.duration, snapshot.position, zoom]);

  // The editor never plays video; it asks the player for one still at each
  // edge. A short debounce keeps a drag from spawning one ffmpeg per pixel.
  useEffect(() => {
    if (!playerId || !snapshot.duration) return;
    setStartFrameBusy(true);
    const timer = window.setTimeout(() => {
      void cmd('frame_start', Math.round(startMs)).catch(() => setStartFrameBusy(false));
    }, 240);
    return () => window.clearTimeout(timer);
  }, [playerId, snapshot.duration, startMs, cmd]);

  useEffect(() => {
    if (!playerId || !snapshot.duration) return;
    setEndFrameBusy(true);
    const timer = window.setTimeout(() => {
      void cmd('frame_end', Math.round(endMs)).catch(() => setEndFrameBusy(false));
    }, 240);
    return () => window.clearTimeout(timer);
  }, [playerId, snapshot.duration, endMs, cmd]);

  useEffect(() => {
    const path = String(snapshot.clipStartFrame || '');
    if (!path) return;
    setStartFrame(path);
    setStartFrameBusy(false);
  }, [snapshot.clipStartFrame]);

  useEffect(() => {
    const path = String(snapshot.clipEndFrame || '');
    if (!path) return;
    setEndFrame(path);
    setEndFrameBusy(false);
  }, [snapshot.clipEndFrame]);

  // A failed seek has no path to report; stop the badge after a while instead
  // of leaving the card spinning forever.
  useEffect(() => {
    const timer = window.setTimeout(() => setStartFrameBusy(false), 15_000);
    return () => window.clearTimeout(timer);
  }, [startMs]);
  useEffect(() => {
    const timer = window.setTimeout(() => setEndFrameBusy(false), 15_000);
    return () => window.clearTimeout(timer);
  }, [endMs]);

  useEffect(() => {
    if (!duration) return;
    if (position < currentViewStart || position > currentViewStart + viewMs) {
      setViewStart(clamp(position - viewMs / 2, 0, viewMax));
    }
  }, [position, duration, currentViewStart, viewMs, viewMax]);

  useEffect(() => {
    setStartText(fmt(startMs));
  }, [startMs]);
  useEffect(() => {
    setEndText(fmt(endMs));
  }, [endMs]);

  const setRange = (start: number, end: number, seek = false) => {
    const total = duration;
    const a = clamp(Math.min(start, end), 0, Math.max(0, total - 500));
    const b = clamp(Math.max(start, end), a + 500, total);
    setStartMs(a);
    setEndMs(b);
    if (seek) {
      void cmd('seek', a).catch(() => {});
    }
  };

  const setStartAt = (value: number) => {
    setRange(value, Math.max(value + 500, endMs), true);
  };
  const setEndAt = (value: number) => {
    setRange(Math.min(startMs, value - 500), value, true);
  };

  const setStartFromPlayhead = () => setStartAt(position);
  const setEndFromPlayhead = () => setEndAt(position);

  const applyStartText = () => {
    const value = parseTime(startText);
    if (value === null) {
      setStartText(fmt(startMs));
      return;
    }
    setStartAt(value);
  };
  const applyEndText = () => {
    const value = parseTime(endText);
    if (value === null) {
      setEndText(fmt(endMs));
      return;
    }
    setEndAt(value);
  };

  const seekSoon = (value: number) => {
    setDragMs(value);
    if (seekTimer.current) window.clearTimeout(seekTimer.current);
    seekTimer.current = window.setTimeout(() => {
      seekTimer.current = null;
      setDragMs(null);
      void cmd('seek', value).catch(() => {});
    }, 180);
  };

  const requestExport = async () => {
    if (!playerId) return;
    setError('');
    try {
      await cmd('clip', {
        start_ms: startMs,
        end_ms: endMs,
        resolution,
        fps,
        interpolate: interp,
        danmaku,
        danmaku_scope: scope,
        danmaku_percent: danmakuPercent,
        enhance,
        format,
        algorithm,
        quality,
      });
    } catch (reason: any) {
      setError(reason?.message || String(reason));
    }
  };

  const cancelExport = async () => {
    try {
      await cmd('clip_cancel');
    } catch (reason: any) {
      setError(reason?.message || String(reason));
    }
  };

  const onTimelinePointerDown = (event: React.PointerEvent<HTMLDivElement>) => {
    event.currentTarget.setPointerCapture(event.pointerId);
    const rect = event.currentTarget.getBoundingClientRect();
    const ms = currentViewStart + ((event.clientX - rect.left) / Math.max(1, rect.width)) * viewMs;
    const startX = ((startMs - currentViewStart) / viewMs) * rect.width;
    const endX = ((endMs - currentViewStart) / viewMs) * rect.width;
    const localX = event.clientX - rect.left;
    if (near(localX, startX, 9)) {
      dragRef.current = { mode: 'start', anchor: ms, moved: false };
    } else if (near(localX, endX, 9)) {
      dragRef.current = { mode: 'end', anchor: ms, moved: false };
    } else {
      dragRef.current = { mode: 'select', anchor: ms, moved: false };
      seekSoon(ms);
    }
  };

  const onTimelinePointerMove = (event: React.PointerEvent<HTMLDivElement>) => {
    const drag = dragRef.current;
    if (!drag) return;
    const rect = event.currentTarget.getBoundingClientRect();
    const ms = clamp(
      currentViewStart + ((event.clientX - rect.left) / Math.max(1, rect.width)) * viewMs,
      0,
      duration,
    );
    if (Math.abs(ms - drag.anchor) > 120) drag.moved = true;
    if (drag.mode === 'start') {
      setStartMs(clamp(ms, 0, Math.max(0, endMs - 500)));
    } else if (drag.mode === 'end') {
      setEndMs(clamp(ms, startMs + 500, duration));
    } else if (drag.moved) {
      setStartMs(clamp(Math.min(drag.anchor, ms), 0, Math.max(0, duration - 500)));
      setEndMs(clamp(Math.max(drag.anchor, ms), Math.min(drag.anchor, ms) + 500, duration));
    }
  };

  const onTimelinePointerUp = (event: React.PointerEvent<HTMLDivElement>) => {
    const drag = dragRef.current;
    dragRef.current = null;
    if (!drag) return;
    const rect = event.currentTarget.getBoundingClientRect();
    const ms = clamp(
      currentViewStart + ((event.clientX - rect.left) / Math.max(1, rect.width)) * viewMs,
      0,
      duration,
    );
    if (drag.mode === 'start') {
      const next = clamp(ms, 0, Math.max(0, endMs - 500));
      setStartMs(next);
      void cmd('seek', next).catch(() => {});
    } else if (drag.mode === 'end') {
      const next = clamp(ms, startMs + 500, duration);
      setEndMs(next);
      void cmd('seek', next).catch(() => {});
    } else if (drag.moved) {
      const a = clamp(Math.min(drag.anchor, ms), 0, Math.max(0, duration - 500));
      const b = clamp(Math.max(drag.anchor, ms), a + 500, duration);
      setStartMs(a);
      setEndMs(b);
      void cmd('seek', a).catch(() => {});
    } else {
      void cmd('seek', ms).catch(() => {});
    }
    setDragMs(null);
  };

  const onWheel = (event: React.WheelEvent<HTMLDivElement>) => {
    event.preventDefault();
    const direction = event.deltaY > 0 ? -1 : 1;
    if (event.ctrlKey || event.metaKey) {
      const nextZoom = clamp(zoom * (direction > 0 ? 1.5 : 1 / 1.5), 1, 30);
      const anchor = dragMs ?? position;
      setZoom(nextZoom);
      setViewStart(clamp(anchor - duration / nextZoom / 2, 0, Math.max(0, duration - duration / nextZoom)));
      return;
    }
    if (event.shiftKey) {
      setStartMs(clamp(startMs + direction * 500, 0, Math.max(0, endMs - 500)));
      return;
    }
    if (event.altKey) {
      setEndMs(clamp(endMs + direction * 500, startMs + 500, duration));
      return;
    }
    const target = clamp(position + direction * 1000, 0, duration);
    seekSoon(target);
  };

  const algorithms = useMemo(() => {
    if (format === 'gif') return [{ value: 0, label: 'GIF 调色板' }];
    if (format === 'webm') return [
      { value: 3, label: 'VP9' },
      { value: 2, label: 'AV1' },
    ];
    return [
      { value: 0, label: 'H.264' },
      { value: 1, label: 'HEVC' },
      { value: 2, label: 'AV1' },
    ];
  }, [format]);

  useEffect(() => {
    if (!algorithms.some((item) => item.value === algorithm)) {
      setAlgorithm(algorithms[0].value);
    }
  }, [algorithms, algorithm]);

  const exporting = Boolean(snapshot.clipExporting);
  const progress = Math.max(0, Math.min(1, Number(snapshot.clipProgress || 0)));
  const exportStatus = String(snapshot.clipStatus || '');
  const saved = String(snapshot.clipSaved || '');

  const playhead = dragMs ?? position;
  const playX = ((playhead - currentViewStart) / viewMs) * 100;
  const startX = ((startMs - currentViewStart) / viewMs) * 100;
  const endX = ((endMs - currentViewStart) / viewMs) * 100;
  const selectionLeft = Math.max(0, Math.min(100, startX));
  const selectionWidth = Math.max(0, Math.min(100, endX) - selectionLeft);
  const selectedSeconds = Math.max(0, (endMs - startMs) / 1000);

  return (
    <div className="clip-root" onPointerDown={(event) => {
      if ((event.target as Element).closest('.clip-no-drag')) return;
      if ((event.target as Element).closest('.clip-titlebar')) {
        (window as any).o11a1?.window?.startDrag?.().catch?.(() => {});
      }
    }}>
      <header className="clip-titlebar">
        <div className="clip-brand">
          <span className="clip-brand-dot" />
          <strong>赛博松树</strong>
          <span>剪辑 · 赛博琥珀</span>
        </div>
        <div className="clip-window-actions clip-no-drag">
          <button type="button" title="最小化" onClick={() => (window as any).o11a1?.window?.minimize?.()}>—</button>
          <button type="button" title="关闭" onClick={() => (window as any).o11a1?.window?.close?.()}>×</button>
        </div>
      </header>

      <main className="clip-body">
        <section className="clip-head">
          <div className="clip-head-copy">
            <span className="clip-kicker">赛博琥珀 · 首尾帧</span>
            <h1>{info?.title || '未命名视频'}</h1>
            <p>{info?.bvid || ''} · 下面两张就是开始与结束画面；拖动时间轴即时重截，不会在内嵌窗口里播放视频。</p>
          </div>
          <div className="clip-head-actions">
            <button type="button" className="clip-btn" onClick={focusVideo}>显示视频窗口</button>
            <span>{snapshot.open === false ? '视频窗口已关闭' : snapshot.playing ? '播放中' : '已暂停'}</span>
          </div>
        </section>

        <section className="clip-stills">
          <figure className="clip-still-card">
            <div className="clip-still-frame">
              {startFrame ? <img src={frameUrl(startFrame)} alt="开始画面" draggable={false} /> : null}
              {!startFrame ? (
                <span className="clip-still-empty">{startFrameBusy ? '正在截取开始画面…' : '拖动时间轴选择开始画面'}</span>
              ) : null}
              <span className="clip-still-badge">开始</span>
              {startFrameBusy && startFrame ? <span className="clip-still-busy">更新中…</span> : null}
            </div>
            <figcaption>
              <b>{fmt(startMs)}</b>
              <span>起始帧</span>
            </figcaption>
          </figure>
          <figure className="clip-still-card end">
            <div className="clip-still-frame">
              {endFrame ? <img src={frameUrl(endFrame)} alt="结束画面" draggable={false} /> : null}
              {!endFrame ? (
                <span className="clip-still-empty">{endFrameBusy ? '正在截取结束画面…' : '拖动时间轴选择结束画面'}</span>
              ) : null}
              <span className="clip-still-badge">结束</span>
              {endFrameBusy && endFrame ? <span className="clip-still-busy">更新中…</span> : null}
            </div>
            <figcaption>
              <b>{fmt(endMs)}</b>
              <span>结束帧</span>
            </figcaption>
          </figure>
        </section>

        <section className="clip-card">
          <div className="clip-section-head">
            <div>
              <h2>截取范围</h2>
              <p>拖一块选区，或拖动两端圆点；滚轮滑时间，Ctrl + 滚轮缩放，Shift / Alt + 滚轮微调起点 / 终点。</p>
            </div>
            <strong>{selectedSeconds.toFixed(1)} 秒</strong>
          </div>

          <div className="clip-zoom-row">
            <span>视图</span>
            <button type="button" className="clip-mini" onClick={() => setZoom((value) => Math.max(1, value / 1.5))}>−</button>
            <input type="range" min={1} max={30} step={0.5} value={zoom} onChange={(event) => {
              const next = Number(event.target.value);
              setZoom(next);
              setViewStart(clamp((dragMs ?? position) - duration / next / 2, 0, Math.max(0, duration - duration / next)));
            }} />
            <button type="button" className="clip-mini" onClick={() => setZoom((value) => Math.min(30, value * 1.5))}>＋</button>
            <span className="clip-zoom-label">{zoom.toFixed(1)}×</span>
          </div>

          <div className="clip-overview" onPointerDown={(event) => {
            const rect = event.currentTarget.getBoundingClientRect();
            const ms = ((event.clientX - rect.left) / Math.max(1, rect.width)) * duration;
            setViewStart(clamp(ms - viewMs / 2, 0, viewMax));
          }}>
            <i style={{ left: `${(currentViewStart / duration) * 100}%`, width: `${(viewMs / duration) * 100}%` }} />
            <b style={{ left: `${(startMs / duration) * 100}%`, width: `${((endMs - startMs) / duration) * 100}%` }} />
          </div>

          <div
            ref={timelineRef}
            className="clip-timeline"
            onPointerDown={onTimelinePointerDown}
            onPointerMove={onTimelinePointerMove}
            onPointerUp={onTimelinePointerUp}
            onWheel={onWheel}
          >
            <div className="clip-track">
              <div className="clip-selection" style={{ left: `${selectionLeft}%`, width: `${selectionWidth}%` }} />
              <div className="clip-handle start" style={{ left: `${selectionLeft}%` }} />
              <div className="clip-handle end" style={{ left: `${selectionLeft + selectionWidth}%` }} />
              <div className="clip-playhead" style={{ left: `${playX}%` }} />
            </div>
            <div className="clip-ticks">
              {[0, 0.25, 0.5, 0.75, 1].map((fraction) => (
                <span key={fraction} style={{ left: `${fraction * 100}%` }}>
                  {fmtShort(currentViewStart + viewMs * fraction)}
                </span>
              ))}
            </div>
          </div>

          <div className="clip-time-grid">
            <label>
              <span>起点</span>
              <input value={startText} onChange={(event) => setStartText(event.target.value)} onBlur={applyStartText} onKeyDown={(event) => { if (event.key === 'Enter') applyStartText(); }} />
              <button type="button" className="clip-mini" onClick={setStartFromPlayhead}>设为当前</button>
            </label>
            <label>
              <span>终点</span>
              <input value={endText} onChange={(event) => setEndText(event.target.value)} onBlur={applyEndText} onKeyDown={(event) => { if (event.key === 'Enter') applyEndText(); }} />
              <button type="button" className="clip-mini" onClick={setEndFromPlayhead}>设为当前</button>
            </label>
            <label>
              <span>当前</span>
              <b className="clip-time-value">{fmt(playhead)}</b>
            </label>
          </div>

        </section>

        <section className="clip-card">
          <div className="clip-section-head">
            <div>
              <h2>输出设置</h2>
              <p>压缩算法和压缩程度会直接影响体积；弹幕密度按百分比抽样。</p>
            </div>
          </div>

          <div className="clip-options">
            <div className="clip-option">
              <span>分辨率</span>
              <div className="clip-chips">
                {RESOLUTIONS.map((value, index) => (
                  <button key={value} type="button" className={resolution === index ? 'on' : ''} onClick={() => setResolution(index)}>
                    {RESOLUTION_LABELS[index]}
                  </button>
                ))}
              </div>
            </div>
            <div className="clip-option">
              <span>插帧</span>
              <div className="clip-chips">
                <button type="button" className={!interp ? 'on' : ''} onClick={() => setInterp(false)}>关闭</button>
                <button type="button" className={interp ? 'on' : ''} onClick={() => setInterp(true)}>开启</button>
              </div>
            </div>
            <div className="clip-option">
              <span>帧率</span>
              <div className="clip-chips">
                {FPSS.map((value) => (
                  <button key={value} type="button" className={fps === value ? 'on' : ''} onClick={() => setFps(value)}>{value}</button>
                ))}
              </div>
            </div>
            <div className="clip-option">
              <span>弹幕</span>
              <div className="clip-chips">
                <button type="button" className={!danmaku ? 'on' : ''} onClick={() => setDanmaku(false)}>关闭</button>
                <button type="button" className={danmaku ? 'on' : ''} onClick={() => setDanmaku(true)}>显示</button>
              </div>
            </div>
            <div className="clip-option">
              <span>弹幕范围</span>
              <div className="clip-chips">
                {SCOPES.map((label, index) => (
                  <button key={label} type="button" className={scope === index ? 'on' : ''} onClick={() => setScope(index)}>{label}</button>
                ))}
              </div>
            </div>
            <div className="clip-option">
              <span>弹幕密度</span>
              <div className="clip-density">
                <input type="range" min={0} max={100} step={1} value={danmakuPercent} onChange={(event) => setDanmakuPercent(Number(event.target.value))} />
                <b>{danmakuPercent}%</b>
              </div>
            </div>
            <div className="clip-option">
              <span>画质增强</span>
              <div className="clip-chips">
                {['关闭', 'CAS', 'Anime4K'].map((label, index) => (
                  <button key={label} type="button" className={enhance === index ? 'on' : ''} onClick={() => setEnhance(index)}>{label}</button>
                ))}
              </div>
            </div>
            <div className="clip-option">
              <span>格式</span>
              <div className="clip-chips">
                {(['mp4', 'gif', 'webm'] as const).map((value) => (
                  <button key={value} type="button" className={format === value ? 'on' : ''} onClick={() => setFormat(value)}>{value.toUpperCase()}</button>
                ))}
              </div>
            </div>
            <div className="clip-option">
              <span>压缩算法</span>
              <div className="clip-chips">
                {algorithms.map((item) => (
                  <button key={item.value} type="button" className={algorithm === item.value ? 'on' : ''} onClick={() => setAlgorithm(item.value)}>{item.label}</button>
                ))}
              </div>
            </div>
            <div className="clip-option">
              <span>压缩程度</span>
              <div className="clip-chips">
                {['高画质', '平衡', '小体积'].map((label, index) => (
                  <button key={label} type="button" className={quality === index ? 'on' : ''} onClick={() => setQuality(index)}>{label}</button>
                ))}
              </div>
            </div>
          </div>
        </section>

        <section className="clip-export">
          <div>
            <span className="clip-kicker">输出</span>
            <h2>{exporting ? '正在导出赛博琥珀' : saved ? '导出完成' : '准备导出'}</h2>
            <p>{error || exportStatus || '导出完成后会弹出保存位置，也会自动收进赛博湖泊。'}</p>
            {saved ? <code className="clip-saved">{saved}</code> : null}
          </div>
          <div className="clip-progress-wrap">
            <div className="clip-progress"><i style={{ width: `${Math.max(1, progress * 100)}%` }} /></div>
            <span>{Math.round(progress * 100)}%</span>
          </div>
          {exporting ? (
            <button type="button" className="clip-btn danger" onClick={() => void cancelExport()}>取消导出</button>
          ) : (
            <button type="button" className="clip-btn primary" onClick={() => void requestExport()}>开始导出</button>
          )}
        </section>
      </main>
    </div>
  );
}
