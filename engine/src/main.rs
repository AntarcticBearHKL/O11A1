//! O11A1 Electron sidecar.
//!
//! One local TCP connection carries newline-delimited JSON. The sidecar owns
//! the Bilibili session, settings, downloads, 养鱼 engine and the native video
//! popup; Electron only sends commands and renders HTML.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use o11a1::accounts::{self, Account};
use o11a1::bilibili::{
    self as bili, CommentLikeResult, LivePlay, MsgKind, NavOutcome, SearchKind, Session, VipCode,
};
use o11a1::fish::FishEngine;
use o11a1::settings::{self, Settings};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, Mutex, Notify};

use native_player::{EnhanceMode, InterpMode, Player, PlayerConfig, PlayerHost};

mod downloads;

use downloads::Downloads;

type Rpc<T> = std::result::Result<T, String>;

fn e(error: impl std::fmt::Display) -> String {
    format!("{error:#}")
}

fn rv<T: serde::Serialize>(value: T) -> Rpc<Value> {
    serde_json::to_value(value).map_err(e)
}

fn text(params: &Value, key: &str) -> String {
    params
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn opt_i64(params: &Value, key: &str) -> Option<i64> {
    params.get(key).and_then(Value::as_i64)
}

fn num(params: &Value, key: &str) -> i64 {
    opt_i64(params, key).unwrap_or(0)
}

fn unum(params: &Value, key: &str) -> u64 {
    params.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn string_list(params: &Value, key: &str) -> Vec<String> {
    params
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn clip_text(text: &str, max: usize) -> String {
    let mut chars = text.chars();
    let mut out: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

/// Replace this poster's previous feedback line in 口味备注 so reopening a
/// poster does not stack duplicates. The full evaluation lives in the
/// knowledge base; the note keeps the latest signal inside the prompt budget.
fn poster_knowledge_content(poster: &o11a1::fishwatch::poster::Poster) -> String {
    use o11a1::fishwatch::poster::PosterBlock;
    let mut parts = Vec::new();
    for block in &poster.blocks {
        match block {
            PosterBlock::Text { title, text } => {
                if title.trim().is_empty() {
                    parts.push(text.trim().to_string());
                } else {
                    parts.push(format!("【{}】{}", title.trim(), text.trim()));
                }
            }
            PosterBlock::Clip { title, text, .. } => {
                parts.push(format!("【片段：{}】{}", title.trim(), text.trim()));
            }
            PosterBlock::Image {
                title,
                caption,
                ..
            } => {
                let mut line = title.trim().to_string();
                if !caption.trim().is_empty() {
                    if !line.is_empty() {
                        line.push('：');
                    }
                    line.push_str(caption.trim());
                }
                if !line.is_empty() {
                    parts.push(format!("【画面】{line}"));
                }
            }
        }
    }
    clip_text(&parts.join("\n\n"), 8_000)
}

fn poster_knowledge_results(poster: &o11a1::fishwatch::poster::Poster) -> String {
    let mut parts = Vec::new();
    if !poster.takeaways.is_empty() {
        parts.push(format!("关键收获：{}", poster.takeaways.join("；")));
    }
    for action in &poster.actionables {
        let mut lines = Vec::new();
        if !action.title.trim().is_empty() {
            lines.push(format!("{}：", action.title.trim()));
        }
        if !action.note.trim().is_empty() {
            lines.push(action.note.trim().to_string());
        }
        for item in &action.items {
            lines.push(item.trim().to_string());
        }
        let block = lines.into_iter().filter(|line| !line.is_empty()).collect::<Vec<_>>();
        if !block.is_empty() {
            parts.push(block.join("\n"));
        }
    }
    if !poster.appreciation.trim().is_empty() {
        parts.push(format!("欣赏提示：{}", poster.appreciation.trim()));
    }
    clip_text(&parts.join("\n\n"), 4_000)
}

fn note_taste(engine: &FishEngine, marker: &str, line: &str) -> Result<()> {
    let mut taste = engine.taste_get()?;
    let existing = taste
        .get("notes")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut lines: Vec<String> = existing
        .lines()
        .filter(|line| !line.trim_start().starts_with(marker))
        .map(str::to_string)
        .collect();
    lines.push(format!("{marker} {line}"));
    if lines.len() > 24 {
        lines.drain(0..lines.len() - 24);
    }
    let mut notes = lines.join("\n");
    if notes.chars().count() > 1_800 {
        notes = notes
            .chars()
            .rev()
            .take(1_800)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
    }
    taste["notes"] = Value::String(notes);
    engine.taste_set(taste)
}

/// Pick a uniformly random index without adding a crate. `RandomState` seeds
/// itself from the OS, and the clock keeps two calls in the same process apart.
fn random_index(len: usize) -> usize {
    use std::hash::{BuildHasher, Hasher};
    use std::time::{SystemTime, UNIX_EPOCH};
    if len <= 1 {
        return 0;
    }
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    hasher.write_u128(now);
    (hasher.finish() as usize) % len
}

fn flag(params: &Value, key: &str) -> bool {
    params.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// The UP page's two video orders. `plays` matches B站's 播放最多, everything
/// else keeps the historical 最新发布 order.
fn up_order(params: &Value) -> bili::UpOrder {
    match text(params, "order").trim().to_ascii_lowercase().as_str() {
        "plays" | "play" | "click" | "views" => bili::UpOrder::Plays,
        _ => bili::UpOrder::Newest,
    }
}

fn player_id(params: &Value) -> String {
    let id = text(params, "playerId");
    if id.is_empty() {
        "default".to_string()
    } else {
        id
    }
}

struct App {
    settings: Mutex<Settings>,
    account: Mutex<Option<Account>>,
    session: Mutex<Option<Arc<Session>>>,
    session_note: Notify,
    session_error: Mutex<Option<String>>,
    /// At most three native video windows, keyed by the Electron window id.
    players: Mutex<HashMap<String, Player>>,
    fish: Mutex<Option<Arc<FishEngine>>>,
    /// One interactive frame-lab job at a time. The built sheets stay cached so
    /// "让 AI 细看" reuses the extraction instead of downloading again.
    frames: std::sync::Mutex<FrameJob>,
    downloads: Downloads,
    events: broadcast::Sender<Value>,
}

struct FrameJob {
    generation: u64,
    running: bool,
    kind: String,
    stage: String,
    message: String,
    pct: u32,
    current: usize,
    total: usize,
    started: Instant,
    error: String,
    result: Option<Value>,
    cancel: Option<Arc<AtomicBool>>,
    lab: Option<o11a1::fishwatch::frames::lab::BuiltLab>,
}

impl Default for FrameJob {
    fn default() -> Self {
        FrameJob {
            generation: 0,
            running: false,
            kind: String::new(),
            stage: String::new(),
            message: String::new(),
            pct: 0,
            current: 0,
            total: 0,
            started: Instant::now(),
            error: String::new(),
            result: None,
            cancel: None,
            lab: None,
        }
    }
}

fn frame_progress(
    app: Arc<App>,
    kind: &'static str,
    generation: u64,
) -> impl Fn(o11a1::fishwatch::frames::lab::LabProgress) + Send + Sync + 'static {
    move |progress| {
        if let Ok(mut job) = app.frames.lock() {
            if job.generation != generation {
                return;
            }
            job.kind = kind.to_string();
            job.stage = progress.stage;
            job.message = progress.message;
            job.pct = progress.pct;
            job.current = progress.current;
            job.total = progress.total;
        }
    }
}

fn frame_finish(
    app: &App,
    generation: u64,
    result: Result<Value, String>,
    lab: Option<o11a1::fishwatch::frames::lab::BuiltLab>,
) {
    if let Ok(mut job) = app.frames.lock() {
        if job.generation != generation {
            return;
        }
        job.running = false;
        match result {
            Ok(value) => {
                job.stage = "done".to_string();
                job.pct = 100;
                job.result = Some(value);
                if lab.is_some() {
                    job.lab = lab;
                }
            }
            Err(error) => {
                job.stage = "error".to_string();
                job.error = error;
            }
        }
    }
}

impl App {
    async fn session(&self) -> Rpc<Arc<Session>> {
        let deadline = Instant::now() + Duration::from_secs(25);
        loop {
            if let Some(session) = self.session.lock().await.clone() {
                return Ok(session);
            }
            if let Some(error) = self.session_error.lock().await.clone() {
                return Err(error);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("网络会话初始化超时".to_string());
            }
            let _ = tokio::time::timeout(remaining, self.session_note.notified()).await;
        }
    }

    async fn settings_snapshot(&self) -> Settings {
        self.settings.lock().await.clone()
    }

    /// Settings safe to hand to the renderer: the DeepSeek key never leaves
    /// the sidecar, only a set/unset flag does.
    async fn public_settings(&self) -> Settings {
        let mut settings = self.settings.lock().await.clone();
        settings.deepseek_key = String::new();
        settings
    }

    async fn player_snapshot(&self, id: &str) -> Value {
        let mut guard = self.players.lock().await;
        if guard
            .get(id)
            .map(|player| !player.is_open())
            .unwrap_or(false)
        {
            if let Some(mut player) = guard.remove(id) {
                player.close();
            }
            drop(guard);
            self.emit("player.closed", json!({ "id": id }));
            return json!({ "id": id, "open": false });
        }
        match guard.get(id) {
            Some(player) => player_json(id, player),
            None => json!({ "id": id, "open": false }),
        }
    }

    async fn player_snapshots(&self) -> Vec<Value> {
        let mut guard = self.players.lock().await;
        // A native window closes itself: the engine is never told. Release
        // those slots here so the three-window ceiling keeps counting open
        // windows only.
        let closed: Vec<String> = guard
            .iter()
            .filter(|(_, player)| !player.is_open())
            .map(|(id, _)| id.clone())
            .collect();
        for id in closed {
            if let Some(mut player) = guard.remove(&id) {
                player.close();
            }
            self.emit("player.closed", json!({ "id": id }));
        }
        guard
            .iter()
            .map(|(id, player)| player_json(id, player))
            .collect()
    }

    async fn player_danmaku_hits(&self) -> (Vec<Value>, Vec<Value>) {
        let guard = self.players.lock().await;
        let mut right = Vec::new();
        let mut long = Vec::new();
        for (id, player) in guard.iter() {
            while let Some(hit) = player.take_danmaku_hit() {
                right.push(hit_json(id, &hit));
            }
            while let Some(hit) = player.take_long_press_hit() {
                long.push(hit_json(id, &hit));
            }
        }
        (right, long)
    }

    fn emit(&self, event: &str, data: Value) {
        let _ = self.events.send(json!({ "event": event, "data": data }));
    }
}

fn hit_json(id: &str, hit: &native_player::DanmakuHit) -> Value {
    json!({
        "id": id,
        "dmid": hit.dmid,
        "midHash": hit.mid_hash,
        "text": hit.text,
        "x": hit.x,
        "y": hit.y,
        "width": hit.width,
        "height": hit.height,
    })
}

/// Warm the calls every boot needs anyway. `nav` must run before the first feed
/// page so its WBI keys and the account check share one response; the slower
/// risk-control ticket minting continues in the background.
fn warm_session(session: Arc<Session>) {
    let nav = session.clone();
    tokio::spawn(async move {
        if let Err(error) = nav.nav().await {
            o11a1::debug_log(&format!("session nav prewarm failed: {error:#}"));
        }
    });
    // Start the slow risk-control ticket immediately too; it no longer gates
    // the first feed page, and running both in parallel gets it ready sooner.
    tokio::spawn(async move {
        let _ = session.ensure_fingerprints().await;
    });
}

fn player_json(id: &str, player: &Player) -> Value {
    let (owner_mid, owner_click_seq) = player.owner_click();
    json!({
        "id": id,
        "open": player.is_open(),
        "ownerMid": owner_mid,
        "ownerClickSeq": owner_click_seq,
        "playing": player.is_playing(),
        "position": player.position_ms(),
        "duration": player.duration_ms(),
        "ended": player.ended(),
        "loopMode": player.loop_mode(),
        "fps": player.fps(),
        "danmaku": player.danmaku_count(),
        "settingsRevision": player.settings_revision(),
        "mini": player.is_mini(),
        "audioOnly": player.is_audio_only(),
        "topmost": player.is_topmost(),
        "aspect": player.aspect().as_u8(),
        "brightness": player.brightness(),
        "volume": player.volume(),
        "muted": player.muted(),
        "speed": player.speed(),
        "interp": player.interp().as_u8(),
        "enhance": player.enhance().as_u8(),
        "clickSeq": player.click_seq(),
        "doubleClickSeq": player.double_click_seq(),
        "focusSeq": player.focus_seq(),
        "moveSeq": player.move_seq(),
        "longPressSeq": player.long_press_seq(),
        "clipSeq": player.clip_request_seq(),
        "clipExporting": player.clip_exporting(),
        "clipProgress": player.clip_progress(),
        "clipStatus": player.clip_status(),
        "clipSaved": player.clip_saved(),
        "clipStartFrame": player.clip_start_frame(),
        "clipEndFrame": player.clip_end_frame(),
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    // The video window is created by this sidecar, not by Electron. Join the
    // shell's taskbar group before the first window exists so one O11A1 button
    // holds both the main window and the player previews.
    native_player::join_shell_taskbar_group();
    // The codec-support probes are process-wide and final. Run them beside
    // startup so the first player open does not pay them on its loading card.
    let _ = std::thread::Builder::new()
        .name("hwdecode-prewarm".into())
        .spawn(|| {
            std::thread::sleep(Duration::from_millis(1_500));
            native_player::prewarm_hwdecode();
        });
    // Warm the D3D11/DXGI device path now, so the first click is not the one
    // paying the driver initialization before the loading window appears.
    native_player::prewarm_gpu();
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("bind control port")?;
    let port = listener.local_addr()?.port();
    println!("O11A1-ENGINE READY {port}");
    use std::io::Write as _;
    let _ = std::io::stdout().flush();

    let saved = accounts::load();
    let boot_token = saved.as_ref().map(accounts::to_token);
    let boot_mid = saved.as_ref().map(|account| account.mid).unwrap_or(0);
    let settings = settings::load();
    let (events, _) = broadcast::channel(256);
    let app = Arc::new(App {
        settings: Mutex::new(settings),
        account: Mutex::new(saved),
        session: Mutex::new(None),
        session_note: Notify::new(),
        session_error: Mutex::new(None),
        players: Mutex::new(HashMap::new()),
        fish: Mutex::new(None),
        frames: std::sync::Mutex::new(FrameJob::default()),
        downloads: Downloads::new(),
        events,
    });

    {
        let app = app.clone();
        tokio::spawn(async move {
            let session = match boot_token {
                Some(token) => match Session::from_token(&token).await {
                    Ok(session) => Ok(session),
                    Err(first) => Session::new().await.map_err(|second| {
                        format!("恢复登录会话失败：{first:#}；匿名会话失败：{second:#}")
                    }),
                },
                None => Session::new().await.map_err(e),
            };
            match session {
                Ok(session) => {
                    let session = Arc::new(session);
                    *app.session.lock().await = Some(session.clone());
                    warm_session(session.clone());
                    o11a1::bilibili::set_shared_session(boot_mid, session);
                }
                Err(error) => {
                    *app.session_error.lock().await = Some(error);
                }
            }
            app.session_note.notify_waiters();
        });
    }

    // The Agent is conversational now: it never wakes up on its own or feeds
    // itself a homepage batch. `auto_feed_tick` is kept for a future explicit
    // schedule but is deliberately not started.

    {
        let app = app.clone();
        tokio::spawn(async move {
            let mut counters: HashMap<String, (u64, u64, u64)> = HashMap::new();
            let mut clip_counters: HashMap<String, u64> = HashMap::new();
            let mut settings_revisions: HashMap<String, u64> = HashMap::new();
            loop {
                tokio::time::sleep(Duration::from_millis(150)).await;
                let states = app.player_snapshots().await;
                let mut live: std::collections::HashSet<String> = std::collections::HashSet::new();
                let (right_hits, long_hits) = app.player_danmaku_hits().await;
                for hit in right_hits {
                    app.emit("player.danmaku", hit);
                }
                for hit in long_hits {
                    app.emit("player.longpress", hit);
                }
                for state in states {
                    let id = state
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("default")
                        .to_string();
                    live.insert(id.clone());
                    // A native window writes player preferences straight to
                    // settings.json. When its revision moves, refresh the
                    // sidecar's snapshot, apply 插帧 / 画质增强 to the other
                    // open windows, and tell every renderer, so no UI keeps a
                    // stale value and the next video starts with the same
                    // choice.
                    let revision = state
                        .get("settingsRevision")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let previous = settings_revisions.insert(id.clone(), revision).unwrap_or(0);
                    if revision > previous {
                        let previous_settings = app.settings.lock().await.clone();
                        let loaded = settings::load();
                        let interp_changed = loaded.interp_mode != previous_settings.interp_mode
                            || loaded.interp_hz != previous_settings.interp_hz;
                        let enhance_changed =
                            loaded.player_enhance != previous_settings.player_enhance;
                        *app.settings.lock().await = loaded.clone();
                        if interp_changed {
                            apply_interp_settings(&app, &loaded).await;
                        }
                        if enhance_changed {
                            apply_enhance_settings(&app, &loaded).await;
                        }
                        let mut public = loaded;
                        public.deepseek_key.clear();
                        app.emit("settings.changed", json!(public));
                    }
                    let click = state.get("clickSeq").and_then(Value::as_u64).unwrap_or(0);
                    let double = state
                        .get("doubleClickSeq")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let moved = state.get("moveSeq").and_then(Value::as_u64).unwrap_or(0);
                    let (last_click, last_double, last_move) =
                        counters.get(&id).copied().unwrap_or((0, 0, 0));
                    if click > last_click {
                        app.emit(
                            "player.click",
                            json!({ "id": id, "count": click - last_click }),
                        );
                    }
                    if double > last_double {
                        app.emit(
                            "player.doubleclick",
                            json!({ "id": id, "count": double - last_double }),
                        );
                    }
                    if moved > last_move {
                        app.emit(
                            "player.mousemove",
                            json!({ "id": id, "count": moved - last_move }),
                        );
                    }
                    counters.insert(id.clone(), (click, double, moved));
                    let clip = state
                        .get("clipSeq")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let last_clip = clip_counters.get(&id).copied().unwrap_or(0);
                    if clip > last_clip {
                        app.emit(
                            "player.clip",
                            json!({ "id": id, "count": clip - last_clip }),
                        );
                    }
                    clip_counters.insert(id.clone(), clip);
                    app.emit("player.state", state);
                }
                counters.retain(|id, _| live.contains(id));
                settings_revisions.retain(|id, _| live.contains(id));
            }
        });
    }

    loop {
        let (stream, _) = listener.accept().await?;
        let app = app.clone();
        tokio::spawn(async move {
            if let Err(error) = serve(stream, app).await {
                eprintln!("control connection ended: {error:#}");
            }
        });
    }
}

async fn serve(stream: TcpStream, app: Arc<App>) -> Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut line = String::new();
    let mut events = app.events.subscribe();
    loop {
        tokio::select! {
            read = reader.read_line(&mut line) => {
                let count = read?;
                if count == 0 {
                    break;
                }
                let request: Value = match serde_json::from_str(line.trim()) {
                    Ok(value) => value,
                    Err(error) => {
                        let message = json!({"id": Value::Null, "ok": false, "error": format!("bad json: {error}")});
                        writer.write_all(format!("{message}\n").as_bytes()).await?;
                        line.clear();
                        continue;
                    }
                };
                line.clear();
                let id = request.get("id").cloned().unwrap_or(Value::Null);
                let method = request.get("method").and_then(Value::as_str).unwrap_or_default().to_string();
                let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
                let response = match dispatch(&app, &method, params).await {
                    Ok(data) => json!({"id": id, "ok": true, "data": data}),
                    Err(error) => json!({"id": id, "ok": false, "error": error}),
                };
                writer.write_all(format!("{response}\n").as_bytes()).await?;
                writer.flush().await?;
            }
            event = events.recv() => {
                match event {
                    Ok(value) => {
                        writer.write_all(format!("{value}\n").as_bytes()).await?;
                        writer.flush().await?;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
    Ok(())
}

/// Push the interpolation mode and target to every open player, so changing
/// either in the settings page also applies to a window that is already
/// playing. The values are the user's choice; nothing is lowered here.
async fn apply_interp_settings(app: &Arc<App>, settings: &Settings) {
    let players = app.players.lock().await;
    for player in players.values() {
        player.set_interp_hz(settings.interp_hz);
        player.set_interp(InterpMode::from_u8(settings.interp_mode as u8));
    }
}

/// Push the global 画质增强 choice to every open player, so a native-menu or
/// settings-page change applies to the picture that is already playing.
async fn apply_enhance_settings(app: &Arc<App>, settings: &Settings) {
    let players = app.players.lock().await;
    for player in players.values() {
        player.set_enhance(EnhanceMode::from_u8(settings.player_enhance as u8));
    }
}

async fn dispatch(app: &Arc<App>, method: &str, params: Value) -> Rpc<Value> {
    match method {
        "app.ping" => Ok(json!("pong")),
        "app.bootstrap" => {
            let settings = app.public_settings().await;
            let account = app.account.lock().await.clone().map(public_account);
            Ok(json!({
                "version": env!("CARGO_PKG_VERSION"),
                "settings": settings,
                "account": account,
                "sessionReady": app.session.lock().await.is_some(),
                "sessionError": app.session_error.lock().await.clone(),
            }))
        }

        // ---- settings ------------------------------------------------------
        "settings.get" => {
            // The native player writes loop_mode (and other player prefs)
            // straight to settings.json, so refresh memory before answering.
            let loaded = settings::load();
            *app.settings.lock().await = loaded.clone();
            let mut public = loaded;
            public.deepseek_key.clear();
            rv(public)
        }
        "settings.save" => {
            let mut settings: Settings = serde_json::from_value(params).map_err(e)?;
            // The renderer never receives the key, so an empty field means
            // "keep the stored one".
            if settings.deepseek_key.trim().is_empty() {
                settings.deepseek_key = app.settings.lock().await.deepseek_key.clone();
            }
            settings::save(&settings).map_err(e)?;
            *app.settings.lock().await = settings.clone();
            apply_interp_settings(app, &settings).await;
            apply_enhance_settings(app, &settings).await;
            settings.deepseek_key.clear();
            Ok(json!(settings))
        }
        "settings.patch" => {
            // Start from the file: a native player may have saved loop_mode
            // since the sidecar last read settings into memory.
            let mut current = settings::load();
            let was_random = current.playlist_random;
            let mut base = serde_json::to_value(&current).map_err(e)?;
            if let (Some(target), Some(patch)) = (base.as_object_mut(), params.as_object()) {
                for (key, value) in patch {
                    target.insert(key.clone(), value.clone());
                }
            }
            let cloud_changed = params.get("ai_on").is_some() || params.get("ai_level").is_some();
            let interp_changed =
                params.get("interp_hz").is_some() || params.get("interp_mode").is_some();
            let enhance_changed = params.get("player_enhance").is_some();
            current = serde_json::from_value(base).map_err(e)?;
            // Keep the pre-picked next row valid after any queue/current edit:
            // sequential always targets the next row, random keeps a valid
            // pre-pick so the prefetcher can protect that exact cache. Turning
            // random on drops the old sequential pick and rolls a fresh one.
            let random_turned_on = !was_random && current.playlist_random;
            let stored_next = params
                .get("playlist_next")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    if random_turned_on {
                        String::new()
                    } else {
                        current.playlist_next.clone()
                    }
                });
            current.playlist_next = settings::normalise_playlist_next(
                &current.playlist,
                current.playlist_current,
                current.playlist_random,
                &stored_next,
            );
            settings::save(&current).map_err(e)?;
            *app.settings.lock().await = current.clone();
            if interp_changed {
                apply_interp_settings(app, &current).await;
            }
            if enhance_changed {
                apply_enhance_settings(app, &current).await;
            }
            if cloud_changed {
                if let Some(session) = app.session.lock().await.clone() {
                    let _ = session
                        .danmaku_ai_config(current.ai_on, Some(current.ai_level))
                        .await;
                }
            }
            let mut public = current.clone();
            public.deepseek_key.clear();
            app.emit("settings.changed", json!(public));
            current.deepseek_key.clear();
            Ok(json!(current))
        }

        // ---- account / login ----------------------------------------------
        "session.retry" => {
            *app.session_error.lock().await = None;
            *app.session.lock().await = None;
            let app = app.clone();
            tokio::spawn(async move {
                let account = accounts::load();
                let mid = account.as_ref().map(|account| account.mid).unwrap_or(0);
                let token = account.as_ref().map(accounts::to_token);
                let session = match token {
                    Some(token) => Session::from_token(&token).await.map_err(e),
                    None => Session::new().await.map_err(e),
                };
                match session {
                    Ok(session) => {
                        let session = Arc::new(session);
                        *app.session.lock().await = Some(session.clone());
                        warm_session(session.clone());
                        o11a1::bilibili::set_shared_session(mid, session);
                        app.session_note.notify_waiters();
                    }
                    Err(error) => {
                        *app.session_error.lock().await = Some(error);
                    }
                }
            });
            Ok(json!(null))
        }
        "account.nav" => {
            let session = app.session().await?;
            let outcome = session.nav().await.map_err(e)?;
            if let NavOutcome::LoggedIn(user) = &outcome {
                if let Some(account) = app.account.lock().await.as_mut() {
                    account.uname = user.uname.clone();
                    account.face = user.face.clone();
                    account.vip = user.vip_status;
                    account.mid = user.mid;
                    let _ = accounts::save(account);
                }
            }
            rv(outcome)
        }
        "login.qr" => {
            let session = app.session().await?;
            let qr = session.qr_generate().await.map_err(e)?;
            Ok(json!({ "url": qr.url, "key": qr.key }))
        }
        "login.poll" => {
            let key = text(&params, "key");
            let session = app.session().await?;
            let poll = session.qr_poll(&key).await.map_err(e)?;
            if poll.state_code == 0 {
                if !poll.cross_url.is_empty() {
                    let _ = session.visit(&poll.cross_url).await;
                }
                // The QR confirmation just changed the cookie jar; the guest
                // `nav` answer cached during boot is stale now.
                session.clear_nav_cache();
                let user = match session.nav().await.map_err(e)? {
                    NavOutcome::LoggedIn(user) => user,
                    NavOutcome::NotLoggedIn { code, message } => {
                        return Err(format!("登录校验失败：code={code} {message}"));
                    }
                };
                let account = Account {
                    mid: user.mid,
                    uname: user.uname.clone(),
                    face: user.face.clone(),
                    cookies: poll.cookies,
                    refresh_token: poll.refresh_token,
                    added_at: accounts::now_secs(),
                    vip: user.vip_status,
                };
                accounts::save(&account).map_err(e)?;
                // The account just gained 720P/1080P streams; never let a
                // tier table fetched before login shadow them.
                o11a1::bilibili::clear_quality_tiers();
                let token = accounts::to_token(&account);
                let new_session = Arc::new(Session::from_token(&token).await.map_err(e)?);
                *app.session.lock().await = Some(new_session.clone());
                warm_session(new_session.clone());
                o11a1::bilibili::set_shared_session(account.mid, new_session);
                *app.account.lock().await = Some(account.clone());
                app.session_note.notify_waiters();
                let public = public_account(account);
                app.emit("account.changed", json!(public));
                return Ok(json!({ "stateCode": 0, "account": public }));
            }
            Ok(json!({ "stateCode": poll.state_code }))
        }
        "login.logout" => {
            let session = app.session().await?;
            let _ = session.logout().await;
            accounts::clear();
            o11a1::bilibili::clear_quality_tiers();
            *app.account.lock().await = None;
            let anonymous = Arc::new(Session::new().await.map_err(e)?);
            *app.session.lock().await = Some(anonymous.clone());
            warm_session(anonymous.clone());
            o11a1::bilibili::set_shared_session(0, anonymous);
            app.emit("account.changed", Value::Null);
            Ok(json!(null))
        }

        // ---- feed / search -------------------------------------------------
        "feed.home" => {
            let session = app.session().await?;
            let fresh = unum(&params, "fresh");
            let count = num(&params, "count").clamp(0, 240) as usize;
            let mut items = if count > 0 {
                session
                    .homepage_feed_count(fresh, count, &|_, _| {})
                    .await
                    .map_err(e)?
            } else {
                session
                    .homepage_feed_from(fresh, &|_, _| {})
                    .await
                    .map_err(e)?
            };
            if count > 0 && items.len() > count {
                items.truncate(count);
            }
            rv(items)
        }
        "feed.page" => {
            let session = app.session().await?;
            rv(session
                .homepage_feed_page(unum(&params, "fresh").max(1))
                .await
                .map_err(e)?)
        }
        "search.suggest" => {
            let session = app.session().await?;
            rv(session
                .search_suggest(&text(&params, "term"))
                .await
                .map_err(e)?)
        }
        "search.hot" => {
            let session = app.session().await?;
            rv(session.hot_search().await.map_err(e)?)
        }
        "search.hits" => {
            let session = app.session().await?;
            let kind = SearchKind::from_tab(num(&params, "tab") as i32);
            let page = session
                .search_hits(
                    kind,
                    &text(&params, "keyword"),
                    num(&params, "page").max(1),
                    "",
                    20,
                )
                .await
                .map_err(e)?;
            rv(page)
        }
        "search.history.get" => Ok(json!(load_search_history())),
        "search.history.add" => {
            let keyword = text(&params, "keyword");
            let mut history = load_search_history();
            history.retain(|item| item != &keyword);
            if !keyword.trim().is_empty() {
                history.insert(0, keyword);
            }
            // The search panel keeps the ten most recent queries; older
            // entries are dropped so the file cannot grow without bound.
            history.truncate(10);
            save_search_history(&history).map_err(e)?;
            Ok(json!(history))
        }
        "search.history.clear" => {
            save_search_history(&[]).map_err(e)?;
            Ok(json!([]))
        }

        // ---- watch ledger --------------------------------------------------
        "watch.bvids" => Ok(json!(native_player::watch::watched_bvids())),

        // ---- home feed exposure ledger -------------------------------------
        "feed.stats.impression" => {
            let bvid = text(&params, "bvid");
            rv(o11a1::feed_stats::record_impression(&bvid).map_err(e)?)
        }
        "feed.stats.play" => {
            let bvid = text(&params, "bvid");
            rv(o11a1::feed_stats::record_play(&bvid).map_err(e)?)
        }
        "feed.stats.get" => {
            let bvids: Vec<String> = params
                .get("bvids")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            rv(o11a1::feed_stats::stats(&bvids).map_err(e)?)
        }

        // ---- video ---------------------------------------------------------
        "video.detail" => {
            let session = app.session().await?;
            rv(session
                .video_view(&text(&params, "bvid"))
                .await
                .map_err(e)?)
        }
        "video.detail.aid" => {
            let session = app.session().await?;
            rv(session
                .video_view_aid(unum(&params, "aid"))
                .await
                .map_err(e)?)
        }
        "video.related" => {
            let session = app.session().await?;
            rv(session.related(&text(&params, "bvid")).await.map_err(e)?)
        }
        "video.comments" => {
            let session = app.session().await?;
            rv(session
                .comments(
                    num(&params, "aid"),
                    params.get("hot").and_then(Value::as_bool).unwrap_or(true),
                    &text(&params, "cursor"),
                )
                .await
                .map_err(e)?)
        }
        "video.replies" => {
            let session = app.session().await?;
            rv(session
                .comment_replies(
                    num(&params, "aid"),
                    num(&params, "root"),
                    num(&params, "page").max(1),
                )
                .await
                .map_err(e)?)
        }
        "video.like" => {
            let session = app.session().await?;
            session
                .like(&text(&params, "bvid"), flag(&params, "liked"))
                .await
                .map_err(e)?;
            Ok(json!(null))
        }
        "video.coin" => {
            let session = app.session().await?;
            session
                .add_coin(
                    &text(&params, "bvid"),
                    num(&params, "count").max(1),
                    flag(&params, "like"),
                )
                .await
                .map_err(e)?;
            Ok(json!(null))
        }
        "video.fav" => {
            let session = app.session().await?;
            let add: Vec<i64> = params
                .get("add")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(Value::as_i64).collect())
                .unwrap_or_default();
            let del: Vec<i64> = params
                .get("del")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(Value::as_i64).collect())
                .unwrap_or_default();
            session
                .fav_deal(num(&params, "aid"), &add, &del)
                .await
                .map_err(e)?;
            Ok(json!(null))
        }
        "video.comment.like" => {
            let session = app.session().await?;
            let result: CommentLikeResult = session
                .comment_like(
                    num(&params, "aid"),
                    num(&params, "rpid"),
                    flag(&params, "liked"),
                )
                .await
                .map_err(e)?;
            rv(result)
        }
        "video.comment.post" => {
            let session = app.session().await?;
            let (code, message) = session
                .comment_post(num(&params, "aid"), &text(&params, "message"))
                .await
                .map_err(e)?;
            Ok(json!({ "code": code, "message": message }))
        }
        "video.playinfo" => {
            let session = app.session().await?;
            rv(session
                .playurl(&text(&params, "bvid"), unum(&params, "cid"))
                .await
                .map_err(e)?)
        }
        // Hover prefetch: fill the session's short-lived view/playurl caches so
        // the native player's resolve can reuse them on click. The result is
        // only an acknowledgement; failures are left to the real open.
        "video.prepare" => {
            let session = app.session().await?;
            let bvid = text(&params, "bvid");
            let cid = unum(&params, "cid");
            if bvid.is_empty() {
                return Ok(json!(false));
            }
            let (view, play) = tokio::join!(
                session.video_view(&bvid),
                async {
                    if cid > 0 {
                        session.playurl(&bvid, cid).await.map(|_| ())
                    } else {
                        Ok(())
                    }
                }
            );
            let _ = (view, play);
            Ok(json!(true))
        }
        "video.shot" => {
            let session = app.session().await?;
            rv(session
                .videoshot(&text(&params, "bvid"), unum(&params, "cid"))
                .await
                .map_err(e)?)
        }
        "video.preview" => {
            let session = app.session().await?;
            rv(session
                .preview_url(&text(&params, "bvid"), unum(&params, "cid"))
                .await
                .map_err(e)?)
        }
        "video.heartbeat" => {
            let session = app.session().await?;
            let code = session
                .report_heartbeat(
                    unum(&params, "aid"),
                    &text(&params, "bvid"),
                    unum(&params, "cid"),
                    unum(&params, "played"),
                    unum(&params, "watched"),
                    unum(&params, "duration"),
                    unum(&params, "start"),
                    unum(&params, "type"),
                )
                .await
                .map_err(e)?;
            Ok(json!(code))
        }
        "danmaku.dates" => {
            let session = app.session().await?;
            rv(session
                .danmaku_history_dates(unum(&params, "cid"))
                .await
                .map_err(e)?)
        }
        "danmaku.history" => {
            let session = app.session().await?;
            rv(session
                .danmaku_history(unum(&params, "cid"), &text(&params, "date"))
                .await
                .map_err(e)?)
        }
        "danmaku.like" => {
            let session = app.session().await?;
            let (code, message) = session
                .danmaku_thumbup(
                    unum(&params, "cid"),
                    &text(&params, "dmid"),
                    if flag(&params, "liked") { 1 } else { 2 },
                )
                .await
                .map_err(e)?;
            Ok(json!({ "code": code, "message": message }))
        }
        "danmaku.report" => {
            let session = app.session().await?;
            let (code, message) = session
                .danmaku_report(
                    unum(&params, "cid"),
                    &text(&params, "dmid"),
                    num(&params, "reason").max(1) as u32,
                    &text(&params, "content"),
                )
                .await
                .map_err(e)?;
            Ok(json!({ "code": code, "message": message }))
        }
        "danmaku.post" => {
            let session = app.session().await?;
            let id = player_id(&params);
            let text_value = text(&params, "text");
            let mode = num(&params, "mode").max(1) as u32;
            let progress = num(&params, "progress").max(0) as u64;
            let (code, message) = session
                .danmaku_post(
                    unum(&params, "cid"),
                    &text(&params, "bvid"),
                    &text_value,
                    progress,
                    mode,
                    25,
                    0xFFFFFF,
                    0,
                )
                .await
                .map_err(e)?;
            if code == 0 {
                let guard = app.players.lock().await;
                if let Some(player) = guard.get(&id) {
                    player.send_danmaku(&text_value, mode, progress);
                }
            }
            Ok(json!({ "code": code, "message": message }))
        }

        // ---- up space ------------------------------------------------------
        "user.space" => {
            let session = app.session().await?;
            let mid = num(&params, "mid");
            let order = up_order(&params);
            let (info, videos, relation, relation_state) = tokio::join!(
                session.space_info(mid),
                session.up_videos(mid, order, 1),
                session.relation(mid),
                session.relation_state(mid)
            );
            let (items, has_more) = videos.map_err(e)?;
            let relation = relation.map_err(e)?;
            let mut info = info.map_err(e)?;
            // `x/space/wbi/acc/info` can return 0 for fans/friend even on a
            // normal account; `x/relation/stat` is the authoritative pair and
            // already drives the profile stats. Keep one source for every
            // consumer (UP page, PlayerApp owner card, ...).
            info.fans = relation.follower;
            info.friend = relation.following;
            Ok(json!({
                "info": info,
                "videos": {
                    "page": 1,
                    "has_more": has_more,
                    "items": items,
                },
                "relation": relation,
                // 0 = not following, 2 = following, 6 = mutual, 128 = blocked.
                // A failed state query must not take the whole UP page down; the
                // button then falls back to the unfollowed state and the follow
                // call itself reports any account problem.
                "relation_state": relation_state.unwrap_or(0),
            }))
        }
        "user.videos" => {
            let session = app.session().await?;
            let mid = num(&params, "mid");
            let page = num(&params, "page").max(1).min(u32::MAX as i64) as u32;
            let (items, has_more) = session
                .up_videos(mid, up_order(&params), page)
                .await
                .map_err(e)?;
            Ok(json!({
                "page": page,
                "has_more": has_more,
                "items": items,
            }))
        }
        "user.follow" => {
            let session = app.session().await?;
            session
                .relation_modify(
                    num(&params, "mid"),
                    if flag(&params, "follow") { 1 } else { 2 },
                )
                .await
                .map_err(e)?;
            Ok(json!(null))
        }

        // ---- favourites ----------------------------------------------------
        "favorites.folders" => {
            let session = app.session().await?;
            rv(session.fav_folders().await.map_err(e)?)
        }
        "favorites.folders.all" => {
            // The 收藏 page shows every folder, including the default one and
            // empty folders; the recommendation stream simply skips empty ones.
            let session = app.session().await?;
            rv(session.fav_folders_all(0).await.map_err(e)?)
        }
        "favorites.list" => {
            let session = app.session().await?;
            rv(session
                .fav_list(num(&params, "mediaId"), num(&params, "page").max(1), 20)
                .await
                .map_err(e)?)
        }
        "favorites.items" => {
            let session = app.session().await?;
            let (items, has_more) = session
                .fav_items(num(&params, "mediaId"), num(&params, "page").max(1) as u32)
                .await
                .map_err(e)?;
            Ok(json!({ "items": items, "has_more": has_more }))
        }
        "favorites.create" => {
            let session = app.session().await?;
            let id = session
                .fav_create(&text(&params, "title"), 0)
                .await
                .map_err(e)?;
            Ok(json!(id))
        }
        "favorites.rename" => {
            let session = app.session().await?;
            session
                .fav_folder_rename(num(&params, "mediaId"), &text(&params, "title"))
                .await
                .map_err(e)?;
            Ok(json!(null))
        }
        "favorites.delete" => {
            let session = app.session().await?;
            session
                .fav_folder_delete(num(&params, "mediaId"))
                .await
                .map_err(e)?;
            Ok(json!(null))
        }
        "favorites.remove" => {
            let session = app.session().await?;
            let aids: Vec<i64> = params
                .get("aids")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(Value::as_i64).collect())
                .unwrap_or_default();
            let removed = session
                .fav_batch_delete(num(&params, "mediaId"), &aids)
                .await
                .map_err(e)?;
            Ok(json!(removed))
        }
        "favorites.clear" => {
            let session = app.session().await?;
            let media_id = num(&params, "mediaId");
            let mut aids = Vec::new();
            for page in 1..=50 {
                let (items, has_more) = session.fav_items(media_id, page).await.map_err(e)?;
                if items.is_empty() {
                    break;
                }
                for video in &items {
                    if let Ok(aid) = i64::try_from(video.aid) {
                        aids.push(aid);
                    }
                }
                if !has_more {
                    break;
                }
            }
            let removed = session.fav_batch_delete(media_id, &aids).await.map_err(e)?;
            Ok(json!(removed))
        }

        // ---- history -------------------------------------------------------
        "history.list" => {
            let session = app.session().await?;
            let max = num(&params, "max");
            let view_at = num(&params, "viewAt");
            rv(session.history(max, view_at, "").await.map_err(e)?)
        }
        "history.delete" => {
            let session = app.session().await?;
            session
                .history_delete(&text(&params, "kid"))
                .await
                .map_err(e)?;
            Ok(json!(null))
        }
        "history.clear" => {
            let session = app.session().await?;
            session.history_clear().await.map_err(e)?;
            Ok(json!(null))
        }
        // ---- watch later / 稍后再看 ----------------------------------------
        "toview.list" => {
            let session = app.session().await?;
            rv(session.toview().await.map_err(e)?)
        }
        "toview.add" => {
            let session = app.session().await?;
            let aid = params.get("aid").and_then(Value::as_i64).unwrap_or(0);
            let bvid = text(&params, "bvid");
            session.toview_add(aid, &bvid).await.map_err(e)?;
            Ok(json!(null))
        }
        "toview.del" => {
            let session = app.session().await?;
            let aid = params.get("aid").and_then(Value::as_i64).unwrap_or(0);
            if aid <= 0 {
                return Err("toview.del 需要 aid".to_string());
            }
            session.toview_del(aid).await.map_err(e)?;
            Ok(json!(null))
        }
        "toview.clear" => {
            let session = app.session().await?;
            session.toview_clear().await.map_err(e)?;
            Ok(json!(null))
        }

        // ---- regions -------------------------------------------------------
        "regions.latest" => {
            let session = app.session().await?;
            rv(session
                .region_latest(
                    num(&params, "rid"),
                    num(&params, "page").max(1),
                    num(&params, "ps").max(1),
                )
                .await
                .map_err(e)?)
        }
        "regions.ranking" => {
            let session = app.session().await?;
            rv(session.ranking(num(&params, "rid")).await.map_err(e)?)
        }

        // ---- PGC -----------------------------------------------------------
        "pgc.timeline" => {
            let session = app.session().await?;
            rv(session.pgc_timeline().await.map_err(e)?)
        }
        "pgc.index" => {
            let session = app.session().await?;
            rv(session
                .pgc_index(
                    num(&params, "seasonType"),
                    num(&params, "page").max(1),
                    20,
                    num(&params, "order"),
                )
                .await
                .map_err(e)?)
        }
        "pgc.rank" => {
            let session = app.session().await?;
            rv(session
                .pgc_rank(num(&params, "seasonType"), 3)
                .await
                .map_err(e)?)
        }
        "pgc.season" => {
            let session = app.session().await?;
            rv(session
                .pgc_season(num(&params, "seasonId"))
                .await
                .map_err(e)?)
        }
        "pgc.playurl" => {
            let session = app.session().await?;
            rv(session
                .pgc_playurl(num(&params, "epId"), unum(&params, "cid"))
                .await
                .map_err(e)?)
        }
        "pgc.playurl_dash" => {
            let session = app.session().await?;
            rv(session
                .pgc_playurl_dash(num(&params, "epId"), unum(&params, "cid"))
                .await
                .map_err(e)?)
        }

        // ---- live ----------------------------------------------------------
        "live.index" => {
            let session = app.session().await?;
            rv(session.live_index().await.map_err(e)?)
        }
        "live.area" => {
            let session = app.session().await?;
            rv(session
                .live_area_rooms(
                    num(&params, "parent"),
                    num(&params, "area"),
                    num(&params, "page").max(1),
                )
                .await
                .map_err(e)?)
        }
        "live.room" => {
            let session = app.session().await?;
            rv(session
                .live_room_info(num(&params, "roomId"))
                .await
                .map_err(e)?)
        }
        "live.play" => {
            let session = app.session().await?;
            let play: LivePlay = session
                .live_play_url_qn(num(&params, "roomId"), num(&params, "qn").max(1) as u32)
                .await
                .map_err(e)?;
            rv(play)
        }

        // ---- dynamic -------------------------------------------------------
        "dynamic.list" => {
            let session = app.session().await?;
            rv(session
                .dynamic_feed(&text(&params, "offset"), &text(&params, "type"))
                .await
                .map_err(e)?)
        }
        "dynamic.like" => {
            let session = app.session().await?;
            let code = session
                .dynamic_thumb(&text(&params, "id"), flag(&params, "liked"))
                .await
                .map_err(e)?;
            Ok(json!(code))
        }

        // ---- messages ------------------------------------------------------
        "messages.unread" => {
            let session = app.session().await?;
            rv(session.msg_unread().await.map_err(e)?)
        }
        "messages.list" => {
            let session = app.session().await?;
            let kind = msg_kind(&text(&params, "kind"));
            rv(session.msg_list(kind).await.map_err(e)?)
        }
        "messages.page" => {
            let session = app.session().await?;
            let kind = msg_kind(&text(&params, "kind"));
            let cursor = params.get("cursor").and_then(|cursor| {
                Some(bili::MsgCursor {
                    id: cursor.get("id")?.as_i64()?,
                    time: cursor.get("time")?.as_i64()?,
                })
            });
            rv(session.msg_page(kind, cursor).await.map_err(e)?)
        }
        "messages.dm.sessions" => {
            let session = app.session().await?;
            rv(session.dm_sessions().await.map_err(e)?)
        }
        "messages.dm.messages" => {
            let session = app.session().await?;
            rv(session
                .dm_messages(num(&params, "talker"))
                .await
                .map_err(e)?)
        }
        "messages.dm.more" => {
            let session = app.session().await?;
            rv(session
                .dm_messages_before(num(&params, "talker"), num(&params, "seqno"))
                .await
                .map_err(e)?)
        }
        "messages.dm.send" => {
            let session = app.session().await?;
            session
                .dm_send(num(&params, "talker"), &text(&params, "text"))
                .await
                .map_err(e)?;
            Ok(json!(true))
        }

        // ---- member --------------------------------------------------------
        "member.vip" => {
            let session = app.session().await?;
            let (page, tasks, catalog) = tokio::join!(
                session.vip_privilege_my_page(),
                session.vip_point_tasks(),
                session.vip_privilege_catalog()
            );
            Ok(json!({
                "page": page.map_err(e)?,
                "tasks": tasks.map_err(e)?,
                "catalog": catalog.map_err(e)?,
            }))
        }
        "member.vip.sign" => {
            let session = app.session().await?;
            let code: VipCode = session.vip_task_sign().await.map_err(e)?;
            rv(code)
        }
        "member.vip.privilege" => {
            let session = app.session().await?;
            let code: VipCode = session.vip_privilege_receive().await.map_err(e)?;
            rv(code)
        }
        "member.vip.experience" => {
            let session = app.session().await?;
            let code: VipCode = session.vip_experience_add().await.map_err(e)?;
            rv(code)
        }

        // ---- downloads -----------------------------------------------------
        "downloads.list" => Ok(app.downloads.list()),
        "downloads.create" => {
            let settings = app.settings_snapshot().await;
            app.downloads
                .create(app.session().await?, &params, &settings)
                .await
        }
        "downloads.cancel" => {
            app.downloads.cancel(&text(&params, "id"));
            Ok(json!(null))
        }
        "downloads.remove" => {
            app.downloads.remove(&text(&params, "id"));
            Ok(json!(null))
        }
        "downloads.open" => {
            app.downloads.open_folder(&text(&params, "path"));
            Ok(json!(null))
        }

        // ---- 养鱼 ----------------------------------------------------------
        "fish.state" => {
            let engine = fish_engine(app).await?;
            let settings = app.settings_snapshot().await;
            Ok(json!({
                "snapshot": engine.snapshot(),
                "dashboard": engine.dashboard().ok(),
                "verdicts": engine.verdicts(30).map_err(e)?,
                "errors": engine.errors(20).map_err(e)?,
                "presets": engine_presets(),
                "settings": {
                    "deepseek_key_set": !settings.deepseek_key.trim().is_empty(),
                    "fish_enabled": settings.fish_enabled,
                    "fish_auto_feed": settings.fish_auto_feed,
                    "fish_instruction": settings.fish_instruction,
                    "fish_model": settings.fish_model,
                    "fish_budget_videos": settings.fish_budget_videos,
                    "fish_interval_ms": settings.fish_interval_ms,
                    "fish_sources": settings.fish_sources,
                    "fish_autofill": settings.fish_autofill,
                    "fish_autofill_source": settings.fish_autofill_source,
                    "fish_autofill_folder": settings.fish_autofill_folder,
                    "fish_tier": settings.fish_tier,
                    "fish_asr_enabled": settings.fish_asr_enabled,
                    "fish_asr_engine": settings.fish_asr_engine,
                    "fish_asr_model": settings.fish_asr_model,
                    "fish_asr_threads": settings.fish_asr_threads,
                    "fish_model_mirror": settings.fish_model_mirror,
                    "fish_vision_detail": settings.fish_vision_detail,
                    "fish_frame_interval_s": settings.fish_frame_interval_s,
                    "deepseek_set": !settings.deepseek_key.trim().is_empty(),
                    "step_meta": settings.fish_step_meta,
                    "step_subtitle": settings.fish_step_subtitle,
                    "step_outline": settings.fish_step_outline,
                    "step_comments": settings.fish_step_comments,
                    "step_asr": settings.fish_step_asr,
                    "step_frames": settings.fish_step_frames,
                }
            }))
        }
        "fish.tools" => Ok(json!(o11a1::fishwatch::tool_catalog())),
        "fish.agent.tools" => Ok(json!(o11a1::fishwatch::agent_tools::tool_catalog())),
        "fish.agent.info" => {
            let settings = app.settings.lock().await;
            Ok(json!({
                "system_prompt": o11a1::fishwatch::agent_tools::CHAT_SYSTEM_PROMPT,
                "tools": o11a1::fishwatch::agent_tools::tool_catalog(),
                "schema": o11a1::fishwatch::agent_tools::chat_tool_definitions(),
                "model": settings.fish_model,
            }))
        }
        "knowledge.list" => {
            // 0.9.124 stored raw feedback reports here. The knowledge page is
            // fact-only now; drop those legacy rows the first time it opens.
            let _ = o11a1::knowledge::remove_prefix("画报反馈 · ");
            rv(o11a1::knowledge::list().map_err(e)?)
        }
        "fish.agent.chats" => {
            let engine = fish_engine(app).await?;
            engine.chat_list().map_err(e)
        }
        "fish.agent.chat.select" => {
            let engine = fish_engine(app).await?;
            let id = text(&params, "id");
            engine.select_chat(&id).map_err(e)?;
            Ok(json!({ "snapshot": engine.snapshot() }))
        }
        "fish.agent.chat.new" => {
            let engine = fish_engine(app).await?;
            engine.reset_chat().map_err(e)?;
            Ok(json!({ "snapshot": engine.snapshot() }))
        }
        "fish.agent.chat.delete" => {
            let engine = fish_engine(app).await?;
            let id = text(&params, "id");
            engine.delete_chat(&id).map_err(e)?;
            Ok(json!({ "deleted": id, "snapshot": engine.snapshot() }))
        }
        "fish.agent.active.start" => {
            let session = app.session().await?;
            let engine = fish_engine(app).await?;
            engine.active_start(session).map_err(e)?;
            Ok(json!({ "snapshot": engine.snapshot() }))
        }
        "fish.agent.active.ranking.start" => {
            let session = app.session().await?;
            let engine = fish_engine(app).await?;
            let rid = params.get("rid").and_then(Value::as_i64).unwrap_or(0);
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(5)
                .clamp(1, 15) as usize;
            let label = text(&params, "label");
            engine
                .active_ranking_start(session, rid, limit, &label)
                .map_err(e)?;
            Ok(json!({ "snapshot": engine.snapshot() }))
        }
        "fish.agent.active.video.start" => {
            let session = app.session().await?;
            let engine = fish_engine(app).await?;
            let bvid = text(&params, "bvid");
            let mode = text(&params, "mode");
            engine.active_video_start(session, &bvid, &mode).map_err(e)?;
            Ok(json!({ "snapshot": engine.snapshot() }))
        }
        "fish.agent.lake.list" => {
            let engine = fish_engine(app).await?;
            rv(engine.montage_list())
        }
        "poster.list" => rv(o11a1::fishwatch::poster::list()),
        "poster.get" => {
            let id = text(&params, "id");
            rv(o11a1::fishwatch::poster::get(&id).map_err(e)?)
        }
        "poster.feedback" => {
            let id = text(&params, "id");
            let verdict = text(&params, "verdict");
            let rating = unum(&params, "rating").min(5) as u8;
            let likes = string_list(&params, "likes");
            let dislikes = string_list(&params, "dislikes");
            let comment = text(&params, "comment");
            let (poster, feedback) = o11a1::fishwatch::poster::set_feedback(
                &id, &verdict, rating, likes, dislikes, &comment,
            )
            .map_err(e)?;
            let label = match feedback.verdict.as_str() {
                "like" => "喜欢",
                "dislike" => "不喜欢",
                _ => "一般",
            };
            let mut warnings = Vec::new();
            // 0.9.124 wrote a raw feedback report under this prefix. The
            // knowledge base is now fact-only; drop the old report when the
            // user saves a new evaluation.
            let report_prefix = format!(
                "画报反馈 · {}",
                if poster.bvid.trim().is_empty() {
                    poster.id.as_str()
                } else {
                    poster.bvid.trim()
                }
            );
            let _ = o11a1::knowledge::remove_prefix(&report_prefix);
            let mut facts: Vec<o11a1::fish::KnowledgeFact> = Vec::new();
            if let Ok(engine) = fish_engine(app).await {
                // Topic tags move likes/dislikes; the finer reason tags and
                // comment go through the note + extracted facts so a later
                // edit cannot leave a stale quality tag behind.
                let mut liked = Vec::new();
                let mut disliked = Vec::new();
                match feedback.verdict.as_str() {
                    "like" => liked.extend(poster.tags.iter().cloned()),
                    "dislike" => disliked.extend(poster.tags.iter().cloned()),
                    _ => {}
                }
                if !liked.is_empty() {
                    if let Err(error) = engine.learn_tags_taste(&liked, true) {
                        warnings.push(format!("口味喜欢标签写入失败：{error:#}"));
                    }
                }
                if !disliked.is_empty() {
                    if let Err(error) = engine.learn_tags_taste(&disliked, false) {
                        warnings.push(format!("口味不喜欢标签写入失败：{error:#}"));
                    }
                }
                let rating_text = if feedback.rating > 0 {
                    format!(" {}★", feedback.rating)
                } else {
                    String::new()
                };
                let mut parts = Vec::new();
                if !feedback.likes.is_empty() {
                    parts.push(format!("好：{}", feedback.likes.join("、")));
                }
                if !feedback.dislikes.is_empty() {
                    parts.push(format!("差：{}", feedback.dislikes.join("、")));
                }
                if !feedback.comment.trim().is_empty() {
                    parts.push(format!("评价：{}", clip_text(feedback.comment.trim(), 160)));
                }
                let details = if parts.is_empty() {
                    String::new()
                } else {
                    format!("｜{}", parts.join("｜"))
                };
                let marker = format!("[画报:{}]", poster.id);
                let line = format!("{label}{rating_text}《{}》{details}", poster.title.trim());
                if let Err(error) = note_taste(&engine, &marker, &line) {
                    warnings.push(format!("口味备注写入失败：{error:#}"));
                }

                let input = o11a1::fish::KnowledgeExtractionInput {
                    title: poster.title.clone(),
                    summary: poster.summary.clone(),
                    tags: poster.tags.clone(),
                    content_type: poster.content_type.clone(),
                    content: poster_knowledge_content(&poster),
                    key_results: poster_knowledge_results(&poster),
                    verdict: feedback.verdict.clone(),
                    rating: feedback.rating,
                    likes: feedback.likes.clone(),
                    dislikes: feedback.dislikes.clone(),
                    comment: feedback.comment.clone(),
                };
                match tokio::time::timeout(
                    Duration::from_secs(20),
                    engine.extract_knowledge_facts(&input),
                )
                .await
                {
                    Ok(Ok(extracted)) => {
                        facts = extracted;
                        let prefix = format!("画报知识 · {} · ", poster.id);
                        let _ = o11a1::knowledge::remove_prefix(&prefix);
                        for (index, fact) in facts.iter().enumerate() {
                            let key = format!("{prefix}{:02}", index + 1);
                            let value = json!({
                                "type": "fact",
                                "title": fact.title,
                                "fact": fact.fact,
                                "note": fact.note,
                                "source": "画报评价",
                                "poster_title": poster.title,
                                "bvid": poster.bvid,
                                "updated_at": feedback.updated_at,
                            });
                            if let Err(error) = o11a1::knowledge::upsert(&key, value) {
                                warnings.push(format!("知识写入失败：{error:#}"));
                            }
                        }
                    }
                    Ok(Err(error)) => warnings.push(format!("知识提取失败：{error:#}")),
                    Err(_) => warnings.push("知识提取超时，评价已保存".to_string()),
                }
            } else {
                warnings.push("口味记忆暂未写入".to_string());
                warnings.push("知识提取暂不可用".to_string());
            }
            Ok(json!({ "feedback": feedback, "facts": facts, "warnings": warnings }))
        }
        "poster.prefer" => {
            let id = text(&params, "id");
            let option = text(&params, "option");
            let (poster, choice) =
                o11a1::fishwatch::poster::set_next_choice(&id, &option).map_err(e)?;
            let mut warnings = Vec::new();
            if let Ok(engine) = fish_engine(app).await {
                let marker = format!("[画报推荐:{}]", poster.id);
                let line = format!("用户选择下一条推荐方向：{choice}");
                if let Err(error) = note_taste(&engine, &marker, &line) {
                    warnings.push(format!("推荐偏好写入失败：{error:#}"));
                }
            } else {
                warnings.push("口味记忆暂未写入".to_string());
            }
            Ok(json!({ "choice": choice, "warnings": warnings }))
        }
        "poster.status" => rv(o11a1::fishwatch::poster::status()),
        "poster.cancel" => {
            o11a1::fishwatch::poster::cancel();
            Ok(json!({}))
        }
        "poster.delete" => {
            let id = text(&params, "id");
            o11a1::fishwatch::poster::delete(&id).map_err(e)?;
            Ok(json!({}))
        }
        "fish.agent.lake.status" => {
            let engine = fish_engine(app).await?;
            rv(engine.snapshot().montage)
        }
        "fish.agent.lake.make" => {
            let session = app.session().await?;
            let engine = fish_engine(app).await?;
            let segments: Vec<o11a1::fishwatch::montage::MontageSegment> =
                serde_json::from_value(
                    params
                        .get("segments")
                        .cloned()
                        .unwrap_or_else(|| Value::Array(Vec::new())),
                )
                .map_err(|error| format!("segments 格式不正确：{error}"))?;
            let request = o11a1::fishwatch::montage::MontageRequest {
                bvid: text(&params, "bvid"),
                cid: params.get("cid").and_then(Value::as_u64),
                title: text(&params, "title"),
                segments,
                transition_s: params
                    .get("transition_s")
                    .and_then(Value::as_f64)
                    .unwrap_or(o11a1::fishwatch::montage::TRANSITION_S),
                danmaku: params
                    .get("danmaku")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            };
            engine.montage_start(session, request).map_err(e)?;
            Ok(json!({ "snapshot": engine.snapshot() }))
        }
        "fish.agent.lake.cancel" => {
            let engine = fish_engine(app).await?;
            engine.montage_cancel();
            Ok(json!({ "snapshot": engine.snapshot() }))
        }
        "fish.agent.lake.delete" => {
            let engine = fish_engine(app).await?;
            let id = text(&params, "id");
            engine.montage_delete(&id).map_err(e)?;
            Ok(json!({ "snapshot": engine.snapshot() }))
        }
        "fish.agent.active.history" => {
            let engine = fish_engine(app).await?;
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(30)
                .clamp(1, 1000) as usize;
            rv(engine.active_history(limit).map_err(e)?)
        }
        "fish.agent.active.history.load" => {
            let engine = fish_engine(app).await?;
            let id = params.get("id").and_then(Value::as_i64).unwrap_or(0);
            match engine.active_history_load(id).map_err(e)? {
                Some(value) => Ok(value),
                None => Err("历史记录不存在".to_string()),
            }
        }
        "fish.agent.active.stop" => {
            let engine = fish_engine(app).await?;
            engine.active_stop();
            Ok(json!({ "snapshot": engine.snapshot() }))
        }
        "fish.agent.active.findings" => {
            let engine = fish_engine(app).await?;
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(50)
                .clamp(1, 200) as usize;
            rv(engine.active_findings(limit).map_err(e)?)
        }
        "fish.agent.active.feedback" => {
            let engine = fish_engine(app).await?;
            let id = params.get("id").and_then(Value::as_i64).unwrap_or(0);
            let status = text(&params, "status");
            engine.active_feedback(id, &status).map_err(e)?;
            Ok(json!({ "id": id, "status": status }))
        }
        "fish.agent.active.clear" => {
            let engine = fish_engine(app).await?;
            let removed = engine.active_clear_cache().map_err(e)?;
            Ok(json!({ "removed": removed, "snapshot": engine.snapshot() }))
        }
        "fish.agent.taste.get" => {
            let engine = fish_engine(app).await?;
            engine.taste_get().map_err(e)
        }
        "fish.agent.taste.set" => {
            let engine = fish_engine(app).await?;
            let value = params
                .get("value")
                .cloned()
                .ok_or_else(|| "缺少 value".to_string())?;
            engine.taste_set(value).map_err(e)?;
            Ok(json!({ "ok": true }))
        }
        "fish.agent.image" => {
            let engine = fish_engine(app).await?;
            let key = text(&params, "key");
            let data_url = engine.agent_image_data_url(&key).map_err(e)?;
            Ok(json!({ "key": key, "data_url": data_url }))
        }
        "fish.agent.debug" => {
            let enabled = params
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let engine = fish_engine(app).await?;
            engine.set_agent_debug(enabled);
            Ok(json!({ "enabled": enabled, "snapshot": engine.snapshot() }))
        }
        "fish.agent.step" => {
            let engine = fish_engine(app).await?;
            engine.set_agent_debug(true);
            // The page has no separate 开始 button: the first click starts the
            // worker and runs one turn, later clicks release the gate.
            engine.start(app.session().await?);
            let approved = engine.approve_agent_step();
            Ok(json!({ "approved": approved, "snapshot": engine.snapshot() }))
        }
        "fish.agent.stepChat" => {
            let engine = fish_engine(app).await?;
            let approved = engine.approve_agent_step();
            Ok(json!({ "approved": approved, "snapshot": engine.snapshot() }))
        }
        "fish.agent.watch.state" => {
            let engine = fish_engine(app).await?;
            Ok(engine.watch_state())
        }
        "fish.agent.watch.bind" => {
            let engine = fish_engine(app).await?;
            let player_id = text(&params, "playerId");
            let bvid = text(&params, "bvid");
            let title = text(&params, "title");
            let duration = params
                .get("duration")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            engine
                .watch_bind(&player_id, &bvid, &title, duration)
                .map_err(|error| error.to_string())?;
            Ok(engine.watch_state())
        }
        "fish.agent.watch.tick" => {
            let engine = fish_engine(app).await?;
            let player_id = text(&params, "playerId");
            let position = params
                .get("position")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let duration = params
                .get("duration")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let paused = params
                .get("paused")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            engine.watch_tick(&player_id, position, duration, paused);
            Ok(json!({ "ok": true }))
        }
        "fish.agent.watch.unbind" => {
            let engine = fish_engine(app).await?;
            engine.watch_unbind();
            Ok(engine.watch_state())
        }
        "fish.agent.watch.plan" => {
            let engine = fish_engine(app).await?;
            let player_id = text(&params, "playerId");
            let mode = text(&params, "mode");
            let cues = params.get("cues").cloned().unwrap_or(Value::Array(Vec::new()));
            let saved = engine
                .watch_plan(&player_id, &cues, if mode.is_empty() { "append" } else { &mode })
                .map_err(|error| error.to_string())?;
            Ok(json!({ "cues": saved }))
        }
        "fish.agent.watch.ack" => {
            let engine = fish_engine(app).await?;
            let player_id = text(&params, "playerId");
            let cue_id = text(&params, "cueId");
            let status = text(&params, "status");
            engine
                .watch_ack(&player_id, &cue_id, if status.is_empty() { "dismissed" } else { &status })
                .map_err(|error| error.to_string())?;
            Ok(engine.watch_state())
        }
        "fish.agent.watch.clear" => {
            let engine = fish_engine(app).await?;
            let player_id = text(&params, "playerId");
            engine
                .watch_clear(&player_id)
                .map_err(|error| error.to_string())?;
            Ok(engine.watch_state())
        }
        "fish.agent.chat" => {
            let engine = fish_engine(app).await?;
            let text = text(&params, "text");
            if text.trim().is_empty() {
                return Err("消息不能为空".to_string());
            }
            let step = params
                .get("step")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            engine.set_agent_debug(step);
            engine
                .chat(app.session().await?, text)
                .map_err(|error| error.to_string())?;
            Ok(json!({ "snapshot": engine.snapshot() }))
        }
        "fish.agent.cancel" => {
            let engine = fish_engine(app).await?;
            engine.cancel_chat();
            Ok(json!({ "snapshot": engine.snapshot() }))
        }
        "fish.agent.reset" => {
            let engine = fish_engine(app).await?;
            engine
                .reset_chat()
                .map_err(|error| error.to_string())?;
            Ok(json!({ "snapshot": engine.snapshot() }))
        }
        "fish.agent.continue" => {
            let engine = fish_engine(app).await?;
            engine.set_agent_debug(false);
            Ok(json!({ "snapshot": engine.snapshot() }))
        }
        "fish.feed.next" => {
            let session = app.session().await?;
            let items = session.homepage_feed_from(0, &|_, _| {}).await.map_err(e)?;
            let engine = fish_engine(app).await?;
            let unwatched: Vec<bili::FeedVideo> = items
                .into_iter()
                .filter(|item| {
                    !engine.is_watched(&item.bvid).unwrap_or(false)
                        && !engine.is_queued(&item.bvid).unwrap_or(false)
                })
                .collect();
            let next = if unwatched.is_empty() {
                None
            } else {
                Some(unwatched[random_index(unwatched.len())].clone())
            };
            Ok(json!(next))
        }
        "fish.follows" => {
            let account = app
                .account
                .lock()
                .await
                .clone()
                .ok_or_else(|| "未登录，无法读取关注列表".to_string())?;
            let session = app.session().await?;
            let page = unum(&params, "page").max(1) as i64;
            let list = session.followings(account.mid, page).await.map_err(e)?;
            Ok(json!(list))
        }
        "fish.up.videos" => {
            let session = app.session().await?;
            let mid = num(&params, "mid");
            if mid == 0 {
                return Err("缺少 mid".to_string());
            }
            let page = unum(&params, "page").max(1).min(u32::MAX as u64) as u32;
            let (items, has_more) = session
                .up_videos(mid, bili::UpOrder::Newest, page)
                .await
                .map_err(e)?;
            Ok(json!({ "mid": mid, "page": page, "items": items, "has_more": has_more }))
        }
        "fish.watched.check" => {
            let engine = fish_engine(app).await?;
            let bvid = text(&params, "bvid");
            let watched = engine.is_watched(&bvid).map_err(e)?;
            let queued = engine.is_queued(&bvid).map_err(e)?;
            Ok(json!({ "bvid": bvid, "watched": watched, "queued": queued }))
        }
        "fish.watched.mark" => {
            let engine = fish_engine(app).await?;
            let bvid = text(&params, "bvid");
            engine.mark_watched(&bvid, "manual").map_err(e)?;
            Ok(json!({ "bvid": bvid, "watched": true }))
        }
        "fish.video.meta" => {
            let session = app.session().await?;
            let bvid = text(&params, "bvid");
            let bvid = bvid.trim();
            if bvid.is_empty() {
                return Err("缺少 bvid".to_string());
            }
            let info = session.fish_meta(bvid).await.map_err(e)?;
            Ok(json!({
                "bvid": bvid,
                "cid": info.cid,
                "aid": info.aid,
                "title": info.title,
                "up_name": info.up_name,
                "cover": info.cover,
                "duration_s": info.duration_s,
                "view": info.view,
            }))
        }
        "fish.frames.start" => {
            let session = app.session().await?;
            let settings = app.settings_snapshot().await;
            let mut config = o11a1::fish::watch_config(&settings);
            config.online = true;
            let bvid = text(&params, "bvid");
            if bvid.trim().is_empty() {
                return Err("缺少 bvid".to_string());
            }
            let interval = unum(&params, "interval");
            let cancel = Arc::new(AtomicBool::new(false));
            let generation;
            {
                let mut job = app.frames.lock().map_err(|_| "画面任务锁失败".to_string())?;
                if let Some(previous) = job.cancel.take() {
                    previous.store(true, Ordering::Relaxed);
                }
                if let Some(old) = job.lab.take() {
                    let _ = std::fs::remove_dir_all(old.dir);
                }
                generation = job.generation.wrapping_add(1);
                *job = FrameJob {
                    generation,
                    running: true,
                    kind: "build".to_string(),
                    stage: "meta".to_string(),
                    message: "准备抽帧…".to_string(),
                    started: Instant::now(),
                    cancel: Some(cancel.clone()),
                    ..FrameJob::default()
                };
            }
            let app2 = app.clone();
            tokio::spawn(async move {
                let progress = frame_progress(app2.clone(), "build", generation);
                let built = o11a1::fishwatch::frames::lab::build(
                    &config,
                    &session,
                    &bvid,
                    interval,
                    Some(&progress),
                    cancel,
                )
                .await;
                match built {
                    Ok(built) => match o11a1::fishwatch::frames::lab::build_view(&built)
                        .and_then(|view| serde_json::to_value(view).map_err(Into::into))
                    {
                        Ok(view) => frame_finish(&app2, generation, Ok(view), Some(built)),
                        Err(error) => frame_finish(&app2, generation, Err(e(error)), None),
                    },
                    Err(error) => frame_finish(&app2, generation, Err(e(error)), None),
                }
            });
            Ok(json!({ "started": true }))
        }
        "fish.frames.observe" => {
            let settings = app.settings_snapshot().await;
            let config = o11a1::fish::watch_config(&settings);
            let lab_id = text(&params, "labId");
            let focus = text(&params, "focus");
            let built = {
                let job = app.frames.lock().map_err(|_| "画面任务锁失败".to_string())?;
                job.lab
                    .clone()
                    .ok_or_else(|| "还没有拼图，请先生成画面".to_string())?
            };
            if !lab_id.is_empty() && built.lab_id != lab_id {
                return Err("拼图已过期，请重新生成".to_string());
            }
            let cancel = Arc::new(AtomicBool::new(false));
            let generation;
            {
                let mut job = app.frames.lock().map_err(|_| "画面任务锁失败".to_string())?;
                if let Some(previous) = job.cancel.take() {
                    previous.store(true, Ordering::Relaxed);
                }
                generation = job.generation.wrapping_add(1);
                job.generation = generation;
                job.running = true;
                job.kind = "observe".to_string();
                job.stage = "vision".to_string();
                job.message = "准备让 AI 细看拼图…".to_string();
                job.pct = 0;
                job.current = 0;
                job.total = built.sheets.len();
                job.started = Instant::now();
                job.error.clear();
                job.result = None;
                job.cancel = Some(cancel.clone());
            }
            let app2 = app.clone();
            tokio::spawn(async move {
                let progress = frame_progress(app2.clone(), "observe", generation);
                let observed = o11a1::fishwatch::frames::lab::observe_standalone(
                    &config,
                    &built,
                    &focus,
                    Some(&progress),
                    cancel,
                )
                .await;
                match observed {
                    Ok(observed) => frame_finish(
                        &app2,
                        generation,
                        Ok(o11a1::fishwatch::frames::lab::observation_view(&observed)),
                        None,
                    ),
                    Err(error) => frame_finish(&app2, generation, Err(e(error)), None),
                }
            });
            Ok(json!({ "started": true }))
        }
        "fish.frames.status" => {
            let job = app.frames.lock().map_err(|_| "画面任务锁失败".to_string())?;
            Ok(json!({
                "running": job.running,
                "kind": job.kind,
                "stage": job.stage,
                "message": job.message,
                "pct": job.pct,
                "current": job.current,
                "total": job.total,
                "elapsed_ms": job.started.elapsed().as_millis() as u64,
                "error": job.error,
                "has_result": job.result.is_some(),
                "has_lab": job.lab.is_some(),
            }))
        }
        "fish.frames.result" => {
            let job = app.frames.lock().map_err(|_| "画面任务锁失败".to_string())?;
            Ok(job.result.clone().unwrap_or(Value::Null))
        }
        "fish.frames.cancel" => {
            if let Ok(mut job) = app.frames.lock() {
                if let Some(cancel) = &job.cancel {
                    cancel.store(true, Ordering::Relaxed);
                }
                job.message = "正在取消…".to_string();
            }
            Ok(json!(true))
        }
        "fish.tool.run" => {
            let session = app.session().await?;
            let settings = app.settings_snapshot().await;
            let config = o11a1::fish::watch_config(&settings);
            let result = o11a1::fish::run_tool(
                session,
                config,
                &text(&params, "id"),
                &text(&params, "bvid"),
                params.get("cid").and_then(Value::as_u64).unwrap_or(0),
            )
            .await
            .map_err(e)?;
            Ok(json!(result))
        }
        "fish.start" => {
            let engine = fish_engine(app).await?;
            engine.refresh_from_settings();
            engine.start(app.session().await?);
            Ok(json!(engine.snapshot()))
        }
        "fish.pause" => {
            let engine = fish_engine(app).await?;
            engine.pause();
            Ok(json!(engine.snapshot()))
        }
        "fish.stop" => {
            let engine = fish_engine(app).await?;
            engine.stop();
            Ok(json!(engine.snapshot()))
        }
        "fish.enqueue" => {
            let session = app.session().await?;
            let items = session.homepage_feed_from(0, &|_, _| {}).await.map_err(e)?;
            let engine = fish_engine(app).await?;
            engine.enqueue(&items);
            Ok(json!({ "queued": items.len(), "snapshot": engine.snapshot() }))
        }
        "fish.enqueue.item" => {
            let item: bili::FeedVideo = params
                .get("item")
                .cloned()
                .ok_or_else(|| "缺少 item".to_string())
                .and_then(|value| serde_json::from_value(value).map_err(e))?;
            if item.bvid.trim().is_empty() {
                return Err("item.bvid 为空".to_string());
            }
            let engine = fish_engine(app).await?;
            let queued = engine.enqueue_one(&item).map_err(e)?;
            Ok(json!({ "queued": queued, "bvid": item.bvid, "snapshot": engine.snapshot() }))
        }
        "fish.clear" => {
            let engine = fish_engine(app).await?;
            let report = engine.clear_queue().map_err(e)?;
            rv(report)
        }
        "fish.retry" => {
            let engine = fish_engine(app).await?;
            let count = engine.retry_errors().map_err(e)?;
            Ok(json!(count))
        }
        "fish.asr.status" => {
            let settings = app.settings_snapshot().await;
            let config = o11a1::fish::watch_config(&settings);
            let text =
                tokio::task::spawn_blocking(move || o11a1::fishwatch::asr::status_text(&config))
                    .await
                    .map_err(e)?;
            Ok(json!(text))
        }
        "fish.models" => {
            let settings = app.settings_snapshot().await;
            let root = o11a1::models_dl::root_dir(&settings.fish_asr_model_dir);
            let items = o11a1::models_dl::list(&root);
            Ok(json!({
                "root": root,
                "items": items,
                "running": o11a1::models_dl::running(),
            }))
        }
        "fish.models.download" => {
            let settings = app.settings_snapshot().await;
            let name = text(&params, "name");
            let root = o11a1::models_dl::root_dir(&settings.fish_asr_model_dir);
            let mirror = o11a1::models_dl::Mirror::from_setting(&settings.fish_model_mirror);
            std::thread::spawn(move || {
                let cancel = Arc::new(AtomicBool::new(false));
                let _ = o11a1::models_dl::download(&root, &name, mirror, cancel, &mut |_| {});
            });
            Ok(json!(null))
        }
        "fish.models.cancel" => Ok(json!(o11a1::models_dl::cancel())),
        "fish.models.delete" => {
            let settings = app.settings_snapshot().await;
            let root = o11a1::models_dl::root_dir(&settings.fish_asr_model_dir);
            let freed = o11a1::models_dl::delete(&root, &text(&params, "name")).map_err(e)?;
            Ok(json!(freed))
        }

        // ---- player --------------------------------------------------------
        "window.drag" => {
            let hwnd = params.get("hwnd").and_then(Value::as_i64).unwrap_or(0) as isize;
            if hwnd == 0 {
                Err("window.drag: missing hwnd".to_string())
            } else {
                native_player::drag_window(hwnd);
                Ok(json!(true))
            }
        }
        "player.open" => open_player(app, params).await,
        "player.replace" => replace_player(app, params).await,
        "player.close" => {
            let id = player_id(&params);
            let mut guard = app.players.lock().await;
            if let Some(mut player) = guard.remove(&id) {
                player.close();
            }
            drop(guard);
            app.emit("player.state", json!({ "id": id, "open": false }));
            Ok(json!(null))
        }
        "player.closeAll" => {
            let mut guard = app.players.lock().await;
            for (_, mut player) in guard.drain() {
                player.close();
            }
            Ok(json!(null))
        }
        "player.status" => {
            if params.get("playerId").is_some() {
                Ok(app.player_snapshot(&player_id(&params)).await)
            } else {
                Ok(json!({ "players": app.player_snapshots().await }))
            }
        }
        "player.command" => player_command(app, params).await,
        "player.rect" => {
            let id = player_id(&params);
            let guard = app.players.lock().await;
            if let Some(player) = guard.get(&id) {
                player.set_rect(
                    num(&params, "x") as i32,
                    num(&params, "y") as i32,
                    unum(&params, "width").max(1) as u32,
                    unum(&params, "height").max(1) as u32,
                );
            }
            Ok(json!(null))
        }
        "player.visible" => {
            let id = player_id(&params);
            let guard = app.players.lock().await;
            if let Some(player) = guard.get(&id) {
                player.set_visible(flag(&params, "visible"));
            }
            Ok(json!(null))
        }

        "window.open.downloads" => {
            let dir = o11a1::paths::root().join("downloads");
            let _ = std::fs::create_dir_all(&dir);
            Ok(json!(dir))
        }

        other => Err(format!("unknown method: {other}")),
    }
}

/// Account shape safe for the renderer: identity only, never the cookie jar or
/// refresh token.
fn public_account(account: Account) -> Value {
    json!({
        "mid": account.mid,
        "uname": account.uname,
        "face": account.face,
        "vip": account.vip,
    })
}

fn msg_kind(kind: &str) -> MsgKind {
    match kind {
        "at" => MsgKind::At,
        "like" => MsgKind::Like,
        _ => MsgKind::Reply,
    }
}

fn engine_presets() -> Value {
    Value::Array(
        o11a1::fish::presets()
            .iter()
            .map(|preset| {
                json!({
                    "id": preset.id,
                    "name": preset.name,
                    "tagline": preset.tagline,
                    "body": preset.body,
                })
            })
            .collect(),
    )
}

/// Once-a-day scheduled feed. Kept for a future explicit schedule; the
/// conversational Agent does not start this loop.
#[allow(dead_code)]
async fn auto_feed_tick(app: &Arc<App>) -> Result<()> {
    let settings = app.settings.lock().await.clone();
    if !settings.fish_enabled || !settings.fish_auto_feed {
        return Ok(());
    }
    let (now, offset) = o11a1::fish::local_now();
    let (hour, minute) = o11a1::fish::local_hm(now, offset);
    let target = settings.fish_feed_time.trim();
    let target = if target.is_empty() { "20:00" } else { target };
    let (target_hour, target_minute) = target
        .split_once(':')
        .and_then(|(h, m)| Some((h.parse::<i64>().ok()?, m.parse::<i64>().ok()?)))
        .ok_or_else(|| anyhow::anyhow!("fish_feed_time 不是 HH:MM"))?;
    if hour != target_hour || minute != target_minute {
        return Ok(());
    }
    let day = o11a1::fish::day_key(now, offset);
    let marker = o11a1::paths::root().join("fish_auto.json");
    let already = std::fs::read_to_string(&marker)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.get("day").and_then(Value::as_i64));
    if already == Some(day) {
        return Ok(());
    }
    if settings.deepseek_key.trim().is_empty() {
        return Ok(());
    }
    let session = app.session().await.map_err(anyhow::Error::msg)?;
    let items = session
        .homepage_feed_from(0, &|_, _| {})
        .await
        .map_err(|error| anyhow::anyhow!("{error:#}"))?;
    let engine = fish_engine(app).await.map_err(anyhow::Error::msg)?;
    engine.refresh_from_settings();
    engine.enqueue(&items);
    engine.start(session);
    if let Ok(text) = serde_json::to_string_pretty(&json!({ "day": day, "at": now })) {
        let _ = std::fs::write(marker, text);
    }
    Ok(())
}

async fn fish_engine(app: &Arc<App>) -> Rpc<Arc<FishEngine>> {
    let mut guard = app.fish.lock().await;
    if let Some(engine) = guard.as_ref() {
        return Ok(engine.clone());
    }
    let engine = FishEngine::open().map_err(e)?;
    *guard = Some(engine.clone());
    Ok(engine)
}

/// Shared by `player.open` and `player.replace`: the config a card or the
/// queue asks the native player for. `host` is only set on the first open.
fn config_from_params(
    params: &Value,
    settings: &o11a1::settings::Settings,
    host: Option<PlayerHost>,
) -> PlayerConfig {
    let quality = opt_i64(params, "quality")
        .or_else(|| (settings.player_quality > 0).then_some(settings.player_quality));
    PlayerConfig {
        bvid: Some(text(params, "bvid")).filter(|value| !value.is_empty()),
        cid: params.get("cid").and_then(Value::as_u64),
        direct_url: Some(text(params, "url")).filter(|value| !value.is_empty()),
        direct_audio_url: Some(text(params, "audioUrl")).filter(|value| !value.is_empty()),
        title: text(params, "title"),
        start_ms: unum(params, "startMs"),
        quality_qn: quality,
        quality_height: Some(settings.player_quality_height),
        quality_codecid: (settings.codec_pref > 0).then_some(settings.codec_pref as i64),
        audio_index: params
            .get("audioIndex")
            .and_then(Value::as_u64)
            .map(|value| value as usize),
        host,
        is_live: params.get("live").and_then(Value::as_bool).unwrap_or(false),
        // Explicit opens report history. Auto-play/next sources pass false.
        report_history: params
            .get("reportHistory")
            .and_then(Value::as_bool)
            .unwrap_or(true),
    }
}

/// Load another video into an existing native window. The window keeps its
/// rectangle, size and chrome; only the media session is swapped.
async fn replace_player(app: &Arc<App>, params: Value) -> Rpc<Value> {
    let id = player_id(&params);
    let settings = settings::load();
    let config = config_from_params(&params, &settings, None);
    {
        let guard = app.players.lock().await;
        let Some(player) = guard.get(&id) else {
            return Err("播放器窗口未创建".to_string());
        };
        player.replace_source(config);
    }
    Ok(app.player_snapshot(&id).await)
}

async fn open_player(app: &Arc<App>, params: Value) -> Rpc<Value> {
    let id = player_id(&params);
    {
        let mut guard = app.players.lock().await;
        // Closed native windows only flip `closed`; drop them before the
        // ceiling check so reopening keeps working after three closes.
        guard.retain(|_, player| player.is_open());
        if !guard.contains_key(&id) && guard.len() >= 3 {
            return Err("最多同时打开 3 个播放器窗口".to_string());
        }
    }
    // The native player writes player prefs (default quality, loop mode, …)
    // straight to settings.json. Reload before opening so the next video uses
    // the newly chosen default even though the sidecar's memory predates it.
    let settings = {
        let loaded = settings::load();
        *app.settings.lock().await = loaded.clone();
        loaded
    };
    let host = params.get("host").map(|host| PlayerHost {
        parent: host.get("parent").and_then(Value::as_i64).unwrap_or(0) as isize,
        x: host.get("x").and_then(Value::as_i64).unwrap_or(0) as i32,
        y: host.get("y").and_then(Value::as_i64).unwrap_or(0) as i32,
        width: host.get("width").and_then(Value::as_u64).unwrap_or(960) as u32,
        height: host.get("height").and_then(Value::as_u64).unwrap_or(540) as u32,
    });
    let is_live = params.get("live").and_then(Value::as_bool).unwrap_or(false);
    let config = config_from_params(&params, &settings, host);
    let player = tokio::task::spawn_blocking(move || Player::open(config))
        .await
        .map_err(e)?
        .map_err(e)?;
    if !is_live {
        player.set_interp_hz(settings.interp_hz);
        if settings.interp_mode > 0 {
            player.set_interp(InterpMode::from_u8(settings.interp_mode as u8));
        }
        if settings.player_enhance > 0 {
            player.set_enhance(EnhanceMode::from_u8(settings.player_enhance as u8));
        }
    }
    let default_speed = settings.player_speed as f64 / 1000.0;
    if (default_speed - 1.0).abs() > 0.001 {
        player.set_speed(default_speed.clamp(0.5, 2.0));
    }
    let duration = player.duration_ms();
    let title = text(&params, "title");
    {
        let mut guard = app.players.lock().await;
        if let Some(mut previous) = guard.remove(&id) {
            previous.close();
        }
        guard.insert(id.clone(), player);
    }
    app.emit(
        "player.opened",
        json!({ "id": id, "duration": duration, "title": title }),
    );
    Ok(json!({ "id": id, "duration": duration }))
}

async fn player_command(app: &Arc<App>, params: Value) -> Rpc<Value> {
    let id = player_id(&params);
    let command = text(&params, "cmd");
    let value = params.get("value").cloned().unwrap_or(Value::Null);
    let guard = app.players.lock().await;
    let Some(player) = guard.get(&id) else {
        return Err("播放器未打开".to_string());
    };
    match command.as_str() {
        "play" => player.play(),
        "pause" => player.pause(),
        "toggle" => player.toggle_play(),
        "seek" => player.seek(value.as_u64().unwrap_or(0)),
        "volume" => player.set_volume(value.as_u64().unwrap_or(80) as u8),
        "speed" => player.set_speed(value.as_f64().unwrap_or(1.0)),
        "interp" => player.set_interp(InterpMode::from_u8(value.as_u64().unwrap_or(0) as u8)),
        "interp_hz" => player.set_interp_hz(value.as_u64().unwrap_or(0) as u32),
        "enhance" => player.set_enhance(EnhanceMode::from_u8(value.as_u64().unwrap_or(0) as u8)),
        "danmaku" => player.set_danmaku_visible(value.as_bool().unwrap_or(true)),
        "aspect" => player.set_aspect(native_player::AspectMode::from_u8(
            value.as_u64().unwrap_or(0) as u8,
        )),
        "topmost" => player.set_always_on_top(value.as_bool().unwrap_or(false)),
        "focus" => player.focus_window(),
        "audio_only" => player.set_audio_only(value.as_bool().unwrap_or(false)),
        "brightness" => player.set_brightness(value.as_f64().unwrap_or(1.0) as f32),
        "screenshot" => player.screenshot(),
        "cue" => {
            let text = params.get("text").and_then(Value::as_str).unwrap_or("");
            let cue_id = params
                .get("cueId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let kind = params
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("comment");
            let at_ms = params.get("at").and_then(Value::as_u64).unwrap_or(0);
            let end_ms = params.get("end").and_then(Value::as_u64).unwrap_or(0);
            player.cue_card(
                cue_id,
                kind,
                text,
                at_ms,
                end_ms,
                value.as_u64().filter(|value| *value > 0),
            );
        }
        "mini" => player.toggle_mini(),
        "speed_up" => player.speed_up(),
        "speed_down" => player.speed_down(),
        "preview" => player.set_preview(value.as_u64()),
        "clip" => player.export_clip(value),
        "clip_cancel" => player.cancel_clip(),
        "frame_start" => player.preview_frame(value.as_u64().unwrap_or(0), false),
        "frame_end" => player.preview_frame(value.as_u64().unwrap_or(0), true),
        other => return Err(format!("unknown player command: {other}")),
    }
    drop(guard);
    Ok(app.player_snapshot(&id).await)
}

fn search_history_path() -> PathBuf {
    o11a1::paths::root().join("search_history.json")
}

fn load_search_history() -> Vec<String> {
    std::fs::read_to_string(search_history_path())
        .ok()
        .and_then(|text| serde_json::from_str::<Vec<String>>(&text).ok())
        .unwrap_or_default()
}

fn save_search_history(items: &[String]) -> Result<()> {
    let data = serde_json::to_string_pretty(items)?;
    std::fs::write(search_history_path(), data)?;
    Ok(())
}
