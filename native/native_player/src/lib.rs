//! O11A1 native player — a Slint-free video window and the library API the
//! future main UI embeds.
//!
//! ```no_run
//! use native_player::{Player, PlayerConfig};
//!
//! let player = Player::open(PlayerConfig {
//!     bvid: Some("BV1mhxo6BEG4".into()),
//!     ..Default::default()
//! })?;
//! player.wait();
//! # Ok::<(), anyhow::Error>(())
//! ```
//!
//! The window is one thread: it owns the DirectComposition tree, both
//! swapchains, the pacer and the message pump. Commands are sent through a
//! channel; position/duration/state are read from atomics, so calling
//! [`Player::position_ms`] from a UI thread never blocks on the video thread.

mod audio;
mod audiofx;
mod clipboard;
mod clip;
mod danmaku;
mod decode;
mod detail;
mod engine;
mod enhance;
mod format;
pub mod gdi_text;
mod gpu;
mod heartbeat;
mod hwdecode;
mod imageview;
mod interp;
mod log;
mod mediacache;
mod overlay;
mod proc;
mod source;
mod speed;
mod state;
mod storyboard;
pub mod watch;
mod window;
mod zerocopy;

/// Release the bundled font resources at process exit.
pub fn unload_player_fonts() {
    overlay::unload_player_fonts();
}

/// Probe the NVDEC decoders before the first video is opened. The first
/// `source::resolve` otherwise runs up to four short ffmpeg jobs on its
/// critical path just to learn which codecs this GPU accepts.
pub fn prewarm_hwdecode() {
    hwdecode::prewarm([7, 12, 13, 14]);
}

/// Create one D3D11 device at engine startup and keep it alive for the life of
/// the process. The first player otherwise pays DXGI/driver initialization
/// (~280 ms) before its window can be shown; later windows reuse the warmed
/// driver path (~20 ms).
pub fn prewarm_gpu() {
    let _ = std::thread::Builder::new()
        .name("gpu-prewarm".into())
        .spawn(|| match gpu::Gpu::new() {
            Ok(device) => {
                log::line("gpu prewarm ready");
                std::thread::sleep(std::time::Duration::from_secs(24 * 60 * 60));
                drop(device);
            }
            Err(error) => log::line(&format!("gpu prewarm failed: {error:#}")),
        });
}

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};

/// Start the native window-move loop for a host window (Electron player).
pub fn drag_window(hwnd: isize) {
    window::drag_window_native(windows::Win32::Foundation::HWND(hwnd as *mut _));
}

/// Put this process's windows in the Electron shell's taskbar group. Called by
/// the sidecar at startup, before any player window exists, and idempotent.
pub fn join_shell_taskbar_group() {
    window::join_shell_taskbar_group();
}

pub use danmaku::DanmakuHit;
pub use engine::Command;
use engine::SharedState;
pub use enhance::EnhanceMode;
pub use format::{format_time, format_time_ms, parse_time_ms};
pub use gpu::AspectMode;
pub use interp::InterpMode;
pub use state::PlayerState;

/// What to open.
///
/// `direct_url` (or the `BILI_PLAYER_URL` environment variable) wins over the
/// Bilibili fields; it may be an HTTP(S) URL or a local file path. With neither,
/// `BILI_OPEN_BVID` (default `BV1mhxo6BEG4`) is resolved through `video_view` +
/// `playurl` using the saved account when one exists.
/// Electron embedding: the player paints into an owned `WS_POPUP` window
/// positioned by the host instead of creating its own chrome. The native
/// overlay is suppressed; video and danmaku stay on the Rust side.
#[derive(Clone, Debug, Default)]
pub struct PlayerHost {
    /// Electron `BrowserWindow` HWND (the popup becomes its owned window).
    pub parent: isize,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, Default)]
pub struct PlayerConfig {
    pub bvid: Option<String>,
    pub cid: Option<u64>,
    pub direct_url: Option<String>,
    /// Separate audio URL for a DASH direct source (PGC fallback). When empty,
    /// the direct URL itself carries both streams (combined durl).
    pub direct_audio_url: Option<String>,
    pub title: String,
    pub start_ms: u64,
    pub quality_qn: Option<i64>,
    /// Preferred opening resolution as a track height (`0` = highest available;
    /// otherwise the highest stream at or below this height). Takes priority
    /// over `quality_qn` when present.
    pub quality_height: Option<u32>,
    /// When set, create an owned video-only window at this rectangle instead of
    /// the standalone player window with its native UI.
    pub host: Option<PlayerHost>,
    /// Video codec preference for the initial open (`7` AVC, `12` HEVC,
    /// `13` AV1, `0` automatic). Automatic picks the most efficient hardware
    /// codec at the selected resolution; HEVC is preferred, then AV1, then AVC.
    pub quality_codecid: Option<i64>,
    /// Initial DASH audio track index; `None` picks the best non-VIP stream.
    pub audio_index: Option<usize>,
    /// Live stream: interpolation and enhancement are disabled and the player
    /// shows a live-specific settings list.
    pub is_live: bool,
    /// Report Bilibili history heartbeats for this source. Directly opened
    /// videos keep this on; feed auto-play / auto-next sources turn it off so
    /// browsing a stream never writes to the account's history. Local resume
    /// progress is still stored either way.
    pub report_history: bool,
}

/// A running native player window.
pub struct Player {
    commands: Sender<Command>,
    shared: Arc<SharedState>,
    thread: Option<JoinHandle<()>>,
}

/// Everything that only becomes known after the network lookup: the real
/// source, the login session and the right-strip worker's channels.
pub(crate) struct DeferredOpen {
    pub source: source::MediaSource,
    pub session: Option<Arc<o11a1::bilibili::Session>>,
    pub detail: Option<(Sender<detail::DetailRequest>, Receiver<detail::DetailEvent>)>,
}

/// Resolve the media source for a window that is already showing its loading
/// overlay. Runs on a plain thread: `source::resolve` uses its own runtime.
pub(crate) fn resolve_deferred(
    config: PlayerConfig,
    danmaku_tx: Sender<Vec<danmaku::DanmakuItem>>,
) -> std::result::Result<DeferredOpen, String> {
    let resolved = source::resolve(&config).map_err(|error| format!("{error:#}"))?;
    let duration_ms = resolved.source.duration_ms;
    let bvid = resolved.source.bvid.clone();
    let cid = resolved.source.cid;
    let session = resolved.session;

    if let (Some(session), Some(cid)) = (session.clone(), cid) {
        let sender = danmaku_tx.clone();
        match std::thread::Builder::new()
            .name("player-danmaku-fetch".into())
            .spawn(move || {
                let items = danmaku::fetch_with_session(session, cid, duration_ms);
                danmaku::send_result(&sender, items);
            }) {
            Ok(_) => {}
            Err(error) => {
                log::line(&format!("danmaku fetch thread failed: {error}"));
                let _ = danmaku_tx.send(Vec::new());
            }
        }
    } else {
        let _ = danmaku_tx.send(Vec::new());
    }

    let detail = match (session.clone(), bvid) {
        (Some(session), Some(bvid)) => Some(detail::spawn(session, bvid, cid.unwrap_or(0))),
        _ => None,
    };

    Ok(DeferredOpen {
        source: resolved.source,
        session,
        detail,
    })
}

impl Player {
    /// Show the window first, then resolve the media source on a worker
    /// thread. Blocks only until the composition tree and loading overlay are
    /// up, so a slow `video_view`/`playurl` round-trip no longer delays the
    /// window appearing.
    pub fn open(config: PlayerConfig) -> Result<Self> {
        // One janitor per process: it sweeps expired, unused media cache files
        // every minute (first pass immediately, so an old cache does not wait
        // for the first tick).
        crate::mediacache::start_janitor();
        let state = PlayerState::load();
        log::line(&format!(
            "open config report_history={} bvid={:?} cid={:?}",
            config.report_history,
            config.bvid,
            config.cid
        ));
        log::line(&format!(
            "player state file={} volume={} muted={} speed={:.2} aspect={} brightness={:.2} audio_only={} ontop={} danmaku={} qn={:?} codecid={:?} audio_index={:?}",
            state::state_path().display(),
            state.volume,
            u8::from(state.muted),
            state.speed,
            state.aspect,
            state.brightness,
            u8::from(state.audio_only),
            u8::from(state.topmost),
            u8::from(state.danmaku_visible),
            state.quality_qn,
            state.quality_codecid,
            state.audio_index
        ));
        // The stored stream preference only fills fields the caller left open;
        // an explicit --quality/quality_qn still wins. A video that lacks the
        // stored tier falls back inside `source::resolve`.
        let mut config = config;
        if config.quality_qn.is_none() {
            config.quality_qn = state.quality_qn;
        }
        if config.quality_codecid.is_none() {
            config.quality_codecid = state.quality_codecid;
        }
        if config.audio_index.is_none() {
            config.audio_index = state.audio_index;
        }
        let (command_tx, command_rx) = mpsc::channel();
        let (danmaku_tx, danmaku_rx) = mpsc::channel();
        let engine_danmaku_tx = danmaku_tx.clone();
        // Replaced with the right-strip worker's channels when the source
        // arrives; until then `Info` requests simply fail and are ignored.
        let (detail_tx, _detail_rx_unused) = mpsc::channel::<detail::DetailRequest>();
        let (_detail_tx_unused, detail_rx) = mpsc::channel::<detail::DetailEvent>();
        let shared = Arc::new(SharedState::default());
        shared
            .position_ms
            .store(config.start_ms, std::sync::atomic::Ordering::SeqCst);
        shared
            .loop_mode
            .store(o11a1::settings::LOOP_NEXT, std::sync::atomic::Ordering::SeqCst);
        let placeholder_title = if config.title.trim().is_empty() {
            "正在打开视频…".to_string()
        } else {
            config.title.clone()
        };
        let placeholder =
            source::MediaSource::placeholder(placeholder_title, config.bvid.clone(), config.cid);
        let (source_tx, source_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread_shared = shared.clone();
        let thread_config = config.clone();
        let thread_state = state.clone();
        let thread_source_tx = source_tx.clone();
        let thread = std::thread::Builder::new()
            .name("native-player".into())
            .spawn(move || {
                engine::run(
                    thread_config,
                    placeholder,
                    thread_shared,
                    command_rx,
                    danmaku_rx,
                    engine_danmaku_tx,
                    detail_tx,
                    detail_rx,
                    None,
                    thread_state,
                    ready_tx,
                    source_rx,
                    thread_source_tx,
                );
            })
            .context("spawn player thread")?;
        match ready_rx.recv_timeout(Duration::from_secs(20)) {
            Ok(Ok(())) => {}
            Ok(Err(reason)) => {
                let _ = thread.join();
                return Err(anyhow!("player setup failed: {reason}"));
            }
            Err(error) => {
                let _ = command_tx.send(Command::Close);
                let _ = thread.join();
                return Err(anyhow!("player setup timed out: {error}"));
            }
        }
        // The window is on screen now (loading card + spinner); the network
        // lookup runs separately and the engine applies the result when it
        // arrives.
        std::thread::Builder::new()
            .name("player-source-resolve".into())
            .spawn(move || {
                let result = resolve_deferred(config, danmaku_tx);
                let _ = source_tx.send(result);
            })
            .context("spawn source resolver")?;
        Ok(Self {
            commands: command_tx,
            shared,
            thread: Some(thread),
        })
    }

    fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    pub fn play(&self) {
        self.send(Command::Play);
    }

    pub fn pause(&self) {
        self.send(Command::Pause);
    }

    pub fn toggle_play(&self) {
        self.send(Command::TogglePlay);
    }

    /// Move/resize the embedded popup (physical pixels, screen coordinates).
    pub fn set_rect(&self, x: i32, y: i32, width: u32, height: u32) {
        self.send(Command::SetRect {
            x,
            y,
            width,
            height,
        });
    }

    /// Show/hide the embedded popup (default player window ignores it).
    pub fn set_visible(&self, visible: bool) {
        self.send(Command::SetVisible(visible));
    }

    /// Raise the standalone player above the Electron shell after a launch.
    pub fn focus_window(&self) {
        self.send(Command::Focus);
    }

    /// Hovered seek time for the native storyboard thumbnail; `None` clears it.
    pub fn set_preview(&self, time_ms: Option<u64>) {
        self.send(Command::Preview(time_ms));
    }

    #[allow(clippy::too_many_arguments)]
    pub fn cue_card(
        &self,
        cue_id: &str,
        kind: &str,
        text: &str,
        at_ms: u64,
        end_ms: u64,
        skip_ms: Option<u64>,
    ) {
        self.send(Command::Cue {
            cue_id: cue_id.to_string(),
            kind: kind.to_string(),
            text: text.to_string(),
            at_ms,
            end_ms,
            skip_ms,
        });
    }

    /// Put a freshly sent comment on screen immediately at its posted time.
    pub fn send_danmaku(&self, text: &str, mode: u32, progress_ms: u64) {
        self.send(Command::SendDanmaku {
            text: text.to_string(),
            mode,
            progress_ms,
        });
    }

    /// Seek to `position_ms`; clamped to the media duration and its safe tail.
    pub fn seek(&self, position_ms: u64) {
        self.send(Command::Seek(position_ms));
    }

    /// 0..=100.
    pub fn set_volume(&self, volume: u8) {
        self.send(Command::SetVolume(volume.min(100)));
    }

    /// 0.5×..2.0× (the audio uses ffmpeg's `atempo`, the picture reopens at the
    /// same position on the new pacing).
    pub fn set_speed(&self, speed: f64) {
        self.send(Command::SetSpeed(speed));
    }

    pub fn set_interp(&self, mode: InterpMode) {
        self.send(Command::SetInterp(mode));
    }

    /// Set the interpolation grid: `0` follows the display refresh, otherwise
    /// the requested fixed target in Hz (bounded by the native safety ceiling).
    /// A target the machine cannot sustain is not lowered — late ticks drop.
    pub fn set_interp_hz(&self, hz: u32) {
        self.send(Command::SetInterpHZ(hz));
    }

    pub fn set_enhance(&self, mode: EnhanceMode) {
        self.send(Command::SetEnhance(mode));
    }

    /// Toggle the stats panel (the `P` key does the same in the window).
    pub fn toggle_stats(&self) {
        self.send(Command::ToggleStats);
    }

    /// 弹幕 on/off (`D` in the window; `BILI_PLAYER_DANMAKU=0` starts off).
    pub fn set_danmaku_visible(&self, visible: bool) {
        self.send(Command::SetDanmaku(visible));
    }

    pub fn toggle_danmaku(&self) {
        self.send(Command::ToggleDanmaku);
    }

    /// 迷你窗: shrink to a 480×270 topmost player and back to the exact saved
    /// rect. Ctrl+M / Alt+M and double-click do the same in the window.
    pub fn toggle_mini(&self) {
        self.send(Command::ToggleMini);
    }

    pub fn is_mini(&self) -> bool {
        self.shared.mini.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 比例: 适应 / 填充 / 拉伸 (`A` in the window).
    pub fn set_aspect(&self, aspect: AspectMode) {
        self.send(Command::SetAspect(aspect));
    }

    pub fn cycle_aspect(&self) {
        self.send(Command::CycleAspect);
    }

    pub fn aspect(&self) -> AspectMode {
        AspectMode::from_u8(self.shared.aspect.load(std::sync::atomic::Ordering::SeqCst))
    }

    /// Always-on-top (`T`). Mini is always topmost; its restore returns to this
    /// state.
    pub fn set_always_on_top(&self, ontop: bool) {
        self.send(Command::SetOnTop(ontop));
    }

    pub fn toggle_always_on_top(&self) {
        self.send(Command::ToggleOnTop);
    }

    pub fn is_topmost(&self) -> bool {
        self.shared
            .topmost
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 0.4..=2.0 picture-only brightness; 1.0 is 100% (`-` / `=`).
    pub fn set_brightness(&self, brightness: f32) {
        self.send(Command::SetBrightness(brightness));
    }

    pub fn brightness(&self) -> f32 {
        self.shared
            .brightness_milli
            .load(std::sync::atomic::Ordering::SeqCst) as f32
            / 1000.0
    }

    /// 仅音频: keep the sound (and danmaku) while the video layer is black
    /// (`V`).
    pub fn set_audio_only(&self, audio_only: bool) {
        self.send(Command::SetAudioOnly(audio_only));
    }

    pub fn toggle_audio_only(&self) {
        self.send(Command::ToggleAudioOnly);
    }

    pub fn is_audio_only(&self) -> bool {
        self.shared
            .audio_only
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Capture the current composited window to
    /// `<o11a1 paths root>/screenshots/O11A1_<timestamp>.png` (`S`).
    pub fn screenshot(&self) {
        self.send(Command::Screenshot);
    }

    /// 赛博松树: the native toolbar bumps this so the shell can open the
    /// separate clip editor window.
    pub fn clip_request_seq(&self) -> u64 {
        self.shared
            .clip_request_seq
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Start an export requested by the separate clip editor. The native
    /// window owns the source, danmaku and encoder, so the editor only sends
    /// options over the command channel.
    pub fn export_clip(&self, options: serde_json::Value) {
        self.send(Command::ExportClip(options));
    }

    pub fn cancel_clip(&self) {
        self.send(Command::CancelClip);
    }

    pub fn preview_frame(&self, at_ms: u64, end: bool) {
        self.send(Command::PreviewFrame { at_ms, end });
    }

    pub fn clip_start_frame(&self) -> String {
        self.shared
            .clip_start_frame
            .lock()
            .map(|value| value.1.clone())
            .unwrap_or_default()
    }

    pub fn clip_end_frame(&self) -> String {
        self.shared
            .clip_end_frame
            .lock()
            .map(|value| value.1.clone())
            .unwrap_or_default()
    }

    pub fn clip_exporting(&self) -> bool {
        self.shared
            .clip_exporting
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn clip_progress(&self) -> f32 {
        self.shared
            .clip_progress_tenths
            .load(std::sync::atomic::Ordering::SeqCst) as f32
            / 1000.0
    }

    pub fn clip_status(&self) -> String {
        self.shared
            .clip_status
            .lock()
            .map(|value| value.clone())
            .unwrap_or_default()
    }

    pub fn clip_saved(&self) -> String {
        self.shared
            .clip_saved
            .lock()
            .map(|value| value.clone())
            .unwrap_or_default()
    }

    /// Step through 0.5/0.75/1.0/1.25/1.5/2.0× (`[` / `]`).
    pub fn speed_down(&self) {
        self.send(Command::CycleSpeed(-1));
    }

    pub fn speed_up(&self) {
        self.send(Command::CycleSpeed(1));
    }

    pub fn danmaku_visible(&self) -> bool {
        self.shared
            .danmaku_visible
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Number of danmaku comments fetched for this video.
    pub fn danmaku_count(&self) -> u32 {
        self.shared
            .danmaku_total
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// How many times this window has written danmaku settings to the global
    /// settings file. The engine polls it to broadcast `settings.changed`.
    pub fn settings_revision(&self) -> u64 {
        self.shared
            .settings_revision
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The picture position on the media timeline, in ms.
    pub fn position_ms(&self) -> u64 {
        self.shared
            .position_ms
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn duration_ms(&self) -> u64 {
        self.shared
            .duration_ms
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn is_playing(&self) -> bool {
        self.shared
            .playing
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Hosted-video click counters (Electron turns them into play/pause).
    pub fn click_seq(&self) -> u64 {
        self.shared
            .click_seq
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn double_click_seq(&self) -> u64 {
        self.shared
            .double_click_seq
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Bumped when this native window is activated. The shell picks the
    /// player with the newest value when a card left-click should replace the
    /// video instead of opening another window.
    pub fn focus_seq(&self) -> u64 {
        self.shared
            .focus_seq
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The UP card clicked in the info sidebar, if any, and its click stamp.
    pub fn owner_click(&self) -> (i64, u64) {
        (
            self.shared
                .owner_mid
                .load(std::sync::atomic::Ordering::SeqCst),
            self.shared
                .owner_click_seq
                .load(std::sync::atomic::Ordering::SeqCst),
        )
    }

    /// Load a different video into this existing window. The window keeps its
    /// size, position and chrome; the engine resolves the new source on a
    /// worker and swaps the media session in place.
    pub fn replace_source(&self, config: PlayerConfig) {
        self.send(Command::LoadSource(config));
    }

    pub fn move_seq(&self) -> u64 {
        self.shared
            .move_seq
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Pop one right-clicked danmaku, if the native hit test found one.
    pub fn take_danmaku_hit(&self) -> Option<DanmakuHit> {
        self.shared
            .danmaku_hits
            .lock()
            .ok()
            .and_then(|mut queue| queue.pop_front())
    }

    pub fn long_press_seq(&self) -> u64 {
        self.shared
            .long_press_seq
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn take_long_press_hit(&self) -> Option<DanmakuHit> {
        self.shared
            .long_press_hits
            .lock()
            .ok()
            .and_then(|mut queue| queue.pop_front())
    }

    pub fn volume(&self) -> u8 {
        self.shared.volume.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn muted(&self) -> bool {
        self.shared.muted.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn speed(&self) -> f64 {
        self.shared
            .speed_milli
            .load(std::sync::atomic::Ordering::SeqCst) as f64
            / 1000.0
    }

    pub fn interp(&self) -> InterpMode {
        InterpMode::from_u8(self.shared.interp.load(std::sync::atomic::Ordering::SeqCst))
    }

    pub fn enhance(&self) -> EnhanceMode {
        EnhanceMode::from_u8(
            self.shared
                .enhance
                .load(std::sync::atomic::Ordering::SeqCst),
        )
    }

    pub fn is_open(&self) -> bool {
        !self.shared.closed.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// True when the decoder reached the natural end of the stream.
    pub fn ended(&self) -> bool {
        self.shared.ended.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// End-of-video behaviour: 0 pause, 1 loop, 2 next / close.
    pub fn loop_mode(&self) -> u8 {
        self.shared
            .loop_mode
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Real presented frames per second over the last second.
    pub fn fps(&self) -> f32 {
        self.shared
            .fps_tenths
            .load(std::sync::atomic::Ordering::SeqCst) as f32
            / 10.0
    }

    /// Block until the window is closed (by the user or a QA auto-exit).
    pub fn wait(&self) {
        while self.is_open() {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Send the close command and join the player thread. Idempotent.
    pub fn close(&mut self) {
        self.send(Command::Close);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.shared
            .closed
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults_to_the_brief_video() {
        let config = PlayerConfig::default();
        assert!(config.bvid.is_none());
        assert_eq!(config.start_ms, 0);
        assert!(config.title.is_empty());
    }
}
