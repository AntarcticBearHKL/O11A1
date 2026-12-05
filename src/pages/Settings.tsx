import React, { useEffect, useState } from 'react';
import { call, cover } from '../api';
import { useApp } from '../context';
import { SettingsRow, Toggle } from '../components/Common';
import { FEED_TIME_OPTIONS } from '../feedFilter';

const CATEGORIES = ['账户', '外观', '防干扰', '首页', '播放', '快捷键', '系统', '弹幕', '屏蔽', '智能云屏蔽', '优化'];

const CATEGORY_META: Record<string, string> = {
  账户: '登录与会员', 外观: '主题与玻璃', 防干扰: '精简入口',
  首页: '推荐流筛选', 播放: '画质与解码',
  快捷键: '播放器按键', 系统: '启动与更新', 弹幕: '样式与区域', 屏蔽: '关键词与用户',
  智能云屏蔽: 'AI 过滤', 优化: '网络与预取',
};

const KEY_LABELS = ['播放 / 暂停', '快退', '快进', '音量 +', '音量 -', '静音', '全屏', '退出全屏', '弹幕开关', '点赞', '截图'];

const DEFAULT_KEYS = [0x20, 0x25, 0x27, 0x26, 0x28, 0x4d, 0x46, 0x1b, 0x44, 0x4c, 0x53];

function effectiveKey(stored: number | undefined, index: number): number {
  return stored && stored >= 0x20 ? stored : DEFAULT_KEYS[index] || 0;
}

const KEY_NAMES: Record<number, string> = {
  0x20: 'Space', 0x25: '←', 0x26: '↑', 0x27: '→', 0x28: '↓', 0x0d: 'Enter', 0x1b: 'Esc',
  0x09: 'Tab', 0x08: 'Backspace', 0x2d: 'Insert', 0x2e: 'Delete', 0x24: 'Home', 0x23: 'End',
  0x21: 'PageUp', 0x22: 'PageDown', 0x10: 'Shift', 0x11: 'Ctrl', 0x12: 'Alt',
};

function keyName(code: number): string {
  if (KEY_NAMES[code]) return KEY_NAMES[code];
  if (code >= 0x41 && code <= 0x5a) return String.fromCharCode(code);
  if (code >= 0x30 && code <= 0x39) return String.fromCharCode(code);
  if (code >= 0x70 && code <= 0x87) return `F${code - 0x6f}`;
  return `0x${code.toString(16).toUpperCase()}`;
}

export default function SettingsPage() {
  const { settings, saveSettings, reloadSettings, account, navigate, toast } = useApp();
  const [category, setCategory] = useState('账户');
  const [capturing, setCapturing] = useState(-1);
  const [keyword, setKeyword] = useState('');
  const [regex, setRegex] = useState('');
  const [sender, setSender] = useState('');
  const [updateState, setUpdateState] = useState('');
  const [updateReady, setUpdateReady] = useState<any>(null);
  const [theme, setTheme] = useState<0 | 1 | 2>(settings.theme === 2 ? 1 : 0);
  const [appVersion, setAppVersion] = useState('0.2.1');

  useEffect(() => {
    window.o11a1.info().then((info: any) => setAppVersion(info.version || '0.2.1')).catch(() => {});
  }, []);

  useEffect(() => {
    if (theme !== 2) return;
    const dark = window.matchMedia?.('(prefers-color-scheme: dark)')?.matches;
    document.documentElement.dataset.theme = dark ? 'dark' : 'light';
  }, [theme]);

  useEffect(() => {
    const onRefresh = () => reloadSettings();
    window.addEventListener('o11a1:refresh', onRefresh);
    return () => window.removeEventListener('o11a1:refresh', onRefresh);
  }, [reloadSettings]);

  useEffect(() => {
    if (capturing < 0) return;
    const listener = (event: KeyboardEvent) => {
      event.preventDefault();
      const code = event.keyCode || event.which;
      const keys = Array.isArray(settings.electron_player_keys) ? settings.electron_player_keys.slice() : [];
      while (keys.length < KEY_LABELS.length) keys.push(0);
      keys[capturing] = code;
      saveSettings({ electron_player_keys: keys });
      setCapturing(-1);
    };
    window.addEventListener('keydown', listener, true);
    return () => window.removeEventListener('keydown', listener, true);
  }, [capturing, settings.electron_player_keys, saveSettings]);

  const setThemeMode = async (mode: 0 | 1 | 2) => {
    setTheme(mode);
    const resolved = mode === 2
      ? (window.matchMedia?.('(prefers-color-scheme: dark)')?.matches ? 2 : 1)
      : mode === 1 ? 2 : 1;
    await saveSettings({ theme: resolved });
    document.documentElement.dataset.theme = resolved === 2 ? 'dark' : 'light';
  };

  const addBlocked = async (key: 'blocked_keywords' | 'blocked_regex' | 'blocked_senders', value: string) => {
    const trimmed = value.trim();
    if (!trimmed) return;
    const list = Array.isArray(settings[key]) ? settings[key].slice() : [];
    if (!list.includes(trimmed)) list.push(trimmed);
    await saveSettings({ [key]: list } as any);
  };

  const removeBlocked = async (key: 'blocked_keywords' | 'blocked_regex' | 'blocked_senders', value: string) => {
    const list = (settings[key] as string[]).filter((item) => item !== value);
    await saveSettings({ [key]: list } as any);
  };

  const checkUpdate = async () => {
    setUpdateState('检查中…');
    try {
      const result = await window.o11a1.update.check();
      if (result?.download?.status === 'ready') {
        setUpdateReady(result.download);
        setUpdateState(`发现 ${result?.update?.version || result?.latest || ''} · 安装包已就绪`);
      } else if (result?.update) {
        setUpdateState(`发现 ${result.update.version} · 正在后台下载`);
      } else {
        setUpdateState(`已是最新版本（${result?.current || ''}）`);
      }
    } catch (error: any) {
      setUpdateState(`检查失败：${error.message}`);
    }
  };

  useEffect(() => {
    void checkUpdate();
    const offProgress = window.o11a1.update.onProgress?.((state: any) => {
      if (state?.status === 'ready') {
        setUpdateReady(state);
        setUpdateState(`发现 ${state.version} · 安装包已就绪`);
      }
    });
    const offReady = window.o11a1.update.onReady?.((state: any) => {
      setUpdateReady(state);
      setUpdateState(`发现 ${state.version} · 安装包已就绪`);
    });
    return () => {
      offProgress?.();
      offReady?.();
    };
    // The mount check fills the status; the button covers later checks.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  return (
    <>
      <div className="settings-layout">
        <div className="card settings-nav">
          {CATEGORIES.map((name) => (
            <button key={name} className={category === name ? 'active' : ''} onClick={() => setCategory(name)}>
              <span>{name}</span>
              <small>{CATEGORY_META[name]}</small>
            </button>
          ))}
        </div>
        <div className="settings-content" key={category}>
          {category === '账户' ? (
            <div className="card panel">
              <div className="panel-title">账户</div>
              {account ? (
                <>
                  <div style={{ display: 'flex', gap: 14, alignItems: 'center', marginBottom: 16 }}>
                    <img className="avatar lg" src={cover(account.face)} referrerPolicy="no-referrer" alt="" />
                    <div>
                      <div style={{ fontSize: 17, fontWeight: 600 }}>{account.uname}</div>
                      <div style={{ fontSize: 12, color: 'var(--text-faint)', marginTop: 4 }}>UID {account.mid}</div>
                    </div>
                    <div style={{ flex: 1 }} />
                    <button className="btn" onClick={() => navigate('member')}>账户 / 大会员</button>
                  </div>
                  <div style={{ color: 'var(--text-dim)', fontSize: 12 }}>登录状态、二维码、大会员权益和退出登录都在「账户 / 大会员」页。</div>
                </>
              ) : (
                <div>
                  <div style={{ color: 'var(--text-dim)', fontSize: 12.5, marginBottom: 12 }}>当前未登录。登录后可同步收藏、历史、弹幕与大会员信息。</div>
                  <button className="btn primary" onClick={() => navigate('member')}>扫码登录</button>
                </div>
              )}
            </div>
          ) : null}

          {category === '外观' ? (
            <div className="card panel">
              <div className="panel-title">主题</div>
              <div className="chips" style={{ marginBottom: 16 }}>
                {['浅色', '深色', '跟随系统'].map((label, index) => (
                  <button key={label} className={`chip ${theme === index ? 'active' : ''}`} onClick={() => setThemeMode(index as 0 | 1 | 2)}>{label}</button>
                ))}
              </div>
              <SettingsRow name="背景透明度" desc="0 = 完全不透明白底，100 = 无白底">
                <input type="range" min={0} max={100} value={Number(settings.glass_transparency)} onChange={(event) => saveSettings({ glass_transparency: Number(event.target.value) })} />
                <span className="time" style={{ width: 38, textAlign: 'right' }}>{Math.round(Number(settings.glass_transparency))}</span>
              </SettingsRow>
              <SettingsRow name="玻璃模糊" desc="主窗口卡片的背景模糊强度">
                <input type="range" min={0} max={100} value={Number(settings.glass_blur)} onChange={(event) => saveSettings({ glass_blur: Number(event.target.value) })} />
                <span style={{ width: 38, textAlign: 'right' }}>{Math.round(Number(settings.glass_blur))}</span>
              </SettingsRow>
              <SettingsRow name="背景模糊" desc="壁纸色团的扩散半径（0–160）">
                <input type="range" min={0} max={160} value={Number(settings.backdrop_blur)} onChange={(event) => saveSettings({ backdrop_blur: Number(event.target.value) })} />
                <span style={{ width: 38, textAlign: 'right' }}>{settings.backdrop_blur}</span>
              </SettingsRow>
            </div>
          ) : null}

          {category === '防干扰' ? (
            <div className="card panel">
              <div className="panel-title">防干扰</div>
              <SettingsRow name="隐藏直播入口" desc="底栏不再显示「直播」，启动页也跳过直播加载">
                <Toggle on={settings.hide_live_tab} onChange={(value) => saveSettings({ hide_live_tab: value })} />
              </SettingsRow>
              <SettingsRow name="隐藏番剧入口" desc="底栏不再显示「番剧」，其余入口自动向前补位">
                <Toggle on={settings.hide_pgc_tab} onChange={(value) => saveSettings({ hide_pgc_tab: value })} />
              </SettingsRow>
              <SettingsRow name="隐藏大肥鱼入口" desc="底栏不再显示「养鱼」，其余入口自动向前补位">
                <Toggle on={settings.hide_fish_tab} onChange={(value) => saveSettings({ hide_fish_tab: value })} />
              </SettingsRow>
              <SettingsRow name="隐藏热搜" desc="搜索页不显示热门搜索">
                <Toggle on={settings.hide_hot_search} onChange={(value) => saveSettings({ hide_hot_search: value })} />
              </SettingsRow>
            </div>
          ) : null}

          {category === '首页' ? (
            <div className="card panel">
              <div className="panel-title">首页推荐</div>
              <SettingsRow name="过滤看过" desc="开启后，首页推荐里不再出现本机已经打开过的视频">
                <Toggle on={Boolean(settings.feed_filter_watched)} onChange={(value) => saveSettings({ feed_filter_watched: value })} />
              </SettingsRow>
              <SettingsRow name="时间筛选" desc="只保留所选时间范围内发布的视频；没有发布时间的卡片会被隐藏">
                <select
                  className="select"
                  value={settings.feed_time_filter || 'off'}
                  onChange={(event) => saveSettings({ feed_time_filter: event.target.value })}
                >
                  {FEED_TIME_OPTIONS.map((row) => (
                    <option key={row.value} value={row.value}>{row.label}</option>
                  ))}
                </select>
              </SettingsRow>
              <div style={{ color: 'var(--text-faint)', fontSize: 11.5, lineHeight: 1.55, marginTop: 6 }}>
                过滤只看本机观看记录；B 站账号的历史不会改动。两项同时开启时，两个条件都满足的视频才会显示。
              </div>
            </div>
          ) : null}

          {category === '播放' ? (
            <div className="card panel">
              <div className="panel-title">播放</div>
              <SettingsRow name="默认画质" desc="最高为当前可用最高流；手动档取不超过所选高度的最高流">
                <select className="select" value={settings.player_quality_height ?? 0} onChange={(event) => saveSettings({ player_quality_height: Number(event.target.value) })}>
                  <option value={0}>最高</option>
                  <option value={2160}>2160P</option>
                  <option value={1440}>1440P</option>
                  <option value={1080}>1080P</option>
                  <option value={720}>720P</option>
                  <option value={480}>480P</option>
                  <option value={360}>360P</option>
                </select>
              </SettingsRow>
              <SettingsRow name="画质增强" desc="0 关闭 / 1 通用 CAS / 2 番剧 Anime4K">
                <select className="select" value={settings.player_enhance} onChange={(event) => saveSettings({ player_enhance: Number(event.target.value) })}>
                  <option value={0}>关闭</option>
                  <option value={1}>通用（CAS 锐化）</option>
                  <option value={2}>番剧（Anime4K）</option>
                </select>
              </SettingsRow>
              <SettingsRow name="插帧" desc="CPU 线性混合；只按这个开关启停">
                <select className="select" value={settings.interp_mode} onChange={(event) => saveSettings({ interp_mode: Number(event.target.value) })}>
                  <option value={0}>关闭</option>
                  <option value={1}>开启</option>
                </select>
              </SettingsRow>
              <SettingsRow name="插帧帧率" desc="目标帧率；达不到时按实际能到的最高输出，不会卡死">
                <select className="select" value={settings.interp_hz ?? 0} onChange={(event) => saveSettings({ interp_hz: Number(event.target.value) })}>
                  <option value={0}>自动（跟随显示器）</option>
                  <option value={60}>60 fps</option>
                  <option value={90}>90 fps</option>
                  <option value={120}>120 fps</option>
                </select>
              </SettingsRow>
              <SettingsRow name="编码偏好" desc="自动 / AVC / HEVC / AV1">
                <select className="select" value={settings.codec_pref} onChange={(event) => saveSettings({ codec_pref: Number(event.target.value) })}>
                  <option value={0}>自动</option>
                  <option value={7}>AVC / H.264</option>
                  <option value={12}>HEVC / H.265</option>
                  <option value={13}>AV1</option>
                </select>
              </SettingsRow>
              <SettingsRow name="原始分辨率解码" desc="开启按片源分辨率（最高 4K）解码，CPU 占用高；关闭最多 1080P，4K 60 帧更稳">
                <Toggle on={settings.player_native_size} onChange={(value) => saveSettings({ player_native_size: value })} />
              </SettingsRow>
              <SettingsRow name="硬件解码" desc="使用 D3D11VA / Media Foundation">
                <Toggle on={settings.hwaccel} onChange={(value) => saveSettings({ hwaccel: value })} />
              </SettingsRow>
              <SettingsRow name="零拷贝解码" desc="进程内 D3D11VA：解码画面直接留在显卡上；不兼容的片源自动回退 ffmpeg 管道">
                <Toggle on={settings.player_mf_decode} onChange={(value) => saveSettings({ player_mf_decode: value })} />
              </SettingsRow>
            </div>
          ) : null}

          {category === '快捷键' ? (
            <div className="card panel">
              <div className="panel-title">播放器快捷键（点击右侧按键后按新键）</div>
              {KEY_LABELS.map((label, index) => (
                <SettingsRow key={label} name={label} desc={`当前：${keyName(effectiveKey(settings.electron_player_keys?.[index], index))}`}>
                  <button className={`btn sm ${capturing === index ? 'primary' : ''}`} onClick={() => setCapturing(index)}>
                    {capturing === index ? '按键…' : '修改'}
                  </button>
                  <button className="btn sm ghost" onClick={() => {
                    const keys = Array.isArray(settings.electron_player_keys) ? settings.electron_player_keys.slice() : [];
                    while (keys.length < KEY_LABELS.length) keys.push(0);
                    keys[index] = 0;
                    saveSettings({ electron_player_keys: keys });
                  }}>清除</button>
                </SettingsRow>
              ))}
              <button className="btn sm" style={{ marginTop: 12 }} onClick={() => saveSettings({ electron_player_keys: [] })}>恢复默认</button>
            </div>
          ) : null}

          {category === '系统' ? (
            <div className="card panel">
              <div className="panel-title">系统</div>
              <SettingsRow name="开机自启" desc="写入 Windows 登录启动项">
                <Toggle on={settings.autostart} onChange={(value) => saveSettings({ autostart: value })} />
              </SettingsRow>
              <SettingsRow name="关闭按钮" desc="关闭主窗口时的行为">
                <select className="select" value={settings.close_action} onChange={(event) => saveSettings({ close_action: Number(event.target.value) })}>
                  <option value={1}>最小化到托盘</option>
                  <option value={2}>退出程序</option>
                </select>
              </SettingsRow>
              <SettingsRow name="检查更新" desc={updateState || 'GitHub Release'}>
                {updateReady ? (
                  <button className="btn sm primary" onClick={() => window.o11a1.update.install()}>重启安装</button>
                ) : (
                  <button className="btn sm" onClick={checkUpdate}>检查更新</button>
                )}
              </SettingsRow>
              <SettingsRow name="数据目录" desc="设置、账号、缓存与下载">
                <button className="btn sm" onClick={() => window.o11a1.info().then((info: any) => window.o11a1.shell.openPath(info.dataRoot))}>打开</button>
              </SettingsRow>
              <SettingsRow name="版本" desc="Electron + Rust sidecar">
                <span style={{ color: 'var(--text-faint)', fontSize: 12 }}>O11A1 {appVersion}</span>
              </SettingsRow>
            </div>
          ) : null}

          {category === '弹幕' ? (
            <div className="card panel">
              <div className="panel-title">弹幕</div>
              <SettingsRow name="不透明度" desc="0–100">
                <input type="range" min={0} max={100} value={settings.danmaku_opacity} onChange={(event) => saveSettings({ danmaku_opacity: Number(event.target.value) })} />
                <span style={{ width: 38, textAlign: 'right' }}>{settings.danmaku_opacity}</span>
              </SettingsRow>
              <SettingsRow name="字号" desc="50–150%">
                <input type="range" min={50} max={150} value={settings.danmaku_font} onChange={(event) => saveSettings({ danmaku_font: Number(event.target.value) })} />
                <span style={{ width: 48, textAlign: 'right' }}>{settings.danmaku_font}%</span>
              </SettingsRow>
              <SettingsRow name="速度" desc="滚动速度百分比（50–200）">
                <input type="range" min={50} max={200} value={settings.danmaku_speed} onChange={(event) => saveSettings({ danmaku_speed: Number(event.target.value) })} />
                <span style={{ width: 38, textAlign: 'right' }}>{settings.danmaku_speed}</span>
              </SettingsRow>
              <SettingsRow name="显示区域" desc="弹幕最多占视频顶部百分比">
                <select className="select" value={settings.danmaku_area} onChange={(event) => saveSettings({ danmaku_area: Number(event.target.value) })}>
                  <option value={25}>25%</option>
                  <option value={50}>50%</option>
                  <option value={75}>75%</option>
                  <option value={100}>100%</option>
                </select>
              </SettingsRow>
              <div style={{ color: 'var(--text-faint)', fontSize: 11.5, marginTop: 8 }}>弹幕由 Rust 原生层绘制，修改后在下次打开播放器时生效。</div>
            </div>
          ) : null}

          {category === '屏蔽' ? (
            <div className="card panel">
              <div className="panel-title">屏蔽</div>
              <SettingsRow name="屏蔽滚动弹幕"><Toggle on={settings.block_scroll} onChange={(value) => saveSettings({ block_scroll: value })} /></SettingsRow>
              <SettingsRow name="屏蔽顶部弹幕"><Toggle on={settings.block_top} onChange={(value) => saveSettings({ block_top: value })} /></SettingsRow>
              <SettingsRow name="屏蔽底部弹幕"><Toggle on={settings.block_bottom} onChange={(value) => saveSettings({ block_bottom: value })} /></SettingsRow>
              <div className="panel-title sub">关键词</div>
              <div style={{ display: 'flex', gap: 8, marginBottom: 10 }}>
                <input className="input" style={{ flex: 1 }} value={keyword} placeholder="包含即屏蔽" onChange={(event) => setKeyword(event.target.value)} />
                <button className="btn sm" onClick={() => { addBlocked('blocked_keywords', keyword); setKeyword(''); }}>添加</button>
              </div>
              <div className="chips" style={{ marginBottom: 16 }}>
                {settings.blocked_keywords?.map((item) => <button className="chip small" key={item} onClick={() => removeBlocked('blocked_keywords', item)}>{item} ×</button>)}
                {settings.blocked_keywords?.length ? <button className="btn sm ghost" onClick={() => saveSettings({ blocked_keywords: [] })}>清空</button> : null}
              </div>
              <div className="panel-title sub">正则</div>
              <div style={{ display: 'flex', gap: 8, marginBottom: 10 }}>
                <input className="input" style={{ flex: 1 }} value={regex} placeholder="正则表达式" onChange={(event) => setRegex(event.target.value)} />
                <button className="btn sm" onClick={() => { addBlocked('blocked_regex', regex); setRegex(''); }}>添加</button>
              </div>
              <div className="chips" style={{ marginBottom: 16 }}>
                {settings.blocked_regex?.map((item) => <button className="chip small" key={item} onClick={() => removeBlocked('blocked_regex', item)}>{item} ×</button>)}
                {settings.blocked_regex?.length ? <button className="btn sm ghost" onClick={() => saveSettings({ blocked_regex: [] })}>清空</button> : null}
              </div>
              <div className="panel-title sub">用户</div>
              <div style={{ display: 'flex', gap: 8, marginBottom: 10 }}>
                <input className="input" style={{ flex: 1 }} value={sender} placeholder="UID 或昵称" onChange={(event) => setSender(event.target.value)} />
                <button className="btn sm" onClick={() => { addBlocked('blocked_senders', sender); setSender(''); }}>添加</button>
              </div>
              <div className="chips">
                {settings.blocked_senders?.map((item) => <button className="chip small" key={item} onClick={() => removeBlocked('blocked_senders', item)}>{item} ×</button>)}
                {settings.blocked_senders?.length ? <button className="btn sm ghost" onClick={() => saveSettings({ blocked_senders: [] })}>清空</button> : null}
              </div>
            </div>
          ) : null}

          {category === '智能云屏蔽' ? (
            <div className="card panel">
              <div className="panel-title">智能云屏蔽</div>
              <SettingsRow name="启用 AI 云屏蔽" desc="按 B 站服务端的 AI 等级过滤弹幕">
                <Toggle on={settings.ai_on} onChange={(value) => saveSettings({ ai_on: value })} />
              </SettingsRow>
              <SettingsRow name="AI 等级" desc="0–10，越高过滤越严格">
                <input type="range" min={0} max={10} value={settings.ai_level} onChange={(event) => saveSettings({ ai_level: Number(event.target.value) })} />
                <span style={{ width: 24, textAlign: 'right' }}>{settings.ai_level}</span>
              </SettingsRow>
            </div>
          ) : null}

          {category === '优化' ? (
            <div className="card panel">
              <div className="panel-title">优化</div>
              <SettingsRow name="每页卡片数" desc="12 / 24 / 36 / 48">
                <select className="select" value={settings.page_size} onChange={(event) => saveSettings({ page_size: Number(event.target.value) })}>
                  {[12, 24, 36, 48].map((value) => <option key={value} value={value}>{value}</option>)}
                </select>
              </SettingsRow>
              <SettingsRow name="首页预取批数" desc="0–8，0 关闭">
                <input className="input" type="number" min={0} max={8} value={settings.feed_prefetch_batches} onChange={(event) => saveSettings({ feed_prefetch_batches: Number(event.target.value) })} />
              </SettingsRow>
              <SettingsRow name="CDN 择优" desc="播放前在多个 CDN 中测速">
                <Toggle on={settings.cdn_select} onChange={(value) => saveSettings({ cdn_select: value })} />
              </SettingsRow>
              <SettingsRow name="本地预取代理" desc="在播放前预先缓存分段">
                <Toggle on={settings.prefetch_proxy} onChange={(value) => saveSettings({ prefetch_proxy: value })} />
              </SettingsRow>
              <SettingsRow name="预取定位点" desc="4–16">
                <input className="input" type="number" min={4} max={16} value={settings.seek_points} onChange={(event) => saveSettings({ seek_points: Number(event.target.value) })} />
              </SettingsRow>
              <SettingsRow name="预取连接数" desc="4–32">
                <input className="input" type="number" min={4} max={32} value={settings.prefetch_connections} onChange={(event) => saveSettings({ prefetch_connections: Number(event.target.value) })} />
              </SettingsRow>
              <SettingsRow name="网络线程" desc="1–16">
                <input className="input" type="number" min={1} max={16} value={settings.net_threads} onChange={(event) => saveSettings({ net_threads: Number(event.target.value) })} />
              </SettingsRow>
              <SettingsRow name="预加载评论" desc="0 = 关闭">
                <Toggle on={settings.preload_enabled} onChange={(value) => saveSettings({ preload_enabled: value })} />
              </SettingsRow>
            </div>
          ) : null}
        </div>
      </div>
    </>
  );
}
